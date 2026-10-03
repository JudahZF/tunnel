//! The product datagram: envelope, bodies, tag and fragments (07 sections 4
//! and 5, `cddl/product.cddl`).
//!
//! Encoding is deterministic (RFC 8949 section 4.2.1, [PROD-08]). Decoding
//! accepts any definite-length encoding that minicbor reads, in any key
//! order, and ignores unknown map keys. It rejects indefinite lengths:
//! [PROD-12] permits a receiver to accept a non-deterministic envelope but
//! does not require it.

use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::ops::Range;

use minicbor::data::Type;
use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};
use tunnel_types::cbor;
use tunnel_types::constants::{
    MAX_PRODUCT_MESSAGE, PRODUCT_FRAGMENT_SIZE, PRODUCT_VERSION, PRODUCT_WINDOW_MESSAGES, TAG_LEN,
};
use tunnel_types::{DeviceId, EndpointId, SystemId, SystemKey};

/// The most fragments of one message: 65 536 / 1 024 = 64 ([PROD-17]).
pub const MAX_FRAGMENTS: usize = MAX_PRODUCT_MESSAGE / PRODUCT_FRAGMENT_SIZE;

/// The most partial entries in one ack: one per receive slot ([PROD-14]).
pub const MAX_PARTIAL: usize = PRODUCT_WINDOW_MESSAGES;

// ------------------------------------------------------------------ identifiers

/// A product namespace: the 16-bit number that names the product that owns a
/// message (07 section 10). CDDL `namespace`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Namespace(pub u16);

impl Namespace {
    /// Reserved. A device never sends it ([PROD-43]).
    pub const RESERVED: Self = Self(0);
    /// Tunnel test. Every active endpoint has the echo handler for it
    /// ([PROD-45]).
    pub const TEST: Self = Self(1);
    /// Lambda.
    pub const LAMBDA: Self = Self(2);
    /// Entangle.
    pub const ENTANGLE: Self = Self(3);
    /// Coherence.
    pub const COHERENCE: Self = Self(4);
    /// Observer.
    pub const OBSERVER: Self = Self(5);

    /// True for the private-use range, 32 768 to 65 535. A product must not
    /// ship with one of these ([PROD-43]).
    pub const fn is_private_use(self) -> bool {
        self.0 >= 0x8000
    }
}

/// The lane key: (source endpoint, destination endpoint, namespace, lane
/// number) (07 section 2). Order and reliability apply per lane.
///
/// `Ord` is the order in which the state machine visits lanes, so that its
/// outputs are deterministic ([PROD-47]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LaneKey {
    /// The endpoint that sends the data.
    pub source: EndpointId,
    /// The endpoint that receives the data.
    pub destination: EndpointId,
    /// The product namespace.
    pub namespace: Namespace,
    /// The lane number that the product picks.
    pub number: u16,
}

impl LaneKey {
    /// The first lane number of echo replies ([PROD-45]). Lower numbers
    /// carry echo requests.
    pub const ECHO_REPLY_FIRST: u16 = 0x8000;

    /// Returns the lane in the other direction: same namespace and lane
    /// number, source and destination swapped.
    #[must_use]
    pub const fn reverse(self) -> Self {
        Self {
            source: self.destination,
            destination: self.source,
            namespace: self.namespace,
            number: self.number,
        }
    }

    /// The lane of the echo reply to a message on this lane ([PROD-45]):
    /// [`Self::reverse`] with lane number n + 32 768. `None` when this lane
    /// already carries echo replies (n ≥ 32 768), which get no echo.
    #[must_use]
    pub const fn echo_reply(self) -> Option<Self> {
        if self.number >= Self::ECHO_REPLY_FIRST {
            return None;
        }
        let reverse = self.reverse();
        Some(Self {
            number: self.number | Self::ECHO_REPLY_FIRST,
            ..reverse
        })
    }
}

/// A session ID: random and never 0 ([PROD-23]). CDDL `session-id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(NonZeroU64);

impl SessionId {
    /// Returns the session ID with this value, or `None` for 0.
    pub const fn new(id: u64) -> Option<Self> {
        match NonZeroU64::new(id) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Returns the value.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// The message type, envelope key 7.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageType {
    /// 0: one fragment of a message.
    Data,
    /// 1: an ack.
    Ack,
    /// 2: an error.
    Error,
}

impl MessageType {
    /// Returns the wire value.
    pub const fn code(self) -> u8 {
        match self {
            Self::Data => 0,
            Self::Ack => 1,
            Self::Error => 2,
        }
    }

    /// Returns the type with this wire value, or `None` for an unknown type
    /// ([PROD-10] step 6).
    pub const fn from_code(code: u64) -> Option<Self> {
        match code {
            0 => Some(Self::Data),
            1 => Some(Self::Ack),
            2 => Some(Self::Error),
            _ => None,
        }
    }
}

/// An error code of the error body (07 section 5.3). CDDL `product-error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProductError {
    /// 1: the destination endpoint is not active on the receiver.
    NotHere,
    /// 2: no handler for the destination endpoint and namespace.
    NoHandler,
    /// 3: unknown message type, or a data body that breaks 5.1 or 5.4.
    Malformed,
    /// 4: the receiver has no lane state or buffer for the data.
    NoResources,
}

impl ProductError {
    /// Returns the wire value.
    pub const fn code(self) -> u64 {
        match self {
            Self::NotHere => 1,
            Self::NoHandler => 2,
            Self::Malformed => 3,
            Self::NoResources => 4,
        }
    }

    /// Returns the error with this code, or `None` for an unknown code. A
    /// sender treats an unknown code as [`ProductError::Malformed`]
    /// ([PROD-16]).
    pub const fn from_code(code: u64) -> Option<Self> {
        match code {
            1 => Some(Self::NotHere),
            2 => Some(Self::NoHandler),
            3 => Some(Self::Malformed),
            4 => Some(Self::NoResources),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ fragments

/// Returns the fragment count of a message of `length` bytes:
/// max(1, ⌈length / 1 024⌉). Implements [PROD-17].
pub const fn fragment_count(length: usize) -> usize {
    if length == 0 {
        1
    } else {
        length.div_ceil(PRODUCT_FRAGMENT_SIZE)
    }
}

/// Returns the bytes of fragment `index` in a message of `length` bytes:
/// [index × 1 024, min(length, (index + 1) × 1 024)). Returns `None` when
/// `index` is not below the fragment count. Implements [PROD-17].
pub fn fragment_range(length: usize, index: usize) -> Option<Range<usize>> {
    if index >= fragment_count(length) {
        return None;
    }
    // index < count, so start ≤ length and nothing overflows.
    let start = index * PRODUCT_FRAGMENT_SIZE;
    Some(start..length.min(start + PRODUCT_FRAGMENT_SIZE))
}

/// The bit map with one bit set for each fragment of a message of `length`
/// bytes. A message is complete, or fully acked, when its bit map equals
/// this.
pub(crate) fn fragment_mask(length: usize) -> u64 {
    let count = fragment_count(length).min(MAX_FRAGMENTS);
    u64::MAX >> (MAX_FRAGMENTS - count)
}

/// A message is longer than 65 536 bytes ([PROD-21] `too-large`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("product message is longer than 65536 bytes")]
pub struct MessageTooLarge;

/// Seals one data datagram for each fragment of `message`, in fragment
/// order. Implements [PROD-13] and [PROD-17]. This is the `fragment`
/// operation of the `product-channel` vector set.
///
/// # Errors
///
/// [`MessageTooLarge`] when `message` is longer than 65 536 bytes.
pub fn seal_message(
    key: &SystemKey,
    envelope: Envelope,
    session: SessionId,
    sequence: u64,
    base: u64,
    message: &[u8],
) -> Result<Vec<Vec<u8>>, MessageTooLarge> {
    if message.len() > MAX_PRODUCT_MESSAGE {
        return Err(MessageTooLarge);
    }
    Ok((0..fragment_count(message.len()))
        .filter_map(|index| DataBody::new(session, sequence, base, message, index))
        .map(|body| {
            Datagram {
                envelope,
                body: Body::Data(body),
            }
            .seal(key)
        })
        .collect())
}

// ------------------------------------------------------------------ bodies

/// The data body: one fragment of one message ([PROD-13]). CDDL `data-body`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataBody<'a> {
    /// Key 0: the session.
    pub session: SessionId,
    /// Key 1: the sequence number of this message.
    pub sequence: u64,
    /// Key 2: the oldest message that the sender has in flight.
    pub base: u64,
    /// Key 3: the length of the whole message. The receiver checks the range
    /// in step 5 of [PROD-33], so a decoded value can be above 65 536.
    pub length: u64,
    /// Key 4: the fragment index. The receiver checks it in step 5 of
    /// [PROD-33], so a decoded value can be above 63.
    pub index: u64,
    /// Key 5: the fragment bytes.
    pub fragment: &'a [u8],
}

impl<'a> DataBody<'a> {
    /// Returns the body for fragment `index` of `message`, or `None` when
    /// the message is longer than 65 536 bytes or `index` is not below the
    /// fragment count ([PROD-17]).
    pub fn new(
        session: SessionId,
        sequence: u64,
        base: u64,
        message: &'a [u8],
        index: usize,
    ) -> Option<Self> {
        if message.len() > MAX_PRODUCT_MESSAGE {
            return None;
        }
        let fragment = message.get(fragment_range(message.len(), index)?)?;
        Some(Self {
            session,
            sequence,
            base,
            length: message.len() as u64,
            index: index as u64,
            fragment,
        })
    }

    /// Decodes a data body. Checks the keys and types of [PROD-13], and that
    /// the session is not 0. It does not check the ranges of [PROD-18]: the
    /// receiver does that in step 5 of [PROD-33].
    ///
    /// # Errors
    ///
    /// [`BrokenData`] when the body breaks [PROD-13]. It holds the session
    /// and sequence that the body has, for the error reply ([PROD-15]).
    pub fn decode(body: &'a [u8]) -> Result<Self, BrokenData> {
        let mut fields: [Option<u64>; 5] = [None; 5];
        let mut fragment = None;
        let mut wrong_type = false;
        let mut d = Decoder::new(body);
        let walked = map_entries(&mut d, |key, d| {
            let field = match key {
                0 => &mut fields[0],
                1 => &mut fields[1],
                2 => &mut fields[2],
                3 => &mut fields[3],
                4 => &mut fields[4],
                5 if d.datatype()? == Type::Bytes => {
                    fragment = Some(d.bytes()?);
                    return Ok(());
                }
                5 => {
                    wrong_type = true;
                    return d.skip();
                }
                _ => return d.skip(),
            };
            if is_unsigned(d.datatype()?) {
                *field = Some(d.u64()?);
                Ok(())
            } else {
                wrong_type = true;
                d.skip()
            }
        });
        let [session, sequence, base, length, index] = fields;
        let session = session.and_then(SessionId::new);
        let whole = walked.is_ok() && d.position() == body.len() && !wrong_type;
        match (whole, session, sequence, base, length, index, fragment) {
            (
                true,
                Some(session),
                Some(sequence),
                Some(base),
                Some(length),
                Some(index),
                Some(fragment),
            ) => Ok(Self {
                session,
                sequence,
                base,
                length,
                index,
                fragment,
            }),
            _ => Err(BrokenData {
                session,
                sequence: sequence.unwrap_or(0),
            }),
        }
    }
}

impl<C> Encode<C> for DataBody<'_> {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.map(6)?
            .u8(0)?
            .u64(self.session.get())?
            .u8(1)?
            .u64(self.sequence)?
            .u8(2)?
            .u64(self.base)?
            .u8(3)?
            .u64(self.length)?
            .u8(4)?
            .u64(self.index)?
            .u8(5)?
            .bytes(self.fragment)?
            .ok()
    }
}

/// A data body that breaks [PROD-13]. The receiver answers it with error
/// `malformed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("data body does not match 07 section 5.1")]
pub struct BrokenData {
    /// The session of the body, when key 0 holds a non-zero integer.
    pub session: Option<SessionId>,
    /// The sequence of the body, or 0 when key 1 does not hold an integer.
    pub sequence: u64,
}

/// One partial entry of an ack: the fragments held of one message
/// ([PROD-14]). CDDL `partial`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Partial {
    /// The message sequence number.
    pub sequence: u64,
    /// Bit *i* (value 2^*i*) is set when fragment *i* is held.
    pub received: u64,
}

impl<C> Encode<C> for Partial {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(2)?.u64(self.sequence)?.u64(self.received)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for Partial {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        if d.array()? != Some(2) {
            return Err(decode::Error::message("partial entry must have 2 elements").at(position));
        }
        Ok(Self {
            sequence: d.u64()?,
            received: d.u64()?,
        })
    }
}

/// The ack body ([PROD-14]). CDDL `ack-body`.
///
/// `partial` holds at most [`MAX_PARTIAL`] entries in ascending sequence
/// order. The encoder writes the entries as they are; the state machine
/// never makes more than 8. An empty list leaves key 2 out. The decoder
/// checks the count (1 to 8) but not the order, because the sender does
/// not depend on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AckBody {
    /// Key 0: the session from the data.
    pub session: SessionId,
    /// Key 1: the lowest sequence number not yet delivered to the product.
    pub next: u64,
    /// Key 2: one entry per message at or above `next` with a fragment held.
    pub partial: Vec<Partial>,
}

impl<C> Encode<C> for AckBody {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        let keys = if self.partial.is_empty() { 2 } else { 3 };
        e.map(keys)?
            .u8(0)?
            .u64(self.session.get())?
            .u8(1)?
            .u64(self.next)?;
        if !self.partial.is_empty() {
            e.u8(2)?.array(self.partial.len() as u64)?;
            for entry in &self.partial {
                e.encode_with(entry, ctx)?;
            }
        }
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for AckBody {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let (mut session, mut next, mut partial) = (None, None, Vec::new());
        map_entries(d, |key, d| {
            match key {
                0 => session = Some(d.u64()?),
                1 => next = Some(d.u64()?),
                2 => partial = decode_partial(d)?,
                _ => d.skip()?,
            }
            Ok(())
        })?;
        match (session.and_then(SessionId::new), next) {
            (Some(session), Some(next)) => Ok(Self {
                session,
                next,
                partial,
            }),
            _ => Err(decode::Error::message("ack needs a non-zero session and next").at(position)),
        }
    }
}

/// Decodes `[1*8 partial]`.
fn decode_partial(d: &mut Decoder<'_>) -> Result<Vec<Partial>, decode::Error> {
    let position = d.position();
    match d.array()? {
        Some(count @ 1..=8) => (0..count).map(|_| d.decode()).collect(),
        _ => Err(decode::Error::message("ack needs 1 to 8 partial entries").at(position)),
    }
}

/// The error body ([PROD-15]). CDDL `error-body`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorBody {
    /// Key 0: the session of the datagram that caused the error. `None`
    /// encodes as 0, for a datagram with no session.
    pub session: Option<SessionId>,
    /// Key 1: the sequence of the datagram that caused the error, or 0.
    pub sequence: u64,
    /// Key 2: the error code. It can be a code that [`ProductError`] does
    /// not know ([PROD-16]).
    pub code: u64,
}

impl<C> Encode<C> for ErrorBody {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.map(3)?
            .u8(0)?
            .u64(self.session.map_or(0, SessionId::get))?
            .u8(1)?
            .u64(self.sequence)?
            .u8(2)?
            .u64(self.code)?
            .ok()
    }
}

impl<'b, C> Decode<'b, C> for ErrorBody {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let mut fields: [Option<u64>; 3] = [None; 3];
        map_entries(d, |key, d| {
            match key {
                0 => fields[0] = Some(d.u64()?),
                1 => fields[1] = Some(d.u64()?),
                2 => fields[2] = Some(d.u64()?),
                _ => d.skip()?,
            }
            Ok(())
        })?;
        match fields {
            [Some(session), Some(sequence), Some(code)] => Ok(Self {
                session: SessionId::new(session),
                sequence,
                code,
            }),
            _ => Err(decode::Error::message("error body key is missing").at(position)),
        }
    }
}

/// The body of a datagram: envelope keys 7 (message type) and 8 (body).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body<'a> {
    /// A data fragment.
    Data(DataBody<'a>),
    /// An ack.
    Ack(AckBody),
    /// An error.
    Error(ErrorBody),
}

impl Body<'_> {
    /// Returns the message type (envelope key 7).
    pub const fn message_type(&self) -> MessageType {
        match self {
            Self::Data(_) => MessageType::Data,
            Self::Ack(_) => MessageType::Ack,
            Self::Error(_) => MessageType::Error,
        }
    }
}

impl<C> Encode<C> for Body<'_> {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        match self {
            Self::Data(body) => body.encode(e, ctx),
            Self::Ack(body) => body.encode(e, ctx),
            Self::Error(body) => body.encode(e, ctx),
        }
    }
}

// ------------------------------------------------------------------ envelope

/// Envelope keys 1 to 6 ([PROD-09]). Key 0, the version, is always 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Envelope {
    /// Key 1: the system ID.
    pub system: SystemId,
    /// Key 2: the device that sends this datagram.
    pub sender: DeviceId,
    /// Keys 3 to 6: the lane key. Acks and errors carry it unchanged.
    pub lane: LaneKey,
}

/// One product datagram: envelope and body. The `Encode` impl writes the
/// envelope; [`Datagram::seal`] adds the tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram<'a> {
    /// Envelope keys 1 to 6.
    pub envelope: Envelope,
    /// Envelope keys 7 and 8.
    pub body: Body<'a>,
}

impl Datagram<'_> {
    /// Returns the UDP payload: the deterministic envelope followed by the
    /// first 16 bytes of HMAC-SHA256(system key, envelope). Implements
    /// [PROD-08] and [PROD-09].
    pub fn seal(&self, key: &SystemKey) -> Vec<u8> {
        let mut datagram = cbor::encode(self);
        let tag = key.tag(&[&datagram]);
        datagram.extend_from_slice(&tag.0);
        datagram
    }
}

impl<C> Encode<C> for Datagram<'_> {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        let Envelope {
            system,
            sender,
            lane,
        } = &self.envelope;
        e.map(9)?
            .u8(0)?
            .u8(PRODUCT_VERSION)?
            .u8(1)?
            .bytes(&system.0)?
            .u8(2)?
            .bytes(&sender.0)?
            .u8(3)?
            .bytes(&lane.source.0)?
            .u8(4)?
            .bytes(&lane.destination.0)?
            .u8(5)?
            .u16(lane.namespace.0)?
            .u8(6)?
            .u16(lane.number)?
            .u8(7)?
            .u8(self.body.message_type().code())?
            .u8(8)?
            .encode_with(&self.body, ctx)?
            .ok()
    }
}

// ------------------------------------------------------------------ receive

/// Why a datagram is dropped in steps 1 to 5 of [PROD-10]. A device sends
/// nothing in reply ([PROD-11]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum DropReason {
    /// Step 1: shorter than 17 bytes.
    #[error("datagram is shorter than 17 bytes")]
    Short,
    /// Step 2: the tag does not match.
    #[error("tag does not match")]
    Tag,
    /// Step 3: the envelope is not a map with every key of 07 section 4.1.
    #[error("envelope does not match 07 section 4.1")]
    Envelope,
    /// Step 4: the version is not 0.
    #[error("unsupported product channel version")]
    Version,
    /// Step 5: another system ID.
    #[error("datagram is for another system")]
    System,
}

/// A datagram that passed steps 1 to 5 of [PROD-10]. The body is not decoded
/// yet, because the receive steps check it at different points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened<'a> {
    /// Envelope keys 1 to 6.
    pub envelope: Envelope,
    /// Envelope key 7, which can be unknown ([PROD-10] step 6).
    pub message_type: u64,
    /// Envelope key 8: the CBOR bytes of the body map.
    pub body: &'a [u8],
}

/// Why [`Opened::body`] cannot decode a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BodyError {
    /// The message type is not 0, 1 or 2.
    #[error("unknown message type {0}")]
    UnknownType(u64),
    /// The data body breaks [PROD-13].
    #[error(transparent)]
    Data(BrokenData),
    /// The ack body breaks [PROD-14].
    #[error("ack body does not match 07 section 5.2")]
    Ack,
    /// The error body breaks [PROD-15].
    #[error("error body does not match 07 section 5.3")]
    Error,
}

impl<'a> Opened<'a> {
    /// Decodes the body for the message type.
    ///
    /// # Errors
    ///
    /// [`BodyError`] for an unknown type or a body that breaks its CDDL.
    pub fn body(&self) -> Result<Body<'a>, BodyError> {
        match MessageType::from_code(self.message_type) {
            None => Err(BodyError::UnknownType(self.message_type)),
            Some(MessageType::Data) => DataBody::decode(self.body)
                .map(Body::Data)
                .map_err(BodyError::Data),
            Some(MessageType::Ack) => cbor::decode(self.body)
                .map(Body::Ack)
                .map_err(|_| BodyError::Ack),
            Some(MessageType::Error) => cbor::decode(self.body)
                .map(Body::Error)
                .map_err(|_| BodyError::Error),
        }
    }

    /// Decodes an envelope with keys 0 to 8. Returns the version and the
    /// datagram.
    fn decode(bytes: &'a [u8]) -> Result<(u64, Self), decode::Error> {
        let mut d = Decoder::new(bytes);
        let mut version = None;
        let (mut system, mut sender) = (None, None);
        let (mut source, mut destination) = (None, None);
        let (mut namespace, mut number) = (None, None);
        let (mut message_type, mut body) = (None, None);
        map_entries(&mut d, |key, d| {
            match key {
                0 => version = Some(d.u64()?),
                1 => system = Some(d.decode()?),
                2 => sender = Some(d.decode()?),
                3 => source = Some(d.decode()?),
                4 => destination = Some(d.decode()?),
                5 => namespace = Some(Namespace(d.u16()?)),
                6 => number = Some(d.u16()?),
                7 => message_type = Some(d.u64()?),
                8 => body = Some(raw_map(d, bytes)?),
                _ => d.skip()?,
            }
            Ok(())
        })?;
        if d.position() != bytes.len() {
            return Err(decode::Error::message("bytes follow the envelope").at(d.position()));
        }
        let missing = || decode::Error::message("envelope key is missing");
        let lane = LaneKey {
            source: source.ok_or_else(missing)?,
            destination: destination.ok_or_else(missing)?,
            namespace: namespace.ok_or_else(missing)?,
            number: number.ok_or_else(missing)?,
        };
        let opened = Self {
            envelope: Envelope {
                system: system.ok_or_else(missing)?,
                sender: sender.ok_or_else(missing)?,
                lane,
            },
            message_type: message_type.ok_or_else(missing)?,
            body: body.ok_or_else(missing)?,
        };
        Ok((version.ok_or_else(missing)?, opened))
    }
}

/// Runs steps 1 to 5 of [PROD-10] on one UDP payload: length, tag (over the
/// envelope bytes as received, in constant time, [PROD-12]), envelope,
/// version and system ID.
///
/// # Errors
///
/// [`DropReason`] for the first step that fails.
pub fn open<'a>(
    datagram: &'a [u8],
    key: &SystemKey,
    system: SystemId,
) -> Result<Opened<'a>, DropReason> {
    let split = datagram
        .len()
        .checked_sub(TAG_LEN)
        .filter(|&envelope_len| envelope_len > 0)
        .ok_or(DropReason::Short)?;
    let (envelope, tag) = datagram.split_at(split);
    key.verify(&[envelope], tag).map_err(|_| DropReason::Tag)?;
    let (version, opened) = Opened::decode(envelope).map_err(|_| DropReason::Envelope)?;
    if version != u64::from(PRODUCT_VERSION) {
        return Err(DropReason::Version);
    }
    if opened.envelope.system != system {
        return Err(DropReason::System);
    }
    Ok(opened)
}

// ------------------------------------------------------------------ decode helpers

fn is_unsigned(datatype: Type) -> bool {
    matches!(datatype, Type::U8 | Type::U16 | Type::U32 | Type::U64)
}

/// Walks a definite-length map. Calls `entry` with each key that is an
/// unsigned integer; `entry` must consume the value. Skips entries with other
/// keys: receivers ignore unknown keys.
fn map_entries<'b>(
    d: &mut Decoder<'b>,
    mut entry: impl FnMut(u64, &mut Decoder<'b>) -> Result<(), decode::Error>,
) -> Result<(), decode::Error> {
    let position = d.position();
    let count = d
        .map()?
        .ok_or_else(|| decode::Error::message("indefinite-length map").at(position))?;
    for _ in 0..count {
        if is_unsigned(d.datatype()?) {
            let key = d.u64()?;
            entry(key, d)?;
        } else {
            d.skip()?;
            d.skip()?;
        }
    }
    Ok(())
}

/// Returns the bytes of the definite-length map at the decoder position, and
/// moves past it.
fn raw_map<'b>(d: &mut Decoder<'b>, input: &'b [u8]) -> Result<&'b [u8], decode::Error> {
    let start = d.position();
    if d.datatype()? != Type::Map {
        return Err(decode::Error::message("body must be a definite-length map").at(start));
    }
    d.skip()?;
    input
        .get(start..d.position())
        .ok_or_else(|| decode::Error::message("body is out of bounds").at(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const SYSTEM: SystemId = SystemId([
        0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d, 0x4e,
        0x5f,
    ]);
    const SENDER: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x01]);

    fn key() -> SystemKey {
        SystemKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()))
    }

    fn endpoint(last: u8) -> EndpointId {
        let mut id = [0x01, 0x92, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 0];
        id[15] = last;
        EndpointId(id)
    }

    fn envelope(namespace: u16, number: u16) -> Envelope {
        Envelope {
            system: SYSTEM,
            sender: SENDER,
            lane: LaneKey {
                source: endpoint(1),
                destination: endpoint(2),
                namespace: Namespace(namespace),
                number,
            },
        }
    }

    fn session(id: u64) -> SessionId {
        SessionId::new(id).unwrap()
    }

    /// The table of 07 section 5.4, through `seal_message` and `open`, with
    /// sequence and base at 2^64 − 1 (vector set `product-channel`,
    /// `fragment`).
    #[test]
    fn fragment_table() {
        for (length, fragments, last) in [
            (0, 1, 0),
            (1, 1, 1),
            (1024, 1, 1024),
            (1025, 2, 1),
            (65_536, 64, 1024),
        ] {
            assert_eq!(fragment_count(length), fragments);
            assert_eq!(fragment_range(length, fragments - 1).unwrap().len(), last);
            assert_eq!(fragment_range(length, fragments), None);

            let message: Vec<u8> = (0..length)
                .map(|i| u8::try_from(i % 251).unwrap())
                .collect();
            let datagrams = seal_message(
                &key(),
                envelope(1, 0),
                session(u64::MAX),
                u64::MAX,
                u64::MAX,
                &message,
            )
            .unwrap();
            assert_eq!(datagrams.len(), fragments);
            let mut joined = Vec::new();
            for (index, datagram) in datagrams.iter().enumerate() {
                let opened = open(datagram, &key(), SYSTEM).unwrap();
                let Ok(Body::Data(body)) = opened.body() else {
                    panic!("not a data body");
                };
                assert_eq!(body.index, index as u64);
                assert_eq!(body.length, length as u64);
                assert_eq!((body.sequence, body.base), (u64::MAX, u64::MAX));
                joined.extend_from_slice(body.fragment);
            }
            assert_eq!(joined, message);
        }
        assert_eq!(
            seal_message(&key(), envelope(1, 0), session(1), 0, 0, &vec![0; 65_537]),
            Err(MessageTooLarge)
        );
    }

    /// The table of 07 section 5.5: every integer at its largest value.
    #[test]
    fn largest_datagram_sizes() {
        let envelope = envelope(u16::MAX, u16::MAX);
        let message = vec![0xa5; 65_536];
        let data = DataBody::new(session(u64::MAX), u64::MAX, u64::MAX, &message, 63).unwrap();
        let ack = AckBody {
            session: session(u64::MAX),
            next: u64::MAX,
            partial: vec![
                Partial {
                    sequence: u64::MAX,
                    received: u64::MAX,
                };
                MAX_PARTIAL
            ],
        };
        let error = ErrorBody {
            session: Some(session(u64::MAX)),
            sequence: u64::MAX,
            code: ProductError::NoResources.code(),
        };
        for (body, body_len, datagram_len) in [
            (Body::Data(data), 1068, 1162),
            (Body::Ack(ack), 175, 269),
            (Body::Error(error), 23, 117),
        ] {
            let body_bytes = cbor::encode(&body);
            assert_eq!(body_bytes.len(), body_len);
            let datagram = Datagram { envelope, body }.seal(&key());
            assert_eq!(datagram.len(), datagram_len);
            assert_eq!(datagram.len() - body_len - TAG_LEN, 78, "envelope part");
            assert!(datagram.len() <= tunnel_types::constants::MAX_CONTROL_DATAGRAM);
            let envelope_bytes = &datagram[..datagram.len() - TAG_LEN];
            assert_eq!(cbor::check_deterministic(envelope_bytes), Ok(()));

            let opened = open(&datagram, &key(), SYSTEM).unwrap();
            assert_eq!(opened.envelope, envelope);
            assert_eq!(opened.body, body_bytes.as_slice());
        }
    }

    /// Byte-exact ack datagram with one partial entry. The expected envelope
    /// is written by hand from `cddl/product.cddl`.
    #[test]
    fn ack_datagram_bytes() {
        let datagram = Datagram {
            envelope: envelope(1, 7),
            body: Body::Ack(AckBody {
                session: session(0x0123_4567_89ab_cdef),
                next: 3,
                partial: vec![Partial {
                    sequence: 4,
                    received: 3,
                }],
            }),
        };
        let expected = hex::decode(concat!(
            "a9",                                   // map, 9 pairs
            "0000",                                 // 0: version 0
            "01503b1f6c2e8d4a4f5b9c7e0a1b2c3d4e5f", // 1: system ID
            "0248020000fffe000001",                 // 2: sender
            "035001920000000070008000000000000001", // 3: source endpoint
            "045001920000000070008000000000000002", // 4: destination endpoint
            "0501",                                 // 5: namespace 1
            "0607",                                 // 6: lane 7
            "0701",                                 // 7: ack
            "08a3001b0123456789abcdef",             // 8: {0: session,
            "0103",                                 //     1: 3,
            "0281820403",                           //     2: [[4, 3]]}
        ))
        .unwrap();
        let sealed = datagram.seal(&key());
        assert_eq!(&sealed[..expected.len()], expected.as_slice());
        assert_eq!(sealed[expected.len()..], key().tag(&[&expected]).0);

        let opened = open(&sealed, &key(), SYSTEM).unwrap();
        assert_eq!(opened.body(), Ok(datagram.body));
    }

    /// Steps 1 to 5 of [PROD-10] drop in order.
    #[test]
    fn open_drops_in_step_order() {
        let good = Datagram {
            envelope: envelope(1, 0),
            body: Body::Error(ErrorBody {
                session: None,
                sequence: 0,
                code: 99,
            }),
        };
        let sealed = good.seal(&key());
        assert!(open(&sealed, &key(), SYSTEM).is_ok());

        assert_eq!(open(&sealed[..16], &key(), SYSTEM), Err(DropReason::Short));
        let mut bad_tag = sealed.clone();
        *bad_tag.last_mut().unwrap() ^= 1;
        assert_eq!(open(&bad_tag, &key(), SYSTEM), Err(DropReason::Tag));
        assert_eq!(
            open(&sealed, &key(), SystemId([0; 16])),
            Err(DropReason::System)
        );

        let reseal = |envelope: &[u8]| {
            let mut bytes = envelope.to_vec();
            bytes.extend_from_slice(&key().tag(&[envelope]).0);
            bytes
        };
        let envelope_bytes = &sealed[..sealed.len() - TAG_LEN];
        // A control envelope is an array, so step 3 drops it (07 section 12).
        assert_eq!(
            open(&reseal(&[0x82, 0x00, 0x00]), &key(), SYSTEM),
            Err(DropReason::Envelope)
        );
        // Bytes after the map.
        let mut trailing = envelope_bytes.to_vec();
        trailing.push(0x00);
        assert_eq!(
            open(&reseal(&trailing), &key(), SYSTEM),
            Err(DropReason::Envelope)
        );
        // Version 1 (key 0 holds 0 in byte 2).
        let mut version = envelope_bytes.to_vec();
        version[2] = 0x01;
        assert_eq!(
            open(&reseal(&version), &key(), SYSTEM),
            Err(DropReason::Version)
        );
        // Key 8 removed: the map claims 8 pairs and ends before key 8.
        let body_at = envelope_bytes.len() - cbor::encode(&good.body).len() - 1;
        let mut missing = envelope_bytes[..body_at].to_vec();
        missing[0] = 0xa8;
        assert_eq!(
            open(&reseal(&missing), &key(), SYSTEM),
            Err(DropReason::Envelope)
        );
    }

    /// A broken data body keeps the session and sequence for the error reply
    /// ([PROD-15]); session 0 is broken.
    #[test]
    fn broken_data_body() {
        // {0: 5, 1: 9, 2: 0, 3: 1, 4: 0} with key 5 missing.
        let missing = hex::decode("a5000501090200030104 00".replace(' ', "")).unwrap();
        assert_eq!(
            DataBody::decode(&missing),
            Err(BrokenData {
                session: Some(session(5)),
                sequence: 9
            })
        );
        // Session 0, and a text string in key 3.
        let zero = hex::decode("a6000001090200036161040005 40".replace(' ', "")).unwrap();
        assert_eq!(
            DataBody::decode(&zero),
            Err(BrokenData {
                session: None,
                sequence: 9
            })
        );
        // An unknown key is ignored.
        let extra = hex::decode("a700050109020003010400054161 0a00".replace(' ', "")).unwrap();
        assert_eq!(
            DataBody::decode(&extra).map(|body| body.fragment),
            Ok(&b"a"[..])
        );
    }
}
