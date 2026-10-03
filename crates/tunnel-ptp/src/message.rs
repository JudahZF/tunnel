//! `PTPv2` messages of the Tunnel profile (02 section 4): the common header,
//! Announce, Sync, `Follow_Up`, `Delay_Req` and `Delay_Resp`.
//!
//! Layouts are IEEE 1588-2019 clause 13. Multi-byte fields are big-endian.
//! The decoder never panics: every malformed input gives a [`DecodeError`].

use alloc::vec::Vec;
use core::ops::BitOr;

use tunnel_types::constants::{
    LOG_ANNOUNCE_INTERVAL, LOG_MIN_DELAY_REQ_INTERVAL, LOG_SYNC_INTERVAL,
};
use tunnel_types::{DeviceId, PtpTimestamp};

use crate::dataset::{ClockDataSet, ClockQuality};

/// Length of the common header in bytes.
pub const HEADER_LEN: usize = 34;
/// Length of an Announce without TLVs in bytes.
pub const ANNOUNCE_LEN: usize = 64;
/// Length of a Sync, `Delay_Req` or `Follow_Up` in bytes.
pub const TIMESTAMP_MESSAGE_LEN: usize = 44;
/// Length of a `Delay_Resp` in bytes.
pub const DELAY_RESP_LEN: usize = 54;
/// versionPTP of the profile (02 section 4).
pub const VERSION_PTP: u8 = 2;
/// minorVersionPTP that Tunnel devices send (02 section 4).
pub const MINOR_VERSION_PTP: u8 = 1;
/// sdoId of the profile: majorSdoId 0, minorSdoId 0 (02 section 4).
pub const SDO_ID: u16 = 0x000;
/// logMessageInterval of a `Delay_Req` (clause 13.3.2.14): `0x7F`.
pub const LOG_INTERVAL_DELAY_REQ: i8 = 0x7F;

/// The PTP message types that the Tunnel profile uses (02 section 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageType {
    /// Sync, an event message.
    Sync,
    /// `Delay_Req`, an event message.
    DelayReq,
    /// `Follow_Up`, a general message.
    FollowUp,
    /// `Delay_Resp`, a general message.
    DelayResp,
    /// Announce, a general message.
    Announce,
}

impl MessageType {
    /// Returns the messageType nibble.
    pub const fn code(self) -> u8 {
        match self {
            Self::Sync => 0x0,
            Self::DelayReq => 0x1,
            Self::FollowUp => 0x8,
            Self::DelayResp => 0x9,
            Self::Announce => 0xB,
        }
    }

    /// Returns the message type of a messageType nibble, or `None` for a
    /// type the profile does not use: peer delay, Signaling, Management
    /// ([TIME-13]) and reserved values.
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0x0 => Some(Self::Sync),
            0x1 => Some(Self::DelayReq),
            0x8 => Some(Self::FollowUp),
            0x9 => Some(Self::DelayResp),
            0xB => Some(Self::Announce),
            _ => None,
        }
    }

    /// Returns whether the message is an event message: sent to UDP port
    /// 319 and timestamped on send and receive.
    pub const fn is_event(self) -> bool {
        matches!(self, Self::Sync | Self::DelayReq)
    }

    /// Returns the deprecated controlField value of clause 13.3.2.13.
    pub const fn control_field(self) -> u8 {
        match self {
            Self::Sync => 0x00,
            Self::DelayReq => 0x01,
            Self::FollowUp => 0x02,
            Self::DelayResp => 0x03,
            Self::Announce => 0x05,
        }
    }

    /// Returns the logMessageInterval that the profile sends in this
    /// message type (02 section 4, [TIME-21]).
    pub const fn log_message_interval(self) -> i8 {
        match self {
            Self::Sync | Self::FollowUp => LOG_SYNC_INTERVAL,
            Self::DelayReq => LOG_INTERVAL_DELAY_REQ,
            Self::DelayResp => LOG_MIN_DELAY_REQ_INTERVAL,
            Self::Announce => LOG_ANNOUNCE_INTERVAL,
        }
    }

    /// Returns the message length without TLVs.
    const fn len(self) -> usize {
        match self {
            Self::Sync | Self::DelayReq | Self::FollowUp => TIMESTAMP_MESSAGE_LEN,
            Self::DelayResp => DELAY_RESP_LEN,
            Self::Announce => ANNOUNCE_LEN,
        }
    }
}

/// The header flagField (clause 13.3.2.8). Octet 0 is the high byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags(pub u16);

impl Flags {
    /// No flag set.
    pub const NONE: Self = Self(0);
    /// leap61.
    pub const LEAP_61: Self = Self(0x0001);
    /// leap59.
    pub const LEAP_59: Self = Self(0x0002);
    /// currentUtcOffsetValid.
    pub const UTC_OFFSET_VALID: Self = Self(0x0004);
    /// ptpTimescale.
    pub const PTP_TIMESCALE: Self = Self(0x0008);
    /// timeTraceable.
    pub const TIME_TRACEABLE: Self = Self(0x0010);
    /// frequencyTraceable.
    pub const FREQUENCY_TRACEABLE: Self = Self(0x0020);
    /// alternateMasterFlag.
    pub const ALTERNATE_MASTER: Self = Self(0x0100);
    /// twoStepFlag.
    pub const TWO_STEP: Self = Self(0x0200);
    /// unicastFlag.
    pub const UNICAST: Self = Self(0x0400);

    /// Returns whether every flag of `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Flags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// The header correctionField: nanoseconds multiplied by 2^16
/// (clause 13.3.2.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Correction(pub i64);

impl Correction {
    /// A correction of zero.
    pub const ZERO: Self = Self(0);

    /// Returns the correction in whole nanoseconds, rounded to the nearest
    /// (halves round up). Sub-nanosecond parts are far below every Tunnel
    /// accuracy bound.
    pub const fn nanos(self) -> i64 {
        (self.0 >> 16) + ((self.0 >> 15) & 1)
    }
}

/// IEEE 1588 `PortIdentity`: clockIdentity and portNumber.
///
/// The clockIdentity of a Tunnel device is its device ID (README,
/// Identifiers). An A/B device uses port 1 on path A and port 2 on path B
/// ([AB-16]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PortIdentity {
    /// clockIdentity.
    pub clock: DeviceId,
    /// portNumber.
    pub port: u16,
}

impl PortIdentity {
    fn write(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.clock.0);
        out.extend_from_slice(&self.port.to_be_bytes());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            clock: DeviceId(reader.take()?),
            port: u16::from_be_bytes(reader.take()?),
        })
    }
}

/// The common header (clause 13.3), without messageType and messageLength:
/// the body gives the type, and the encoder computes the length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Header {
    /// sdoId: majorSdoId (high 4 bits) and minorSdoId (low 8 bits). Only
    /// the low 12 bits are sent.
    pub sdo_id: u16,
    /// minorVersionPTP. Only the low 4 bits are sent.
    pub minor_version: u8,
    /// domainNumber.
    pub domain: u8,
    /// flagField.
    pub flags: Flags,
    /// correctionField.
    pub correction: Correction,
    /// messageTypeSpecific.
    pub message_type_specific: u32,
    /// sourcePortIdentity.
    pub source: PortIdentity,
    /// sequenceId.
    pub sequence_id: u16,
    /// controlField.
    pub control: u8,
    /// logMessageInterval.
    pub log_message_interval: i8,
}

impl Header {
    /// Returns a header with the Tunnel profile values for `message_type`:
    /// sdoId 0, minorVersionPTP 1, zero correction, the controlField and
    /// logMessageInterval of the type, and the ptpTimescale flag on an
    /// Announce ([TIME-21]). Other flags are clear.
    pub const fn new(
        message_type: MessageType,
        domain: u8,
        source: PortIdentity,
        sequence_id: u16,
    ) -> Self {
        Self {
            sdo_id: SDO_ID,
            minor_version: MINOR_VERSION_PTP,
            domain,
            flags: match message_type {
                MessageType::Announce => Flags::PTP_TIMESCALE,
                _ => Flags::NONE,
            },
            correction: Correction::ZERO,
            message_type_specific: 0,
            source,
            sequence_id,
            control: message_type.control_field(),
            log_message_interval: message_type.log_message_interval(),
        }
    }

    /// Writes the header with the given type and messageLength.
    fn write(&self, message_type: MessageType, message_length: u16, out: &mut Vec<u8>) {
        let [major_sdo, minor_sdo] = (self.sdo_id & 0x0fff).to_be_bytes();
        out.push((major_sdo << 4) | message_type.code());
        out.push(((self.minor_version & 0x0f) << 4) | VERSION_PTP);
        out.extend_from_slice(&message_length.to_be_bytes());
        out.push(self.domain);
        out.push(minor_sdo);
        out.extend_from_slice(&self.flags.0.to_be_bytes());
        out.extend_from_slice(&self.correction.0.to_be_bytes());
        out.extend_from_slice(&self.message_type_specific.to_be_bytes());
        self.source.write(out);
        out.extend_from_slice(&self.sequence_id.to_be_bytes());
        out.push(self.control);
        out.extend_from_slice(&self.log_message_interval.to_be_bytes());
    }
}

/// The body of an Announce (clause 13.5), without TLVs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Announce {
    /// originTimestamp.
    pub origin_timestamp: PtpTimestamp,
    /// currentUtcOffset, in seconds.
    pub current_utc_offset: i16,
    /// grandmasterPriority1, grandmasterClockQuality, grandmasterPriority2
    /// and grandmasterIdentity.
    pub grandmaster: ClockDataSet,
    /// stepsRemoved.
    pub steps_removed: u16,
    /// timeSource.
    pub time_source: u8,
}

/// The body of a message, by type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Body {
    /// Sync (clause 13.6).
    Sync {
        /// originTimestamp: the send time (one-step), or an estimate of it
        /// (two-step).
        origin_timestamp: PtpTimestamp,
    },
    /// `Delay_Req` (clause 13.6).
    DelayReq {
        /// originTimestamp: an estimate of the send time.
        origin_timestamp: PtpTimestamp,
    },
    /// `Follow_Up` (clause 13.7).
    FollowUp {
        /// preciseOriginTimestamp: the send time of the Sync.
        precise_origin_timestamp: PtpTimestamp,
    },
    /// `Delay_Resp` (clause 13.8).
    DelayResp {
        /// receiveTimestamp: the receive time of the `Delay_Req`.
        receive_timestamp: PtpTimestamp,
        /// requestingPortIdentity: the source of the `Delay_Req`.
        requesting_port: PortIdentity,
    },
    /// Announce (clause 13.5).
    Announce(Announce),
}

impl Body {
    /// Returns the message type of the body.
    pub const fn message_type(&self) -> MessageType {
        match self {
            Self::Sync { .. } => MessageType::Sync,
            Self::DelayReq { .. } => MessageType::DelayReq,
            Self::FollowUp { .. } => MessageType::FollowUp,
            Self::DelayResp { .. } => MessageType::DelayResp,
            Self::Announce(_) => MessageType::Announce,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Sync { origin_timestamp }
            | Self::DelayReq { origin_timestamp }
            | Self::FollowUp {
                precise_origin_timestamp: origin_timestamp,
            } => out.extend_from_slice(&origin_timestamp.to_bytes()),
            Self::DelayResp {
                receive_timestamp,
                requesting_port,
            } => {
                out.extend_from_slice(&receive_timestamp.to_bytes());
                requesting_port.write(out);
            }
            Self::Announce(announce) => {
                let data = &announce.grandmaster;
                out.extend_from_slice(&announce.origin_timestamp.to_bytes());
                out.extend_from_slice(&announce.current_utc_offset.to_be_bytes());
                out.push(0); // reserved
                out.push(data.priority1);
                out.push(data.quality.clock_class);
                out.push(data.quality.clock_accuracy);
                out.extend_from_slice(&data.quality.offset_scaled_log_variance.to_be_bytes());
                out.push(data.priority2);
                out.extend_from_slice(&data.identity.0);
                out.extend_from_slice(&announce.steps_removed.to_be_bytes());
                out.push(announce.time_source);
            }
        }
    }

    fn read(message_type: MessageType, reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(match message_type {
            MessageType::Sync => Self::Sync {
                origin_timestamp: reader.timestamp()?,
            },
            MessageType::DelayReq => Self::DelayReq {
                origin_timestamp: reader.timestamp()?,
            },
            MessageType::FollowUp => Self::FollowUp {
                precise_origin_timestamp: reader.timestamp()?,
            },
            MessageType::DelayResp => Self::DelayResp {
                receive_timestamp: reader.timestamp()?,
                requesting_port: PortIdentity::read(reader)?,
            },
            MessageType::Announce => {
                let origin_timestamp = reader.timestamp()?;
                let current_utc_offset = i16::from_be_bytes(reader.take()?);
                let [_reserved, priority1, clock_class, clock_accuracy] = reader.take()?;
                let offset_scaled_log_variance = u16::from_be_bytes(reader.take()?);
                let [priority2] = reader.take()?;
                let identity = DeviceId(reader.take()?);
                let steps_removed = u16::from_be_bytes(reader.take()?);
                let [time_source] = reader.take()?;
                Self::Announce(Announce {
                    origin_timestamp,
                    current_utc_offset,
                    grandmaster: ClockDataSet {
                        priority1,
                        quality: ClockQuality {
                            clock_class,
                            clock_accuracy,
                            offset_scaled_log_variance,
                        },
                        priority2,
                        identity,
                    },
                    steps_removed,
                    time_source,
                })
            }
        })
    }
}

/// A PTP message of a type that the profile uses, without TLVs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Message {
    /// The common header.
    pub header: Header,
    /// The body. It gives the messageType.
    pub body: Body,
}

impl Message {
    /// Returns the message type.
    pub const fn message_type(&self) -> MessageType {
        self.body.message_type()
    }

    /// Encodes the message with no TLVs.
    pub fn encode(&self) -> Vec<u8> {
        let message_type = self.message_type();
        let mut out = Vec::with_capacity(message_type.len());
        self.write(message_type.len(), &mut out);
        out
    }

    /// Writes the header and body. `message_length` includes the TLVs that
    /// the caller appends.
    pub(crate) fn write(&self, message_length: usize, out: &mut Vec<u8>) {
        // Every Tunnel message is shorter than 2^16 bytes: the longest is an
        // Announce with a two-address Tunnel TLV (124 bytes).
        let length = u16::try_from(message_length).unwrap_or(u16::MAX);
        self.header.write(self.message_type(), length, out);
        self.body.write(out);
    }

    /// Decodes a message. Bytes after messageLength are ignored. TLVs after
    /// the body are not decoded.
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] for a short or malformed message, a versionPTP
    /// other than 2, or a message type that the profile does not use.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        decode_framed(bytes).map(|(message, _)| message)
    }
}

/// Decodes a message and returns it with its messageLength, which is at
/// most `bytes.len()`.
pub(crate) fn decode_framed(bytes: &[u8]) -> Result<(Message, usize), DecodeError> {
    let mut reader = Reader::new(bytes);
    let [type_byte, version_byte] = reader.take()?;
    let version = version_byte & 0x0f;
    if version != VERSION_PTP {
        return Err(DecodeError::Version(version));
    }
    let code = type_byte & 0x0f;
    let message_type = MessageType::from_code(code).ok_or(DecodeError::UnsupportedType(code))?;
    let message_length = usize::from(u16::from_be_bytes(reader.take()?));
    let [domain, minor_sdo] = reader.take()?;
    let flags = Flags(u16::from_be_bytes(reader.take()?));
    let correction = Correction(i64::from_be_bytes(reader.take()?));
    let message_type_specific = u32::from_be_bytes(reader.take()?);
    let source = PortIdentity::read(&mut reader)?;
    let sequence_id = u16::from_be_bytes(reader.take()?);
    let [control, log_byte] = reader.take()?;
    if message_length > bytes.len() {
        return Err(DecodeError::Truncated);
    }
    if message_length < message_type.len() {
        return Err(DecodeError::Length);
    }
    let header = Header {
        sdo_id: (u16::from(type_byte >> 4) << 8) | u16::from(minor_sdo),
        minor_version: version_byte >> 4,
        domain,
        flags,
        correction,
        message_type_specific,
        source,
        sequence_id,
        control,
        log_message_interval: i8::from_be_bytes([log_byte]),
    };
    let body = Body::read(message_type, &mut reader)?;
    Ok((Message { header, body }, message_length))
}

/// An error from [`Message::decode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// The datagram is shorter than the header, the body or messageLength.
    #[error("message is truncated")]
    Truncated,
    /// versionPTP is not 2.
    #[error("versionPTP {0} is not 2")]
    Version(u8),
    /// The message type is not one that the profile uses. A receiver
    /// ignores it ([TIME-13]).
    #[error("message type {0:#x} is not used by the Tunnel profile")]
    UnsupportedType(u8),
    /// messageLength is smaller than the header and body of the type.
    #[error("messageLength is too small for the message type")]
    Length,
    /// A timestamp has a nanoseconds field of 10^9 or more.
    #[error("timestamp nanoseconds out of range")]
    Timestamp,
}

/// A bounds-checked big-endian reader.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let (head, rest) = self
            .bytes
            .split_first_chunk::<N>()
            .ok_or(DecodeError::Truncated)?;
        self.bytes = rest;
        Ok(*head)
    }

    fn timestamp(&mut self) -> Result<PtpTimestamp, DecodeError> {
        PtpTimestamp::from_bytes(self.take()?).map_err(|_| DecodeError::Timestamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x01]);

    fn timestamp(seconds: u64, nanoseconds: u32) -> PtpTimestamp {
        PtpTimestamp::new(seconds, nanoseconds).unwrap()
    }

    fn source() -> PortIdentity {
        PortIdentity {
            clock: DEVICE,
            port: 1,
        }
    }

    /// Every body type survives encode and decode, with the length and the
    /// header fields that the profile sends.
    #[test]
    fn round_trip_every_type() {
        let bodies = [
            Body::Sync {
                origin_timestamp: timestamp(1_790_000_000, 1),
            },
            Body::DelayReq {
                origin_timestamp: timestamp(0, 999_999_999),
            },
            Body::FollowUp {
                precise_origin_timestamp: PtpTimestamp::MAX,
            },
            Body::DelayResp {
                receive_timestamp: timestamp(5, 6),
                requesting_port: PortIdentity {
                    clock: DeviceId([9; 8]),
                    port: 2,
                },
            },
        ];
        for body in bodies {
            let mut header = Header::new(body.message_type(), 84, source(), 0xbeef);
            header.correction = Correction(-3 << 16);
            header.flags = Flags::TWO_STEP;
            let message = Message { header, body };
            let bytes = message.encode();
            assert_eq!(bytes.len(), body.message_type().len());
            assert_eq!(Message::decode(&bytes), Ok(message));
        }
    }

    /// The header and body bytes of the worked example in 02 section 12.
    #[test]
    fn announce_body_of_worked_example() {
        let mut header = Header::new(MessageType::Announce, 84, source(), 0x0123);
        header.flags = Flags::PTP_TIMESCALE | Flags::UTC_OFFSET_VALID;
        let message = Message {
            header,
            body: Body::Announce(Announce {
                origin_timestamp: timestamp(1_790_000_000, 500_000_000),
                current_utc_offset: 37,
                grandmaster: ClockDataSet {
                    priority1: 1,
                    quality: ClockQuality {
                        clock_class: 248,
                        clock_accuracy: 0x22,
                        offset_scaled_log_variance: 0xffff,
                    },
                    priority2: 128,
                    identity: DEVICE,
                },
                steps_removed: 0,
                time_source: 0xa0,
            }),
        };
        let expected = "0b1200405400000c0000000000000000\
                        00000000020000fffe00000100010123\
                        05fe00006ab13b801dcd650000250001\
                        f822ffff80020000fffe0000010000a0";
        // messageLength is 0x40 here: this message has no TLV.
        assert_eq!(hex::encode(message.encode()), expected);
    }

    #[test]
    fn decode_errors() {
        let sync = Message {
            header: Header::new(MessageType::Sync, 84, source(), 1),
            body: Body::Sync {
                origin_timestamp: timestamp(1, 2),
            },
        }
        .encode();

        assert_eq!(Message::decode(&sync[..33]), Err(DecodeError::Truncated));
        assert_eq!(Message::decode(&sync[..43]), Err(DecodeError::Truncated));

        let mut version_1 = sync.clone();
        version_1[1] = 0x01;
        assert_eq!(Message::decode(&version_1), Err(DecodeError::Version(1)));

        for (code, name) in [(0xc, "Signaling"), (0xd, "Management"), (0x2, "Pdelay_Req")] {
            let mut other = sync.clone();
            other[0] = code;
            assert_eq!(
                Message::decode(&other),
                Err(DecodeError::UnsupportedType(code)),
                "{name}"
            );
        }

        let mut short_length = sync.clone();
        short_length[3] = 43;
        assert_eq!(Message::decode(&short_length), Err(DecodeError::Length));

        let mut long_length = sync.clone();
        long_length[3] = 45;
        assert_eq!(Message::decode(&long_length), Err(DecodeError::Truncated));

        let mut bad_nanos = sync.clone();
        bad_nanos[40..44].copy_from_slice(&1_000_000_000_u32.to_be_bytes());
        assert_eq!(Message::decode(&bad_nanos), Err(DecodeError::Timestamp));

        // Padding after messageLength is ignored.
        let mut padded = sync.clone();
        padded.extend_from_slice(&[0xff; 6]);
        assert_eq!(Message::decode(&padded), Message::decode(&sync));
    }

    #[test]
    fn correction_rounds_to_nearest_nanosecond() {
        assert_eq!(Correction(0).nanos(), 0);
        assert_eq!(Correction(5 << 16).nanos(), 5);
        assert_eq!(Correction((5 << 16) + 0x7fff).nanos(), 5);
        assert_eq!(Correction((5 << 16) + 0x8000).nanos(), 6);
        assert_eq!(Correction(-(5 << 16)).nanos(), -5);
        assert_eq!(Correction(i64::MAX).nanos(), (i64::MAX >> 16) + 1);
        assert_eq!(Correction(i64::MIN).nanos(), i64::MIN >> 16);
    }
}
