//! The control envelope and its HMAC tag (04-control-protocol.md sections 2
//! and 3), and steps 1 to 6 of the receive procedure (section 4).
//!
//! A control datagram is one CBOR array of eight elements, the envelope,
//! then a raw 16-byte tag when the system is not null:
//!
//! ```text
//! [version, system / null, sender, to / null, epoch, request, type, body] || tag
//! ```

use alloc::vec::Vec;
use core::ops::Range;

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};
use tunnel_types::cbor;
use tunnel_types::constants::{CONTROL_VERSION, MAX_CONTROL_DATAGRAM, TAG_LEN};
use tunnel_types::{Epoch, RequestId, SenderId, SystemId, SystemKey};

use crate::body::{BodyError, Message};
use crate::registry::{Auth, Kind, MessageType};

/// Envelope elements 1 to 5 (04 section 2.1). The version (element 0) is
/// always 0 on send, and the type and body (elements 6 and 7) are separate
/// inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Header {
    /// The sender's system ID. Null (`None`) only for pre-adoption messages
    /// ([CTL-16]).
    pub system: Option<SystemId>,
    /// The device ID of the sending device, or the client ID of a client.
    pub sender: SenderId,
    /// The receiver's ID ([CTL-09]). Null only on a request that is not a
    /// master command, when the sender does not know the receiver's ID.
    pub to: Option<SenderId>,
    /// The epoch field ([CTL-10]).
    pub epoch: Epoch,
    /// The request ID. A response carries the ID of the request it answers.
    pub request: RequestId,
}

/// What a node holds of its system: the inputs of the system and tag checks
/// ([CTL-15]).
#[derive(Clone, Copy, Debug)]
pub enum Membership<'k> {
    /// No system: an unadopted device, or a client without a key. Drops
    /// every datagram with a system ID.
    Unadopted,
    /// A member of a system: an adopted device, or a client that holds the
    /// system key ([DISC-36]).
    Member {
        /// The system ID.
        system: SystemId,
        /// The system key.
        key: &'k SystemKey,
    },
}

/// A sealed control datagram: the envelope, then the tag when there is a
/// system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedDatagram {
    bytes: Vec<u8>,
    envelope_len: usize,
}

impl SealedDatagram {
    /// The whole datagram: the UDP payload.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the datagram bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The envelope: the input of the HMAC ([CTL-13]).
    pub fn envelope(&self) -> &[u8] {
        &self.bytes[..self.envelope_len]
    }

    /// The 16-byte tag, or `None` for a pre-adoption datagram.
    pub fn tag(&self) -> Option<&[u8]> {
        Some(&self.bytes[self.envelope_len..]).filter(|tag| !tag.is_empty())
    }
}

/// Why [`seal`] cannot make a datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    /// A system ID needs a system key to tag the datagram, and a null system
    /// takes no key.
    #[error("a system ID needs a system key, and a null system takes none")]
    KeyMismatch,
    /// The body is not exactly one well-formed CBOR data item.
    #[error("the body is not one CBOR data item")]
    Body,
    /// The datagram is longer than 1400 bytes ([CTL-04]).
    #[error("the datagram is {0} bytes, more than 1400")]
    TooLarge(usize),
}

/// Envelope elements 0 to 6 as the start of an eight-element array. The
/// body follows as raw bytes.
struct Head<'h> {
    header: &'h Header,
    message_type: u16,
}

impl<C> Encode<C> for Head<'_> {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(8)?
            .u8(CONTROL_VERSION)?
            .encode_with(self.header.system, ctx)?
            .encode_with(self.header.sender, ctx)?
            .encode_with(self.header.to, ctx)?
            .encode_with(self.header.epoch, ctx)?
            .encode_with(self.header.request, ctx)?
            .u16(self.message_type)?
            .ok()
    }
}

/// Builds a control datagram: the envelope with `body` (the encoded body
/// map) as element 7, then the tag over the exact envelope bytes when the
/// header has a system ID ([CTL-06], [CTL-13]). The `control-envelope`
/// vector op `seal`.
///
/// `body` is used as given, so a test can seal a body that is not
/// deterministic or does not match its type. A [`Message`] gives a valid
/// body with [`Message::encode_body`].
///
/// # Errors
///
/// [`SealError::KeyMismatch`] when `key` is present without a system ID or
/// absent with one, [`SealError::Body`] when `body` is not one well-formed
/// CBOR item, and [`SealError::TooLarge`] above 1400 bytes ([CTL-04]).
pub fn seal(
    header: &Header,
    message_type: u16,
    body: &[u8],
    key: Option<&SystemKey>,
) -> Result<SealedDatagram, SealError> {
    if header.system.is_some() != key.is_some() {
        return Err(SealError::KeyMismatch);
    }
    let mut decoder = Decoder::new(body);
    if decoder.skip().is_err() || decoder.position() != body.len() {
        return Err(SealError::Body);
    }
    let mut bytes = cbor::encode(&Head {
        header,
        message_type,
    });
    bytes.extend_from_slice(body);
    let envelope_len = bytes.len();
    if let Some(key) = key {
        let tag = key.tag(&[&bytes]);
        bytes.extend_from_slice(&tag.0);
    }
    if bytes.len() > MAX_CONTROL_DATAGRAM {
        return Err(SealError::TooLarge(bytes.len()));
    }
    Ok(SealedDatagram {
        bytes,
        envelope_len,
    })
}

/// A datagram that passed steps 1 to 6 of [CTL-20]: its envelope is well
/// formed, its version is supported, and its system, tag and `to` are
/// valid. The body is not decoded yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened<'d> {
    /// Envelope elements 1 to 5.
    pub header: Header,
    /// Envelope element 6. It may be a reserved or unknown type.
    pub message_type: u16,
    envelope: &'d [u8],
    body: Range<usize>,
}

impl<'d> Opened<'d> {
    /// The envelope bytes as received, without the tag.
    pub fn envelope(&self) -> &'d [u8] {
        self.envelope
    }

    /// The raw body: envelope element 7.
    pub fn body(&self) -> &'d [u8] {
        &self.envelope[self.body.clone()]
    }

    /// The registry type, or `None` for a reserved or unknown type.
    pub fn known_type(&self) -> Option<MessageType> {
        MessageType::from_code(self.message_type)
    }

    /// Decodes the message: steps 9 to 11 of [CTL-20]. Step 10 checks that
    /// the whole envelope is deterministic CBOR, then decodes the body.
    ///
    /// # Errors
    ///
    /// The [`BodyError`] of the first step that fails.
    pub fn message(&self) -> Result<Message, BodyError> {
        if self.known_type().is_none() {
            return Err(BodyError::UnknownType);
        }
        cbor::check_deterministic(self.envelope).map_err(|_| BodyError::Malformed)?;
        Message::decode(self.message_type, self.body())
    }
}

/// Why [`open`] rejects a datagram. Every case but
/// [`OpenError::UnsupportedVersion`] is a drop with no response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    /// Step 1: longer than 1400 bytes ([CTL-04]).
    #[error("datagram is {0} bytes, more than 1400")]
    TooLong(usize),
    /// Step 2: not an array of 8 elements whose elements 0 to 6 have the
    /// types of 04 section 2.1, followed by one CBOR item.
    #[error("envelope is malformed")]
    Malformed,
    /// Step 3: the version is not 0. The receiver replies Error
    /// `UNSUPPORTED_VERSION` with a null system and no tag ([CTL-08]).
    #[error("envelope version {version} is not supported")]
    UnsupportedVersion {
        /// The version element.
        version: u64,
        /// The sender, the receiver of the Error.
        sender: SenderId,
        /// The request ID for the Error.
        request: RequestId,
        /// The type element.
        message_type: u16,
    },
    /// Step 4: the bytes after the envelope are not 16 (system ID) or 0
    /// (null system) ([CTL-07]).
    #[error("wrong number of bytes after the envelope")]
    TrailingBytes,
    /// Step 5: a null system on a type outside the pre-adoption set
    /// ([CTL-16]).
    #[error("null system on a type that needs a system")]
    NotPreAdoption,
    /// Step 6: the receiver is unadopted and the datagram has a system ID
    /// ([CTL-15]).
    #[error("unadopted receiver and a datagram with a system ID")]
    Unadopted,
    /// Step 6: the system ID is not the receiver's ([CTL-15]).
    #[error("another system ID")]
    OtherSystem,
    /// Step 6: the tag does not match ([CTL-14], [CTL-15]).
    #[error("tag does not match")]
    BadTag,
    /// Steps 5 and 6: `to` is not the receiver's ID, or is null on a master
    /// command or a response ([CTL-09]).
    #[error("`to` is not this receiver")]
    WrongRecipient,
}

impl OpenError {
    /// The error name of the `control-envelope` vector set (vectors/README.md
    /// section 3.5). `trailing` and `pre-adoption` are 04 errors that the set
    /// does not name.
    pub const fn vector_code(self) -> &'static str {
        match self {
            Self::TooLong(_) => "size",
            Self::Malformed => "cbor",
            Self::UnsupportedVersion { .. } => "version",
            Self::TrailingBytes => "trailing",
            Self::NotPreAdoption => "pre-adoption",
            Self::Unadopted | Self::OtherSystem => "system",
            Self::BadTag => "tag",
            Self::WrongRecipient => "to",
        }
    }
}

/// The parts of a well-formed envelope (step 2).
struct RawEnvelope {
    version: u64,
    header: Header,
    message_type: u16,
    body: Range<usize>,
}

impl RawEnvelope {
    /// Decodes step 2: a definite array of 8 elements, elements 0 to 6 with
    /// their types, and one well-formed item as element 7.
    ///
    /// An indefinite-length envelope is malformed here. It can never be
    /// deterministic ([CTL-06]), so this drop replaces a later `MALFORMED`.
    fn decode(datagram: &[u8]) -> Result<Self, decode::Error> {
        let mut d = Decoder::new(datagram);
        if d.array()? != Some(8) {
            return Err(decode::Error::message("envelope is not an array of 8"));
        }
        let version = d.u64()?;
        let system = Option::<SystemId>::decode(&mut d, &mut ())?;
        let sender = SenderId::decode(&mut d, &mut ())?;
        let to = Option::<SenderId>::decode(&mut d, &mut ())?;
        let epoch = Epoch(d.u32()?);
        let request = RequestId(d.u32()?);
        let message_type = d.u16()?;
        let start = d.position();
        d.skip()?;
        Ok(Self {
            version,
            header: Header {
                system,
                sender,
                to,
                epoch,
                request,
            },
            message_type,
            body: start..d.position(),
        })
    }
}

/// Checks `to` against [CTL-09]: it is `own`, or it is null on a request
/// that is not a master command.
///
/// A reserved or unknown type counts as a request that is not a master
/// command, so that it reaches step 9 and gets `UNKNOWN_TYPE` ([CTL-36]).
fn recipient_is_valid(to: Option<SenderId>, own: SenderId, message_type: u16) -> bool {
    match (to, MessageType::from_code(message_type)) {
        (Some(to), _) => to == own,
        (None, None) => true,
        (None, Some(ty)) => ty.kind() == Kind::Request && ty.auth() != Auth::MasterCommand,
    }
}

/// Runs steps 1 to 6 of the receive procedure [CTL-20] on `datagram`, for
/// the receiver `own` with `membership`. The `control-envelope` vector op
/// `open`.
///
/// Implements [CTL-04], [CTL-06] to [CTL-09], [CTL-14] to [CTL-16]. The tag
/// is computed over the envelope bytes as received and compared in constant
/// time ([CTL-14]).
///
/// # Errors
///
/// The [`OpenError`] of the first step that fails.
pub fn open<'d>(
    datagram: &'d [u8],
    own: SenderId,
    membership: Membership<'_>,
) -> Result<Opened<'d>, OpenError> {
    // Step 1.
    if datagram.len() > MAX_CONTROL_DATAGRAM {
        return Err(OpenError::TooLong(datagram.len()));
    }
    // Step 2.
    let raw = RawEnvelope::decode(datagram).map_err(|_| OpenError::Malformed)?;
    let header = raw.header;
    // Step 3.
    if raw.version != u64::from(CONTROL_VERSION) {
        return Err(OpenError::UnsupportedVersion {
            version: raw.version,
            sender: header.sender,
            request: header.request,
            message_type: raw.message_type,
        });
    }
    // Step 4.
    let (envelope, tag) = datagram.split_at(raw.body.end);
    let tag_len = if header.system.is_some() { TAG_LEN } else { 0 };
    if tag.len() != tag_len {
        return Err(OpenError::TrailingBytes);
    }
    // Steps 5 and 6.
    match (header.system, membership) {
        (None, _) => {
            if !MessageType::from_code(raw.message_type)
                .is_some_and(MessageType::allows_null_system)
            {
                return Err(OpenError::NotPreAdoption);
            }
        }
        (Some(_), Membership::Unadopted) => return Err(OpenError::Unadopted),
        (
            Some(system),
            Membership::Member {
                system: own_system,
                key,
            },
        ) => {
            if system != own_system {
                return Err(OpenError::OtherSystem);
            }
            key.verify(&[envelope], tag)
                .map_err(|_| OpenError::BadTag)?;
        }
    }
    if !recipient_is_valid(header.to, own, raw.message_type) {
        return Err(OpenError::WrongRecipient);
    }
    Ok(Opened {
        header,
        message_type: raw.message_type,
        envelope,
        body: raw.body,
    })
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::vec;

    use tunnel_types::{ClientId, DeviceId, TxnId};

    use super::*;
    use crate::body::Cancel;
    use crate::test_util::{DEVICE, MASTER, SYSTEM, SYSTEM_HEX, hex, system_key};

    /// The tagged example: the master sends Cancel `{0: 3}` to device 2 in
    /// epoch 7 with request ID 0x01020304. The tag is the first 16 bytes of
    /// HMAC-SHA256 with key 00..1f over the envelope ([CTL-13]), computed
    /// with an independent implementation.
    const TAGGED_ENVELOPE: &str = "88 00 50 3b1f6c2e8d4a4f5b9c7e0a1b2c3d4e5f 48 020000fffe000001 \
                                   48 020000fffe000002 07 1a 01020304 18 46 a1 00 03";
    const TAGGED_TAG: &str = "a1c285c5bc144f0e96077c5e53ab1ddc";

    fn tagged_header() -> Header {
        Header {
            system: Some(SYSTEM),
            sender: MASTER.into(),
            to: Some(DEVICE.into()),
            epoch: Epoch(7),
            request: RequestId(0x0102_0304),
        }
    }

    fn tagged() -> SealedDatagram {
        let body = Message::Cancel(Cancel { txn: TxnId(3) }).encode_body();
        seal(
            &tagged_header(),
            MessageType::Cancel.code(),
            &body,
            Some(&system_key()),
        )
        .unwrap()
    }

    fn member(key: &SystemKey) -> Membership<'_> {
        Membership::Member {
            system: SYSTEM,
            key,
        }
    }

    #[test]
    fn seal_tagged_is_byte_exact() {
        let sealed = tagged();
        assert_eq!(sealed.envelope(), hex(TAGGED_ENVELOPE));
        assert_eq!(sealed.tag(), Some(hex(TAGGED_TAG).as_slice()));
        assert_eq!(
            sealed.as_bytes(),
            [hex(TAGGED_ENVELOPE), hex(TAGGED_TAG)].concat()
        );

        let key = system_key();
        let opened = open(sealed.as_bytes(), DEVICE.into(), member(&key)).unwrap();
        assert_eq!(opened.header, tagged_header());
        assert_eq!(opened.message_type, 70);
        assert_eq!(opened.body(), hex("a1 00 03"));
        assert_eq!(
            opened.message(),
            Ok(Message::Cancel(Cancel { txn: TxnId(3) }))
        );
    }

    /// A pre-adoption Identify from a client with a null `to`: no tag
    /// ([CTL-06], [CTL-16]).
    #[test]
    fn seal_pre_adoption_is_byte_exact() {
        let client = ClientId::from_random([0x07, 1, 2, 3, 4, 5, 6, 7]);
        let header = Header {
            system: None,
            sender: client.into(),
            to: None,
            epoch: Epoch(0),
            request: RequestId(1),
        };
        let sealed = seal(&header, MessageType::Identify.code(), &hex("a0"), None).unwrap();
        let expected = hex("88 00 f6 48 0601020304050607 f6 00 01 10 a0");
        assert_eq!(sealed.as_bytes(), expected);
        assert_eq!(sealed.tag(), None);

        // An adopted device and an unadopted device both open it.
        let key = system_key();
        for membership in [member(&key), Membership::Unadopted] {
            let opened = open(&expected, DEVICE.into(), membership).unwrap();
            assert_eq!(opened.header, header);
            assert_eq!(opened.message(), Ok(Message::Identify));
        }
    }

    #[test]
    fn seal_errors() {
        let header = tagged_header();
        assert_eq!(
            seal(&header, 70, &hex("a0"), None),
            Err(SealError::KeyMismatch)
        );
        let key = system_key();
        assert_eq!(
            seal(&header, 70, &hex("a1 00"), Some(&key)),
            Err(SealError::Body)
        );
        assert_eq!(
            seal(&header, 70, &hex("a0 a0"), Some(&key)),
            Err(SealError::Body)
        );
        // [CTL-04]: 45 header bytes + body + 16 tag bytes. A body of 1339
        // bytes (a bstr of 1336) makes exactly 1400.
        let body = |len: u16| [&[0x59][..], &len.to_be_bytes(), &vec![0; len.into()]].concat();
        assert_eq!(
            seal(&header, 70, &body(1336), Some(&key))
                .unwrap()
                .as_bytes()
                .len(),
            1400
        );
        assert_eq!(
            seal(&header, 70, &body(1337), Some(&key)),
            Err(SealError::TooLarge(1401))
        );
    }

    /// Steps 1 to 6 of [CTL-20]: each drop, and the version error.
    #[test]
    fn open_errors() {
        let key = system_key();
        let datagram = tagged().into_bytes();
        let open_as =
            |bytes: &[u8], own: DeviceId| open(bytes, own.into(), member(&key)).map(|_| ());

        assert_eq!(
            open_as(&vec![0; 1401], DEVICE),
            Err(OpenError::TooLong(1401))
        );
        assert_eq!(open_as(&hex("87 00 f6"), DEVICE), Err(OpenError::Malformed));
        assert_eq!(
            open_as(&datagram[..datagram.len() - 17], DEVICE),
            Err(OpenError::Malformed)
        );

        let mut version_1 = datagram.clone();
        version_1[1] = 0x01;
        assert_eq!(
            open_as(&version_1, DEVICE),
            Err(OpenError::UnsupportedVersion {
                version: 1,
                sender: MASTER.into(),
                request: RequestId(0x0102_0304),
                message_type: 70,
            })
        );

        assert_eq!(
            open_as(&datagram[..datagram.len() - 1], DEVICE),
            Err(OpenError::TrailingBytes)
        );
        assert_eq!(
            open_as(&[datagram.as_slice(), &[0]].concat(), DEVICE),
            Err(OpenError::TrailingBytes)
        );

        let mut bad_tag = datagram.clone();
        *bad_tag.last_mut().unwrap() ^= 1;
        assert_eq!(open_as(&bad_tag, DEVICE), Err(OpenError::BadTag));

        // The tag covers `to`: the same command for another device.
        assert_eq!(open_as(&datagram, MASTER), Err(OpenError::WrongRecipient));
        assert_eq!(
            open(&datagram, DEVICE.into(), Membership::Unadopted).map(|_| ()),
            Err(OpenError::Unadopted)
        );
        let other = SystemId([0; 16]);
        assert_eq!(
            open(
                &datagram,
                DEVICE.into(),
                Membership::Member {
                    system: other,
                    key: &key
                }
            )
            .map(|_| ()),
            Err(OpenError::OtherSystem)
        );

        // A master command with a null `to`, validly tagged.
        let null_to = Header {
            to: None,
            ..tagged_header()
        };
        let sealed = seal(&null_to, 70, &hex("a1 00 03"), Some(&key)).unwrap();
        assert_eq!(
            open_as(sealed.as_bytes(), DEVICE),
            Err(OpenError::WrongRecipient)
        );

        // A null system on a type that needs one.
        let pre = Header {
            system: None,
            ..tagged_header()
        };
        let sealed = seal(&pre, 70, &hex("a1 00 03"), None).unwrap();
        assert_eq!(
            open_as(sealed.as_bytes(), DEVICE),
            Err(OpenError::NotPreAdoption)
        );
    }

    /// Steps 9 and 10 after a valid open: an unknown type, and an envelope
    /// whose header is not deterministic.
    #[test]
    fn open_then_message_errors() {
        let key = system_key();
        let header = Header {
            to: None,
            ..tagged_header()
        };
        let sealed = seal(&header, 200, &hex("a0"), Some(&key)).unwrap();
        let opened = open(sealed.as_bytes(), DEVICE.into(), member(&key)).unwrap();
        assert_eq!(opened.message(), Err(BodyError::UnknownType));

        // Epoch 7 in two bytes: well-formed, not deterministic.
        let envelope = hex(&format!(
            "88 00 50 {SYSTEM_HEX} 48 020000fffe000001 48 020000fffe000002 18 07 1a 01020304 18 46 a1 00 03"
        ));
        let datagram = [envelope.as_slice(), &key.tag(&[&envelope]).0].concat();
        let opened = open(&datagram, DEVICE.into(), member(&key)).unwrap();
        assert_eq!(opened.header.epoch, Epoch(7));
        assert_eq!(opened.message(), Err(BodyError::Malformed));
    }
}
