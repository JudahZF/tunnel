//! The 374-bit timestamp record of `tunnel_mac` (`fpga/mac/INTERFACE.md`,
//! "Timestamp record"): twelve 32-bit words, word n = bits 32n+31..32n.

use tunnel_ptp::PortIdentity;
use tunnel_types::{DeviceId, Path, PtpTimestamp};

/// Words in one record.
pub const RECORD_WORDS: usize = 12;

/// One decoded record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimestampRecord {
    /// PTP seconds (48 bits).
    pub seconds: u64,
    /// Nanoseconds within the second.
    pub nanoseconds: u32,
    /// Fraction of a nanosecond (2^-32 ns).
    pub fraction: u32,
    /// `ptp_time_valid` at capture and the compensated time in range. The
    /// clock's `time_valid` is system validity: it is false while a
    /// follower acquires, so the driver does not use this bit to reject a
    /// record ([`TimestampRecord::time`]).
    pub valid: bool,
    /// Cookie `[31:0]`: the frame index on its stream since MAC reset.
    pub index: u32,
    /// Cookie `[32]`: a TX record of a media frame (`tunnel_net_tx`).
    pub media: bool,
    /// PTP sequenceId.
    pub sequence_id: u16,
    /// PTP messageType (0..3).
    pub message_type: u8,
    /// The MAC's path (control bit 5).
    pub path: Path,
    /// PTP sourcePortIdentity.
    pub source: PortIdentity,
    /// `ptp_epoch` at capture.
    pub epoch: u32,
    /// `ptp_timeline` at capture.
    pub timeline: u64,
}

/// `width` bits (at most 64) from bit `low` of the record.
fn bits(words: &[u32; RECORD_WORDS], low: usize, width: usize) -> u64 {
    (0..width).fold(0, |value, i| {
        let bit = low + i;
        value | (u64::from((words[bit / 32] >> (bit % 32)) & 1) << i)
    })
}

impl TimestampRecord {
    /// Decodes the twelve head words.
    pub fn decode(words: &[u32; RECORD_WORDS]) -> Self {
        // Each field fits its type by its width.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "fields are at most their width"
        )]
        Self {
            fraction: bits(words, 0, 32) as u32,
            nanoseconds: bits(words, 32, 32) as u32,
            seconds: bits(words, 64, 48),
            valid: bits(words, 112, 1) == 1,
            index: bits(words, 113, 32) as u32,
            media: bits(words, 145, 1) == 1,
            sequence_id: bits(words, 177, 16) as u16,
            message_type: bits(words, 193, 4) as u8,
            path: if bits(words, 197, 1) == 1 {
                Path::B
            } else {
                Path::A
            },
            source: PortIdentity {
                clock: DeviceId(bits(words, 214, 64).to_be_bytes()),
                port: bits(words, 198, 16) as u16,
            },
            epoch: bits(words, 278, 32) as u32,
            timeline: bits(words, 310, 64),
        }
    }

    /// The timestamp in whole nanoseconds (the fraction is dropped, as a
    /// PTP Timestamp has nanosecond resolution). `None` when the MAC
    /// marked the compensated time out of range: it then wrapped to second
    /// 0 or 2^48 − 1, which a seeded PTP clock never reads. The `valid`
    /// bit is not used: see its field.
    pub fn time(&self) -> Option<PtpTimestamp> {
        if !self.valid && (self.seconds == 0 || self.seconds == PtpTimestamp::MAX_SECONDS) {
            return None;
        }
        PtpTimestamp::new(self.seconds, self.nanoseconds).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record laid out by hand from the INTERFACE.md table: every field
    /// has a distinct value and touches a word boundary where the layout
    /// has one.
    #[test]
    fn decodes_the_interface_layout() {
        let mut bits = [false; 384];
        let mut put = |low: usize, width: usize, value: u128| {
            for i in 0..width {
                bits[low + i] = (value >> i) & 1 == 1;
            }
        };
        put(0, 32, 0x8765_4321);
        put(32, 32, 999_999_999);
        put(64, 48, 0x0000_6aa5_1234);
        put(112, 1, 1);
        put(113, 64, (1 << 32) | 0xfeed_beef);
        put(177, 16, 0xabcd);
        put(193, 4, 1);
        put(197, 1, 1);
        put(198, 80, (0x0011_2233_4455_6677_u128 << 16) | 0x0002);
        put(278, 32, 9);
        put(310, 64, 0x0102_0304_0506_0708);
        let mut words = [0_u32; RECORD_WORDS];
        for (i, bit) in bits.iter().enumerate() {
            words[i / 32] |= u32::from(*bit) << (i % 32);
        }
        let record = TimestampRecord::decode(&words);
        assert_eq!(
            record,
            TimestampRecord {
                seconds: 0x6aa5_1234,
                nanoseconds: 999_999_999,
                fraction: 0x8765_4321,
                valid: true,
                index: 0xfeed_beef,
                media: true,
                sequence_id: 0xabcd,
                message_type: 1,
                path: Path::B,
                source: PortIdentity {
                    clock: DeviceId([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]),
                    port: 2,
                },
                epoch: 9,
                timeline: 0x0102_0304_0506_0708,
            }
        );
        assert_eq!(
            record.time(),
            Some(PtpTimestamp::new(0x6aa5_1234, 999_999_999).unwrap())
        );
    }

    /// The MAC's not-valid wrap cases are refused; a not-valid record of a
    /// seeded clock (a follower that acquires) is used.
    #[test]
    fn time_refuses_only_the_out_of_range_wrap() {
        let mut record = TimestampRecord::decode(&[0; RECORD_WORDS]);
        assert_eq!(record.time(), None);
        record.seconds = PtpTimestamp::MAX_SECONDS;
        assert_eq!(record.time(), None);
        record.seconds = 1_790_000_037;
        assert!(record.time().is_some());
        record.valid = true;
        record.seconds = 0;
        assert!(record.time().is_some());
    }
}
