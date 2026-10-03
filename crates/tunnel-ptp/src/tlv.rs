//! The Tunnel Announce TLV (02 section 6): layout, HMAC seal, and the
//! validation of a valid Tunnel Announce.

use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};

use tunnel_types::constants::{
    ANNOUNCE_TLV_ORGANIZATION_ID, ANNOUNCE_TLV_ORGANIZATION_SUBTYPE, ANNOUNCE_TLV_TYPE, TAG_LEN,
};
use tunnel_types::{ControlAddresses, DeviceId, Epoch, SystemId, SystemKey, Tag};

use crate::message::{
    ANNOUNCE_LEN, Announce, Body, DecodeError, Header, Message, SDO_ID, decode_framed,
};

/// lengthField of the Tunnel TLV without control addresses: the TLV
/// lengthField is `44 + 6 × n` (02 section 6.1).
pub const TLV_LENGTH_BASE: u16 = 44;
/// Bytes per control address: IPv4 address and UDP port.
pub const CONTROL_ADDRESS_LEN: u16 = 6;
/// Offset of the first control address from the start of the TLV value
/// (after tlvType and lengthField): organizationId, organizationSubType,
/// systemId, epoch, flags and addressCount.
const ADDRESSES_OFFSET: usize = 28;
/// The flags bit that marks an established master (02 section 6.1).
const FLAG_ESTABLISHED: u8 = 0x01;
/// The correctionField position in the header (bytes 8 to 15).
const CORRECTION: core::ops::Range<usize> = 8..16;

/// The content of a Tunnel Announce TLV, without the hmac (02 section 6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TunnelTlv {
    /// systemId.
    pub system_id: SystemId,
    /// epoch: `E_s` in the claiming state ([TIME-27]), `E_m` in the master
    /// state ([TIME-28]).
    pub epoch: Epoch,
    /// flags bit 0: 1 in the master state, 0 in the claiming state.
    pub established: bool,
    /// `controlAddress[n]`.
    pub control: ControlAddresses,
}

impl TunnelTlv {
    /// Returns the TLV lengthField: `44 + 6 × n`.
    pub fn length_field(&self) -> u16 {
        TLV_LENGTH_BASE + CONTROL_ADDRESS_LEN * u16::from(self.control.count())
    }

    /// Writes the TLV with a zero hmac.
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&ANNOUNCE_TLV_TYPE.to_be_bytes());
        out.extend_from_slice(&self.length_field().to_be_bytes());
        out.extend_from_slice(&ANNOUNCE_TLV_ORGANIZATION_ID);
        out.extend_from_slice(&ANNOUNCE_TLV_ORGANIZATION_SUBTYPE);
        out.extend_from_slice(&self.system_id.0);
        out.extend_from_slice(&self.epoch.0.to_be_bytes());
        out.push(if self.established {
            FLAG_ESTABLISHED
        } else {
            0
        });
        out.push(self.control.count());
        for address in self.control.iter() {
            out.extend_from_slice(&address.ip().octets());
            out.extend_from_slice(&address.port().to_be_bytes());
        }
        out.extend_from_slice(&[0; TAG_LEN]);
    }

    /// Reads the TLV value (the bytes after lengthField) of a TLV that has
    /// the Tunnel organizationId and organizationSubType. Returns the TLV
    /// and the hmac. Implements [TIME-22] check 3.
    fn read(value: &[u8]) -> Result<(Self, &[u8]), AnnounceError> {
        let (head, addresses) = value
            .split_first_chunk::<ADDRESSES_OFFSET>()
            .ok_or(AnnounceError::Length)?;
        let (_organization, rest) = head.split_at(6);
        let (system_id, rest) = rest.split_at(16);
        let (epoch, rest) = rest.split_at(4);
        let &[flags, count] = rest else {
            return Err(AnnounceError::Length);
        };
        let n = usize::from(count);
        if !(1..=2).contains(&n) || value.len() != ADDRESSES_OFFSET + 6 * n + TAG_LEN {
            return Err(AnnounceError::Length);
        }
        let (addresses, hmac) = addresses.split_at(6 * n);
        let mut parsed = addresses.chunks_exact(6).map(|entry| {
            SocketAddrV4::new(
                Ipv4Addr::new(entry[0], entry[1], entry[2], entry[3]),
                u16::from_be_bytes([entry[4], entry[5]]),
            )
        });
        let a = parsed.next().ok_or(AnnounceError::Length)?;
        let tlv = Self {
            system_id: SystemId(system_id.try_into().map_err(|_| AnnounceError::Length)?),
            epoch: Epoch(u32::from_be_bytes(
                epoch.try_into().map_err(|_| AnnounceError::Length)?,
            )),
            // Flags bits 1 to 7 are sent as 0. A receiver ignores them, so
            // a later version can use them.
            established: flags & FLAG_ESTABLISHED != 0,
            control: ControlAddresses {
                a,
                b: parsed.next(),
            },
        };
        Ok((tlv, hmac))
    }
}

/// A sealed Announce: the whole PTP message with its Tunnel TLV and hmac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedAnnounce {
    bytes: Vec<u8>,
    tag: Tag,
}

impl SealedAnnounce {
    /// Returns the whole PTP message.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the Tunnel TLV, hmac included: the bytes after the Announce
    /// body.
    pub fn tlv(&self) -> &[u8] {
        &self.bytes[ANNOUNCE_LEN..]
    }

    /// Returns the hmac.
    pub const fn tag(&self) -> Tag {
        self.tag
    }

    /// Returns the whole PTP message.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Encodes an Announce with one Tunnel TLV, the last and only TLV, and
/// seals it. Implements [TIME-20] and the TLV part of [TIME-21].
///
/// The hmac is the first 16 bytes of HMAC-SHA256(system key, M), where M
/// is the whole message with the correctionField and the hmac set to zero.
/// The correctionField of `header` is sent as given.
pub fn seal_announce(
    header: &Header,
    announce: &Announce,
    tlv: &TunnelTlv,
    key: &SystemKey,
) -> SealedAnnounce {
    let message_length = ANNOUNCE_LEN + 4 + usize::from(tlv.length_field());
    let mut bytes = Vec::with_capacity(message_length);
    Message {
        header: *header,
        body: Body::Announce(*announce),
    }
    .write(message_length, &mut bytes);
    tlv.write(&mut bytes);
    // The hmac field is still zero, so only the correctionField needs a
    // zero part.
    let tag = key.tag(&[
        &bytes[..CORRECTION.start],
        &[0; 8],
        &bytes[CORRECTION.end..],
    ]);
    bytes[message_length - TAG_LEN..].copy_from_slice(&tag.0);
    SealedAnnounce { bytes, tag }
}

/// An Announce whose Tunnel TLV verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VerifiedAnnounce {
    /// The common header.
    pub header: Header,
    /// The Announce body.
    pub announce: Announce,
    /// The Tunnel TLV.
    pub tlv: TunnelTlv,
}

/// Verifies the Tunnel TLV of an Announce: [TIME-22] check 1 without the
/// domain (versionPTP and sdoId), and checks 2 to 5 (one Tunnel TLV, the
/// last; its length; the system ID; the hmac, in constant time).
///
/// This is the `verify` operation of the `announce-tlv` vector set. Use
/// [`AnnounceContext::validate`] for the full check of a valid Tunnel
/// Announce.
///
/// # Errors
///
/// The [`AnnounceError`] of the first check that fails.
pub fn verify_announce(
    bytes: &[u8],
    key: &SystemKey,
    system_id: SystemId,
) -> Result<VerifiedAnnounce, AnnounceError> {
    let (message, message_length) = decode_framed(bytes).map_err(|error| match error {
        DecodeError::Version(_) => AnnounceError::Version,
        other => AnnounceError::Malformed(other),
    })?;
    let Body::Announce(announce) = message.body else {
        return Err(AnnounceError::NotAnnounce);
    };
    if message.header.sdo_id != SDO_ID {
        return Err(AnnounceError::Sdo);
    }
    // decode_framed checked ANNOUNCE_LEN ≤ messageLength ≤ bytes.len().
    let message_bytes = &bytes[..message_length];
    let (tlv_offset, value) = find_tunnel_tlv(&message_bytes[ANNOUNCE_LEN..])?;
    let (tlv, hmac) = TunnelTlv::read(value)?;
    if tlv.system_id != system_id {
        return Err(AnnounceError::System);
    }
    // The Tunnel TLV is the last TLV, so the hmac ends the message.
    let hmac_start = ANNOUNCE_LEN + tlv_offset + 4 + value.len() - TAG_LEN;
    key.verify(
        &[
            &message_bytes[..CORRECTION.start],
            &[0; 8],
            &message_bytes[CORRECTION.end..hmac_start],
            &[0; TAG_LEN],
        ],
        hmac,
    )
    .map_err(|_| AnnounceError::Hmac)?;
    Ok(VerifiedAnnounce {
        header: message.header,
        announce,
        tlv,
    })
}

/// Walks the TLVs after the Announce body. Returns the offset (from the
/// first TLV) and the value of the one Tunnel TLV. Implements [TIME-22]
/// check 2.
fn find_tunnel_tlv(mut suffix: &[u8]) -> Result<(usize, &[u8]), AnnounceError> {
    let mut offset = 0;
    let mut found = None;
    let mut count = 0_u32;
    let mut last_is_tunnel = false;
    let mut foreign_organization = false;
    while !suffix.is_empty() {
        let (&[t0, t1, l0, l1], rest) = suffix
            .split_first_chunk::<4>()
            .ok_or(AnnounceError::Length)?;
        let length = usize::from(u16::from_be_bytes([l0, l1]));
        let value = rest.get(..length).ok_or(AnnounceError::Length)?;
        last_is_tunnel = false;
        if u16::from_be_bytes([t0, t1]) == ANNOUNCE_TLV_TYPE {
            let (organization, subtype) = value
                .first_chunk::<6>()
                .ok_or(AnnounceError::Length)?
                .split_at(3);
            if organization == ANNOUNCE_TLV_ORGANIZATION_ID
                && subtype == ANNOUNCE_TLV_ORGANIZATION_SUBTYPE
            {
                count += 1;
                found = Some((offset, value));
                last_is_tunnel = true;
            } else {
                foreign_organization = true;
            }
        }
        offset += 4 + length;
        suffix = &rest[length..];
    }
    match (found, count, last_is_tunnel) {
        (Some(found), 1, true) => Ok(found),
        (Some(_), 1, false) => Err(AnnounceError::NotLast),
        (Some(_), _, _) => Err(AnnounceError::DuplicateTlv),
        (None, _, _) if foreign_organization => Err(AnnounceError::Organization),
        (None, _, _) => Err(AnnounceError::NoTlv),
    }
}

/// What a device checks an Announce against ([TIME-22]).
#[derive(Clone, Copy, Debug)]
pub struct AnnounceContext<'a> {
    /// The system key.
    pub key: &'a SystemKey,
    /// The device's system ID (check 4).
    pub system_id: SystemId,
    /// The system's PTP domain (check 1).
    pub domain: u8,
    /// The device's own device ID (check 7).
    pub own_id: DeviceId,
    /// The reference epoch of check 8, or `None` when there is none.
    pub reference_epoch: Option<Epoch>,
}

impl AnnounceContext<'_> {
    /// Checks that `bytes` is a valid Tunnel Announce. Implements
    /// [TIME-22] checks 1 to 8, in order.
    ///
    /// # Errors
    ///
    /// The [`AnnounceError`] of the first check that fails.
    pub fn validate(&self, bytes: &[u8]) -> Result<VerifiedAnnounce, AnnounceError> {
        if let Ok((message, _)) = decode_framed(bytes)
            && message.header.domain != self.domain
        {
            return Err(AnnounceError::Domain);
        }
        let verified = verify_announce(bytes, self.key, self.system_id)?;
        let source = verified.header.source.clock;
        if source != verified.announce.grandmaster.identity {
            return Err(AnnounceError::NotGrandmaster);
        }
        if verified.announce.steps_removed != 0 {
            return Err(AnnounceError::StepsRemoved);
        }
        if source == self.own_id {
            return Err(AnnounceError::OwnAnnounce);
        }
        if self
            .reference_epoch
            .is_some_and(|reference| verified.tlv.epoch < reference)
        {
            return Err(AnnounceError::StaleEpoch);
        }
        Ok(verified)
    }
}

/// Why an Announce is not a valid Tunnel Announce ([TIME-22]).
///
/// The variants that the `announce-tlv` vector set names map one to one:
/// `no-tlv` is [`NoTlv`](Self::NoTlv), `system` is
/// [`System`](Self::System), `hmac` is [`Hmac`](Self::Hmac),
/// `organization` is [`Organization`](Self::Organization) and `length` is
/// [`Length`](Self::Length).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AnnounceError {
    /// The bytes are not a well-formed PTP message.
    #[error("malformed PTP message: {0}")]
    Malformed(DecodeError),
    /// The message is not an Announce.
    #[error("not an Announce")]
    NotAnnounce,
    /// Check 1: versionPTP is not 2.
    #[error("versionPTP is not 2")]
    Version,
    /// Check 1: sdoId is not 0.
    #[error("sdoId is not 0")]
    Sdo,
    /// Check 1: another PTP domain.
    #[error("another PTP domain")]
    Domain,
    /// Check 2: no TLV with the Tunnel tlvType, organizationId and
    /// organizationSubType.
    #[error("no Tunnel TLV")]
    NoTlv,
    /// Check 2: an organization extension TLV with another organizationId
    /// or organizationSubType, and no Tunnel TLV.
    #[error("organization extension TLV of another organization")]
    Organization,
    /// Check 2: more than one Tunnel TLV.
    #[error("more than one Tunnel TLV")]
    DuplicateTlv,
    /// Check 2: the Tunnel TLV is not the last TLV.
    #[error("the Tunnel TLV is not the last TLV")]
    NotLast,
    /// Check 3, or a TLV that does not fit the message: addressCount is not
    /// 1 or 2, or lengthField is not `44 + 6 × addressCount`.
    #[error("bad TLV length")]
    Length,
    /// Check 4: another system ID.
    #[error("another system ID")]
    System,
    /// Check 5: the hmac does not verify.
    #[error("hmac does not verify")]
    Hmac,
    /// Check 6: sourcePortIdentity.clockIdentity is not grandmasterIdentity.
    #[error("sender is not the grandmaster")]
    NotGrandmaster,
    /// Check 6: stepsRemoved is not 0.
    #[error("stepsRemoved is not 0")]
    StepsRemoved,
    /// Check 7: the device's own Announce.
    #[error("own Announce")]
    OwnAnnounce,
    /// Check 8: the TLV epoch is below the reference epoch.
    #[error("epoch below the reference epoch")]
    StaleEpoch,
}

impl AnnounceError {
    /// Returns the [TIME-22] check that failed, 1 to 8, or `None` when the
    /// bytes are not a well-formed Announce.
    pub const fn check(self) -> Option<u8> {
        match self {
            Self::Malformed(_) | Self::NotAnnounce => None,
            Self::Version | Self::Sdo | Self::Domain => Some(1),
            Self::NoTlv | Self::Organization | Self::DuplicateTlv | Self::NotLast => Some(2),
            Self::Length => Some(3),
            Self::System => Some(4),
            Self::Hmac => Some(5),
            Self::NotGrandmaster | Self::StepsRemoved => Some(6),
            Self::OwnAnnounce => Some(7),
            Self::StaleEpoch => Some(8),
        }
    }
}

#[cfg(test)]
mod tests {
    use tunnel_types::{ClockRole, LatencyClass, PtpTimestamp};

    use super::*;
    use crate::dataset::{ClockDataSet, TIME_SOURCE_INTERNAL_OSCILLATOR};
    use crate::message::{Flags, MessageType, PortIdentity};

    const DEVICE: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x01]);
    const SYSTEM: SystemId = SystemId([
        0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d, 0x4e,
        0x5f,
    ]);

    /// 02 section 12, the full 118-byte message.
    const WORKED_EXAMPLE: &str = "0b1200765400000c0000000000000000\
                                  00000000020000fffe00000100010123\
                                  05fe00006ab13b801dcd650000250001\
                                  f822ffff80020000fffe0000010000a0\
                                  800000320a544e0000013b1f6c2e8d4a\
                                  4f5b9c7e0a1b2c3d4e5f000000070101\
                                  c0a8010a1415781ea8a8f5cdd5e77767\
                                  6eb5b90c954d";

    fn key() -> SystemKey {
        SystemKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()))
    }

    fn worked_example() -> (Header, Announce, TunnelTlv) {
        let mut header = Header::new(
            MessageType::Announce,
            84,
            PortIdentity {
                clock: DEVICE,
                port: 1,
            },
            0x0123,
        );
        header.flags = Flags::PTP_TIMESCALE | Flags::UTC_OFFSET_VALID;
        let announce = Announce {
            origin_timestamp: PtpTimestamp::new(1_790_000_000, 500_000_000).unwrap(),
            current_utc_offset: 37,
            grandmaster: ClockDataSet::tunnel(
                DEVICE,
                LatencyClass::Hardware,
                true,
                ClockRole {
                    priority1: 1,
                    priority2: 128,
                },
            ),
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        };
        let tlv = TunnelTlv {
            system_id: SYSTEM,
            epoch: Epoch(7),
            established: true,
            control: ControlAddresses {
                a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5141),
                b: None,
            },
        };
        (header, announce, tlv)
    }

    fn context(key: &SystemKey) -> AnnounceContext<'_> {
        AnnounceContext {
            key,
            system_id: SYSTEM,
            domain: 84,
            own_id: DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x02]),
            reference_epoch: None,
        }
    }

    /// 02 section 12: the worked example, byte for byte.
    #[test]
    fn worked_example_seal_is_byte_exact() {
        let (header, announce, tlv) = worked_example();
        let sealed = seal_announce(&header, &announce, &tlv, &key());
        assert_eq!(hex::encode(sealed.bytes()), WORKED_EXAMPLE);
        assert_eq!(sealed.bytes().len(), 118);
        assert_eq!(sealed.tlv().len(), 54);
        assert_eq!(
            hex::encode(sealed.tag().0),
            "781ea8a8f5cdd5e777676eb5b90c954d"
        );
    }

    #[test]
    fn worked_example_verifies_and_validates() {
        let bytes = hex::decode(WORKED_EXAMPLE).unwrap();
        let (header, announce, tlv) = worked_example();
        let expected = VerifiedAnnounce {
            header,
            announce,
            tlv,
        };
        assert_eq!(verify_announce(&bytes, &key(), SYSTEM), Ok(expected));
        assert_eq!(context(&key()).validate(&bytes), Ok(expected));
    }

    /// [TIME-20]: a transparent clock may change the correctionField; the
    /// hmac still verifies.
    #[test]
    fn correction_field_is_outside_the_hmac() {
        let mut bytes = hex::decode(WORKED_EXAMPLE).unwrap();
        bytes[8..16].copy_from_slice(&0x0012_3456_789a_bcde_i64.to_be_bytes());
        assert!(verify_announce(&bytes, &key(), SYSTEM).is_ok());
    }

    /// Two control addresses and the largest epoch, as the vector set needs.
    #[test]
    fn two_addresses_round_trip() {
        let (mut header, announce, mut tlv) = worked_example();
        header.source.port = 2;
        tlv.epoch = Epoch(u32::MAX);
        tlv.established = false;
        tlv.control.b = Some(SocketAddrV4::new(Ipv4Addr::new(10, 1, 0, 7), 5141));
        let sealed = seal_announce(&header, &announce, &tlv, &key());
        assert_eq!(sealed.bytes().len(), 124);
        assert_eq!(&sealed.tlv()[2..4], &56_u16.to_be_bytes());
        let verified = verify_announce(sealed.bytes(), &key(), SYSTEM).unwrap();
        assert_eq!(verified.tlv, tlv);
    }

    /// The worked example, sealed after `change`.
    fn sealed(change: impl Fn(&mut Header, &mut Announce, &mut TunnelTlv)) -> Vec<u8> {
        let (mut header, mut announce, mut tlv) = worked_example();
        change(&mut header, &mut announce, &mut tlv);
        seal_announce(&header, &announce, &tlv, &key()).into_bytes()
    }

    /// Sets messageLength to the length of `bytes`.
    fn set_message_length(bytes: &mut [u8]) {
        let length = u16::try_from(bytes.len()).unwrap();
        bytes[2..4].copy_from_slice(&length.to_be_bytes());
    }

    fn verify(bytes: &[u8]) -> Result<VerifiedAnnounce, AnnounceError> {
        verify_announce(bytes, &key(), SYSTEM)
    }

    /// The errors of vector set `announce-tlv`: `no-tlv`, `organization`,
    /// `system`, `hmac` and `length`.
    #[test]
    fn vector_set_errors() {
        let good = sealed(|_, _, _| {});

        // no-tlv: the Announce alone, and an Announce with another TLV type.
        let mut bare = good[..ANNOUNCE_LEN].to_vec();
        set_message_length(&mut bare);
        assert_eq!(verify(&bare), Err(AnnounceError::NoTlv));
        let mut other_type = good.clone();
        other_type[ANNOUNCE_LEN..ANNOUNCE_LEN + 2].copy_from_slice(&0x8001_u16.to_be_bytes());
        assert_eq!(verify(&other_type), Err(AnnounceError::NoTlv));

        // organization: another organizationId, or another subtype.
        let mut organization = good.clone();
        organization[ANNOUNCE_LEN + 4] = 0x00;
        assert_eq!(verify(&organization), Err(AnnounceError::Organization));
        let mut subtype = good.clone();
        subtype[ANNOUNCE_LEN + 9] = 0x02;
        assert_eq!(verify(&subtype), Err(AnnounceError::Organization));

        // system: sealed with the right key for another system.
        let system = sealed(|_, _, tlv| tlv.system_id.0[0] ^= 1);
        assert_eq!(verify(&system), Err(AnnounceError::System));

        // hmac: one changed bit in the body or in the hmac, or another key.
        for position in [44, good.len() - 1] {
            let mut changed = good.clone();
            changed[position] ^= 1;
            assert_eq!(verify(&changed), Err(AnnounceError::Hmac));
        }
        let other_key = SystemKey::from_bytes([7; 32]);
        assert_eq!(
            verify_announce(&good, &other_key, SYSTEM),
            Err(AnnounceError::Hmac)
        );

        // length: addressCount 0, 2 (lengthField says 1) and 3, and a TLV
        // longer than the message.
        for count in [0, 2, 3] {
            let mut changed = good.clone();
            changed[95] = count;
            assert_eq!(verify(&changed), Err(AnnounceError::Length));
        }
        let mut overrun = good.clone();
        overrun[ANNOUNCE_LEN + 3] = 56;
        assert_eq!(verify(&overrun), Err(AnnounceError::Length));
    }

    /// [TIME-22] checks 1 and 2 that the vector set does not name.
    #[test]
    fn structure_errors() {
        let good = sealed(|_, _, _| {});
        let foreign_tlv = [0x00, 0x03, 0x00, 0x02, 0xaa, 0xbb];

        let mut not_last = good.clone();
        not_last.extend_from_slice(&foreign_tlv);
        set_message_length(&mut not_last);
        assert_eq!(verify(&not_last), Err(AnnounceError::NotLast));

        let mut twice = good.clone();
        twice.extend_from_slice(&good[ANNOUNCE_LEN..]);
        set_message_length(&mut twice);
        assert_eq!(verify(&twice), Err(AnnounceError::DuplicateTlv));

        // A foreign TLV before the Tunnel TLV is allowed.
        let (_, _, tlv) = worked_example();
        let mut leading = good[..ANNOUNCE_LEN].to_vec();
        leading.extend_from_slice(&foreign_tlv);
        tlv.write(&mut leading);
        set_message_length(&mut leading);
        let tag = key().tag(&[&leading[..8], &[0; 8], &leading[16..]]);
        let end = leading.len();
        leading[end - TAG_LEN..].copy_from_slice(&tag.0);
        assert_eq!(verify(&leading).map(|valid| valid.tlv), Ok(tlv));

        let mut version = good.clone();
        version[1] = 0x11;
        assert_eq!(verify(&version), Err(AnnounceError::Version));
        let sdo = sealed(|header, _, _| header.sdo_id = 0x100);
        assert_eq!(verify(&sdo), Err(AnnounceError::Sdo));

        assert_eq!(
            verify(&good[..40]),
            Err(AnnounceError::Malformed(DecodeError::Truncated))
        );
    }

    /// [TIME-22] checks 1 and 6 to 8, which need the device context.
    #[test]
    fn validate_errors() {
        let key = key();
        let good = sealed(|_, _, _| {});

        let other_domain = sealed(|header, _, _| header.domain = 85);
        assert_eq!(
            context(&key).validate(&other_domain),
            Err(AnnounceError::Domain)
        );

        let relayed = sealed(|header, _, _| header.source.clock.0[7] = 9);
        assert_eq!(
            context(&key).validate(&relayed),
            Err(AnnounceError::NotGrandmaster)
        );
        let steps = sealed(|_, announce, _| announce.steps_removed = 1);
        assert_eq!(
            context(&key).validate(&steps),
            Err(AnnounceError::StepsRemoved)
        );

        let own = AnnounceContext {
            own_id: DEVICE,
            ..context(&key)
        };
        assert_eq!(own.validate(&good), Err(AnnounceError::OwnAnnounce));

        let reference = |epoch| AnnounceContext {
            reference_epoch: Some(Epoch(epoch)),
            ..context(&key)
        };
        assert_eq!(reference(8).validate(&good), Err(AnnounceError::StaleEpoch));
        assert!(reference(7).validate(&good).is_ok());
        assert!(reference(6).validate(&good).is_ok());

        let checks = [
            (AnnounceError::Domain, 1),
            (AnnounceError::NoTlv, 2),
            (AnnounceError::Length, 3),
            (AnnounceError::System, 4),
            (AnnounceError::Hmac, 5),
            (AnnounceError::NotGrandmaster, 6),
            (AnnounceError::OwnAnnounce, 7),
            (AnnounceError::StaleEpoch, 8),
        ];
        for (error, check) in checks {
            assert_eq!(error.check(), Some(check));
        }
    }
}
