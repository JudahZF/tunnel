//! Sample rate, packet time, media time and PTP time (02-timing.md section 2).

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::constants::{BYTES_PER_SAMPLE, COMMIT_ALIGNMENT};

/// Nanoseconds in one second.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// ⌊n / d⌋ by one 64 × 64-bit multiply-high, exact for every `n` below
/// 2^`bits`, for a divisor `d` fixed at compile time. A target without an
/// integer divider (Cortex-A9) calls a ~100-instruction library routine for
/// a 64-bit division by most constants.
///
/// With m = ⌈2^(64+s) / d⌉ = (2^(64+s) + e) / d and 0 ≤ e < d:
/// n·m / 2^(64+s) = n / d + n·e / (d·2^(64+s)). The shift s is the smallest
/// with d·2^bits ≤ 2^(64+s), so n·e < 2^(64+s): the excess stays below 1/d,
/// so below the next multiple of 1/d, and the floor is ⌊n / d⌋.
#[derive(Clone, Copy, Debug)]
pub struct Reciprocal {
    magic: u64,
    shift: u32,
    bits: u32,
}

impl Reciprocal {
    /// The reciprocal of `divisor` for dividends below 2^`bits`.
    ///
    /// # Panics
    ///
    /// When `divisor` is 0, `bits` is above 64, or m does not fit in 64
    /// bits (`bits` too large for this divisor). Use it in a `const`, so
    /// a bad pair fails the build.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the magic is checked to fit in 64 bits first"
    )]
    pub const fn new(divisor: u64, bits: u32) -> Self {
        assert!(divisor > 0 && bits <= 64);
        let divisor = divisor as u128;
        let mut shift = 0;
        while divisor << bits > 1 << (64 + shift) {
            shift += 1;
        }
        let magic = (1_u128 << (64 + shift)).div_ceil(divisor);
        assert!(
            magic <= u64::MAX as u128,
            "dividend too wide for a 64-bit magic"
        );
        Self {
            magic: magic as u64,
            shift,
            bits,
        }
    }

    /// ⌊n / d⌋. `n` is below 2^`bits` (checked in debug builds).
    #[inline]
    #[must_use]
    pub const fn quotient(self, n: u64) -> u64 {
        debug_assert!(self.bits == 64 || n >> self.bits == 0);
        ((n as u128 * self.magic as u128) >> 64) as u64 >> self.shift
    }
}

/// Every rate is 375 × 2^k Hz: m / R = (m >> k) / 375, a dividend below 2^57.
const PER_375: Reciprocal = Reciprocal::new(375, 57);

/// 10^9 = 1 953 125 × 2^9: n / 10^9 = (n >> 9) / 1 953 125, below 2^55.
pub(crate) const PER_SECOND: Reciprocal = Reciprocal::new(1_953_125, 55);

/// Errors of the PTP time and media time conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TimeError {
    /// The seconds do not fit in the 48-bit PTP seconds field.
    #[error("PTP seconds do not fit in 48 bits")]
    SecondsOutOfRange,
    /// The nanoseconds are 10^9 or more.
    #[error("PTP nanoseconds are 10^9 or more")]
    NanosecondsOutOfRange,
    /// The media time does not fit in 64 bits.
    #[error("media time does not fit in 64 bits")]
    MediaTimeOverflow,
}

/// The system rate R ([TIME-05]). CDDL `sample-rate`: the integer rate in Hz.
///
/// CBOR decoding reports a rate other than 48 000 or 96 000 as an unknown
/// enum value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SampleRate {
    /// 48 000 samples per second.
    Hz48000,
    /// 96 000 samples per second.
    Hz96000,
}

impl SampleRate {
    /// Every rate, in ascending order.
    pub const ALL: [Self; 2] = [Self::Hz48000, Self::Hz96000];

    /// Returns the rate in samples per second.
    pub const fn hz(self) -> u32 {
        match self {
            Self::Hz48000 => 48_000,
            Self::Hz96000 => 96_000,
        }
    }

    /// Returns the rate with this value in Hz, or `None` if Tunnel does not
    /// support it.
    pub const fn from_hz(hz: u32) -> Option<Self> {
        match hz {
            48_000 => Some(Self::Hz48000),
            96_000 => Some(Self::Hz96000),
            _ => None,
        }
    }

    /// Returns (⌊`samples` / R⌋, `samples` mod R): the whole seconds of a
    /// sample count and the samples after them. Exact for every value,
    /// with no division ([`Reciprocal`]).
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the remainder is below R, which fits in 32 bits"
    )]
    pub fn div_rem(self, samples: u64) -> (u64, u32) {
        let shift = match self {
            Self::Hz48000 => 7,
            Self::Hz96000 => 8,
        };
        let seconds = PER_375.quotient(samples >> shift);
        (seconds, (samples - seconds * u64::from(self.hz())) as u32)
    }
}

impl<C> Encode<C> for SampleRate {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.u32(self.hz())?.ok()
    }
}

impl<'b, C> Decode<'b, C> for SampleRate {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let hz = d.u64()?;
        u32::try_from(hz)
            .ok()
            .and_then(Self::from_hz)
            .ok_or_else(|| unknown_value(hz, position))
    }
}

/// Packet time N: samples per channel in one media packet. CDDL
/// `packet-time`: the integer sample count.
///
/// `Ord` is the order of N. CBOR decoding reports a value other than 3, 6,
/// 12 or 24 as an unknown enum value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PacketTime {
    /// 3 samples.
    N3,
    /// 6 samples.
    N6,
    /// 12 samples.
    N12,
    /// 24 samples.
    N24,
}

impl PacketTime {
    /// Every packet time, in ascending order.
    pub const ALL: [Self; 4] = [Self::N3, Self::N6, Self::N12, Self::N24];

    /// Returns N, the samples per channel in one packet.
    pub const fn samples(self) -> u8 {
        match self {
            Self::N3 => 3,
            Self::N6 => 6,
            Self::N12 => 12,
            Self::N24 => 24,
        }
    }

    /// Returns the packet time with N = `samples`, or `None` if Tunnel does
    /// not support it.
    pub const fn from_samples(samples: u8) -> Option<Self> {
        match samples {
            3 => Some(Self::N3),
            6 => Some(Self::N6),
            12 => Some(Self::N12),
            24 => Some(Self::N24),
            _ => None,
        }
    }

    /// Returns the frame rule limit ⌊1456 / (3 × N)⌋: 161, 80, 40 or 20
    /// channels. Implements [WIRE-15].
    pub const fn max_channels(self) -> u16 {
        match self {
            Self::N3 => 161,
            Self::N6 => 80,
            Self::N12 => 40,
            Self::N24 => 20,
        }
    }

    /// Returns the media payload length 3 × N × C in bytes for `channels`
    /// channels, without the 16-byte header ([WIRE-14]).
    pub fn payload_len(self, channels: u16) -> usize {
        BYTES_PER_SAMPLE * usize::from(self.samples()) * usize::from(channels)
    }

    /// Every N is 3 × 2^k: k.
    const fn shift(self) -> u32 {
        match self {
            Self::N3 => 0,
            Self::N6 => 1,
            Self::N12 => 2,
            Self::N24 => 3,
        }
    }

    /// Returns `samples` mod N with no division: with s = q × 2^k + low,
    /// s mod (3 × 2^k) = (q mod 3) × 2^k + low, and mod 3 by a constant
    /// needs no division routine on a target without an integer divider.
    pub fn remainder(self, samples: u64) -> u64 {
        let k = self.shift();
        (((samples >> k) % 3) << k) | (samples & ((1 << k) - 1))
    }

    /// Returns the largest multiple of N at or below `samples`.
    pub fn floor(self, samples: u64) -> u64 {
        samples - self.remainder(samples)
    }

    /// Returns ⌈`samples` / N⌉, the packets that hold `samples` samples:
    /// ⌈⌈s / 2^k⌉ / 3⌉.
    pub fn div_ceil(self, samples: u64) -> u64 {
        let k = self.shift();
        let packets = (samples >> k) + u64::from(samples & ((1 << k) - 1) != 0);
        packets.div_ceil(3)
    }
}

impl<C> Encode<C> for PacketTime {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.u8(self.samples())?.ok()
    }
}

impl<'b, C> Decode<'b, C> for PacketTime {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let samples = d.u64()?;
        u8::try_from(samples)
            .ok()
            .and_then(Self::from_samples)
            .ok_or_else(|| unknown_value(samples, position))
    }
}

/// Makes the error that [`crate::cbor::CborError::UnknownValue`] reports.
fn unknown_value(value: u64, position: usize) -> decode::Error {
    decode::Error::unknown_variant(i64::try_from(value).unwrap_or(i64::MAX)).at(position)
}

/// Media time: a count of samples since the PTP epoch at the system rate
/// (02 section 2.2). CDDL `media-time`.
///
/// Arithmetic is checked: a media timestamp from the network can be any
/// 64-bit value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(transparent)]
pub struct MediaTime(#[n(0)] pub u64);

/// Rounds `value` up to a multiple of `step`. `step` is not 0.
fn ceil_to(value: u64, step: u64) -> Option<u64> {
    match value % step {
        0 => Some(value),
        rem => value.checked_add(step - rem),
    }
}

impl MediaTime {
    /// Returns the media time `samples` later, or `None` on overflow.
    #[must_use]
    pub const fn checked_add(self, samples: u64) -> Option<Self> {
        match self.0.checked_add(samples) {
            Some(time) => Some(Self(time)),
            None => None,
        }
    }

    /// Returns the media time `samples` earlier, or `None` before 0.
    #[must_use]
    pub const fn checked_sub(self, samples: u64) -> Option<Self> {
        match self.0.checked_sub(samples) {
            Some(time) => Some(Self(time)),
            None => None,
        }
    }

    /// Returns true when this is a packet boundary of packet time N: a
    /// multiple of N. Implements the check of [TIME-03].
    pub fn is_packet_aligned(self, packet_time: PacketTime) -> bool {
        packet_time.remainder(self.0) == 0
    }

    /// Returns the timestamp of the packet that holds this sample: packet k
    /// holds samples k × N to k × N + N − 1 ([TIME-03]).
    #[must_use]
    pub fn packet_floor(self, packet_time: PacketTime) -> Self {
        Self(packet_time.floor(self.0))
    }

    /// Returns the first packet boundary at or after this media time
    /// ([TIME-03]), or `None` on overflow.
    #[must_use]
    pub fn packet_ceil(self, packet_time: PacketTime) -> Option<Self> {
        match packet_time.remainder(self.0) {
            0 => Some(self),
            rem => self.checked_add(u64::from(packet_time.samples()) - rem),
        }
    }

    /// Returns true when this is a valid commit time: a multiple of 24
    /// samples ([TIME-04]).
    pub const fn is_commit_aligned(self) -> bool {
        self.0.is_multiple_of(COMMIT_ALIGNMENT)
    }

    /// Returns `ceil24` of [ROUTE-49]: the first multiple of 24 at or after
    /// this media time ([TIME-04]), or `None` on overflow.
    #[must_use]
    pub fn commit_ceil(self) -> Option<Self> {
        ceil_to(self.0, COMMIT_ALIGNMENT).map(Self)
    }

    /// Returns instant(m): the first whole nanosecond at or after the start
    /// of sample m. Implements the exact integer formula of [TIME-02]
    /// (02 section 2.3):
    ///
    /// ```text
    /// s = ⌊m / R⌋,  r = m mod R,  ns = ⌈r × 10^9 / R⌉
    /// ```
    ///
    /// # Errors
    ///
    /// [`TimeError::SecondsOutOfRange`] when s does not fit in 48 bits. This
    /// can happen at 48 kHz for m ≥ 2^48 × 48 000.
    pub fn instant(self, rate: SampleRate) -> Result<PtpTimestamp, TimeError> {
        let (seconds, r) = rate.div_rem(self.0);
        // r × 10^9 / R = r × (3 × 10^9 / R) / 3 with an integer 3 × 10^9 / R,
        // and r × (3 × 10^9 / R) < 3 × 10^9 < 2^32: the ceiling in u32.
        let nanoseconds = match rate {
            SampleRate::Hz48000 => (r * 62_500).div_ceil(3),
            SampleRate::Hz96000 => (r * 31_250).div_ceil(3),
        };
        PtpTimestamp::new(seconds, nanoseconds)
    }
}

/// A PTP time (s, ns) of the system timescale: TAI seconds and nanoseconds
/// since 1970-01-01 00:00:00 TAI ([TIME-01]).
///
/// s fits in 48 bits and ns is at most 999 999 999. `Ord` is time order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PtpTimestamp {
    seconds: u64,
    nanoseconds: u32,
}

impl PtpTimestamp {
    /// The largest value of the 48-bit seconds field.
    pub const MAX_SECONDS: u64 = (1 << 48) - 1;

    /// The largest PTP time: (2^48 − 1, 999 999 999).
    pub const MAX: Self = Self {
        seconds: Self::MAX_SECONDS,
        nanoseconds: 999_999_999,
    };

    /// Length of the IEEE 1588 `Timestamp` wire form in bytes.
    pub const WIRE_LEN: usize = 10;

    /// Returns the PTP time (s, ns).
    ///
    /// # Errors
    ///
    /// [`TimeError::SecondsOutOfRange`] when s ≥ 2^48, and
    /// [`TimeError::NanosecondsOutOfRange`] when ns ≥ 10^9.
    pub const fn new(seconds: u64, nanoseconds: u32) -> Result<Self, TimeError> {
        if seconds > Self::MAX_SECONDS {
            Err(TimeError::SecondsOutOfRange)
        } else if nanoseconds >= 1_000_000_000 {
            Err(TimeError::NanosecondsOutOfRange)
        } else {
            Ok(Self {
                seconds,
                nanoseconds,
            })
        }
    }

    /// Returns s, the seconds field.
    pub const fn seconds(self) -> u64 {
        self.seconds
    }

    /// Returns ns, the nanoseconds field.
    pub const fn nanoseconds(self) -> u32 {
        self.nanoseconds
    }

    /// Returns the media time of the sample whose period holds this instant.
    /// Implements the exact integer formula of [TIME-02] (02 section 2.3):
    ///
    /// ```text
    /// m = s × R + ⌊ns × R / 10^9⌋
    /// ```
    ///
    /// # Errors
    ///
    /// [`TimeError::MediaTimeOverflow`] when m does not fit in 64 bits. This
    /// can happen at 96 kHz for s ≥ 192 153 584 101 141.
    pub fn to_media_time(self, rate: SampleRate) -> Result<MediaTime, TimeError> {
        // ns × R / 10^9 = ns × 3 / 31 250 at 96 kHz and half that at 48 kHz
        // (⌊⌊x / 31 250⌋ / 2⌋ = ⌊x / 62 500⌋), and ns × 3 < 3 × 10^9 < 2^32.
        // One constant divisor: the compiler merges two into a division call.
        let at_96k = self.nanoseconds * 3 / 31_250;
        let fraction = match rate {
            SampleRate::Hz48000 => at_96k >> 1,
            SampleRate::Hz96000 => at_96k,
        };
        self.seconds
            .checked_mul(u64::from(rate.hz()))
            .and_then(|whole| whole.checked_add(u64::from(fraction)))
            .map(MediaTime)
            .ok_or(TimeError::MediaTimeOverflow)
    }

    /// Returns the time as nanoseconds since the PTP epoch.
    pub fn as_nanos(self) -> u128 {
        u128::from(self.seconds) * u128::from(NANOS_PER_SECOND) + u128::from(self.nanoseconds)
    }

    /// Returns the PTP time `nanos` nanoseconds after the PTP epoch.
    ///
    /// # Errors
    ///
    /// [`TimeError::SecondsOutOfRange`] when the seconds do not fit in 48
    /// bits.
    pub fn from_nanos(nanos: u128) -> Result<Self, TimeError> {
        if let Ok(nanos) = u64::try_from(nanos) {
            let seconds = PER_SECOND.quotient(nanos >> 9);
            let nanoseconds = nanos - seconds * NANOS_PER_SECOND;
            return Self::new(
                seconds,
                u32::try_from(nanoseconds).map_err(|_| TimeError::NanosecondsOutOfRange)?,
            );
        }
        let per_second = u128::from(NANOS_PER_SECOND);
        let seconds =
            u64::try_from(nanos / per_second).map_err(|_| TimeError::SecondsOutOfRange)?;
        let nanoseconds =
            u32::try_from(nanos % per_second).map_err(|_| TimeError::NanosecondsOutOfRange)?;
        Self::new(seconds, nanoseconds)
    }

    /// Returns `self − earlier` in nanoseconds. Negative when `self` is
    /// earlier. Exact for every pair of PTP times.
    pub fn nanos_since(self, earlier: Self) -> i128 {
        (i128::from(self.seconds) - i128::from(earlier.seconds)) * i128::from(NANOS_PER_SECOND)
            + (i128::from(self.nanoseconds) - i128::from(earlier.nanoseconds))
    }

    /// Returns the IEEE 1588 `Timestamp` wire form: 48-bit seconds, then
    /// 32-bit nanoseconds, big-endian.
    pub fn to_bytes(self) -> [u8; Self::WIRE_LEN] {
        let mut bytes = [0; Self::WIRE_LEN];
        bytes[..6].copy_from_slice(&self.seconds.to_be_bytes()[2..]);
        bytes[6..].copy_from_slice(&self.nanoseconds.to_be_bytes());
        bytes
    }

    /// Reads the IEEE 1588 `Timestamp` wire form.
    ///
    /// # Errors
    ///
    /// [`TimeError::NanosecondsOutOfRange`] when the nanoseconds field is
    /// 10^9 or more.
    pub fn from_bytes(bytes: [u8; Self::WIRE_LEN]) -> Result<Self, TimeError> {
        let [s0, s1, s2, s3, s4, s5, n0, n1, n2, n3] = bytes;
        Self::new(
            u64::from_be_bytes([0, 0, s0, s1, s2, s3, s4, s5]),
            u32::from_be_bytes([n0, n1, n2, n3]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_790_000_000;

    fn ptp(seconds: u64, nanoseconds: u32) -> PtpTimestamp {
        PtpTimestamp::new(seconds, nanoseconds).unwrap()
    }

    /// 02 section 2.3, first example table: PTP time to media time.
    #[test]
    fn ptp_to_media_time_examples() {
        let cases = [
            (SampleRate::Hz96000, 0, 171_840_000_000_000),
            (SampleRate::Hz96000, 10_416, 171_840_000_000_000),
            (SampleRate::Hz96000, 10_417, 171_840_000_000_001),
            (SampleRate::Hz96000, 500_000_000, 171_840_000_048_000),
            (SampleRate::Hz96000, 999_999_999, 171_840_000_095_999),
            (SampleRate::Hz48000, 0, 85_920_000_000_000),
            (SampleRate::Hz48000, 500_000_000, 85_920_000_024_000),
            (SampleRate::Hz48000, 999_999_999, 85_920_000_047_999),
        ];
        for (rate, nanoseconds, media) in cases {
            assert_eq!(
                ptp(S, nanoseconds).to_media_time(rate),
                Ok(MediaTime(media))
            );
        }
    }

    /// 02 section 2.3, second example table: instant(m).
    #[test]
    fn media_time_to_instant_examples() {
        let cases = [
            (SampleRate::Hz96000, 171_840_000_000_001, 10_417),
            (SampleRate::Hz96000, 171_840_000_048_001, 500_010_417),
            (SampleRate::Hz96000, 171_840_000_095_999, 999_989_584),
            (SampleRate::Hz48000, 85_920_000_000_001, 20_834),
            (SampleRate::Hz48000, 85_920_000_047_999, 999_979_167),
        ];
        for (rate, media, nanoseconds) in cases {
            assert_eq!(MediaTime(media).instant(rate), Ok(ptp(S, nanoseconds)));
        }
    }

    /// [TIME-02]: converting instant(m) back gives m, for every sample
    /// position in a second.
    #[test]
    fn instant_round_trips_for_every_sample_of_a_second() {
        for rate in SampleRate::ALL {
            let base = S * u64::from(rate.hz());
            for r in 0..u64::from(rate.hz()) {
                let m = MediaTime(base + r);
                assert_eq!(m.instant(rate).unwrap().to_media_time(rate), Ok(m));
            }
        }
    }

    /// The 48-bit and 64-bit limits of the conversions (vectors section 3.3).
    #[test]
    fn conversion_limits() {
        assert_eq!(
            PtpTimestamp::MAX.to_media_time(SampleRate::Hz48000),
            Ok(MediaTime(13_510_798_882_111_487_999))
        );
        assert_eq!(
            PtpTimestamp::MAX.to_media_time(SampleRate::Hz96000),
            Err(TimeError::MediaTimeOverflow)
        );
        assert_eq!(
            MediaTime(u64::MAX).instant(SampleRate::Hz48000),
            Err(TimeError::SecondsOutOfRange)
        );
        assert_eq!(
            MediaTime(u64::MAX).instant(SampleRate::Hz96000),
            Ok(ptp(192_153_584_101_141, 162_656_250))
        );
        assert_eq!(
            PtpTimestamp::new(1 << 48, 0),
            Err(TimeError::SecondsOutOfRange)
        );
        assert_eq!(
            PtpTimestamp::new(0, 1_000_000_000),
            Err(TimeError::NanosecondsOutOfRange)
        );
    }

    /// [TIME-03] and [TIME-04] alignment, and `ceil24` of [ROUTE-49].
    #[test]
    fn alignment() {
        let t = MediaTime(171_840_000_048_001);
        assert!(!t.is_packet_aligned(PacketTime::N3));
        assert_eq!(
            t.packet_floor(PacketTime::N3),
            MediaTime(171_840_000_048_000)
        );
        assert_eq!(
            t.packet_ceil(PacketTime::N24),
            Some(MediaTime(171_840_000_048_024))
        );
        assert_eq!(t.commit_ceil(), Some(MediaTime(171_840_000_048_024)));
        assert!(MediaTime(171_840_000_048_000).is_commit_aligned());
        assert_eq!(MediaTime(u64::MAX).commit_ceil(), None);
    }

    /// The table of 01 section 4: channel limits and payload sizes.
    #[test]
    fn frame_rule_limits() {
        for (packet_time, payload) in PacketTime::ALL.into_iter().zip([1449, 1440, 1440, 1440]) {
            let limit = 1456 / (3 * usize::from(packet_time.samples()));
            assert_eq!(usize::from(packet_time.max_channels()), limit);
            assert_eq!(packet_time.payload_len(packet_time.max_channels()), payload);
        }
    }

    /// The `originTimestamp` of the Announce example in 02 section 12.
    #[test]
    fn ptp_timestamp_wire_form() {
        let bytes = [0x00, 0x00, 0x6a, 0xb1, 0x3b, 0x80, 0x1d, 0xcd, 0x65, 0x00];
        assert_eq!(PtpTimestamp::from_bytes(bytes), Ok(ptp(S, 500_000_000)));
        assert_eq!(ptp(S, 500_000_000).to_bytes(), bytes);
        assert_eq!(ptp(S, 0).nanos_since(ptp(S - 1, 999_999_999)), 1);
        assert_eq!(
            PtpTimestamp::from_nanos(PtpTimestamp::MAX.as_nanos()),
            Ok(PtpTimestamp::MAX)
        );
    }

    /// A xorshift64 sequence: reproducible test inputs.
    fn inputs(mut state: u64) -> impl Iterator<Item = u64> {
        core::iter::repeat_with(move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        })
    }

    /// Checks a [`Reciprocal`] against integer division: every dividend up
    /// to 2d, the dividends k·d + {0, 1, d − 1} of the 20 000 largest
    /// quotients (the error term n·e grows with n, so the top of the range
    /// is where an exactness bound fails first), every power of two ± 1 and
    /// its neighbouring multiples, and 100 000 random dividends.
    fn check_reciprocal(divisor: u64, bits: u32) {
        let reciprocal = Reciprocal::new(divisor, bits);
        let max = if bits == 64 {
            u64::MAX
        } else {
            (1 << bits) - 1
        };
        let check = |n: u64| {
            if n <= max {
                assert_eq!(reciprocal.quotient(n), n / divisor, "{n} / {divisor}");
            }
        };
        (0..=2 * divisor.min(100_000)).for_each(check);
        let top = max / divisor;
        for q in top.saturating_sub(20_000)..=top {
            for offset in [0, 1, divisor - 1] {
                check(q * divisor + offset.min(max - q * divisor));
            }
        }
        for k in 0..bits {
            let power = 1_u64 << k;
            for n in [power - 1, power, power + 1] {
                check(n);
                let below = n - n % divisor;
                check(below);
                check(below.saturating_sub(1));
                check(below.saturating_add(divisor));
            }
        }
        inputs(divisor ^ u64::from(bits))
            .take(100_000)
            .for_each(|n| check(n & max));
    }

    /// The reciprocals of the conversions, and divisors that stress the
    /// exactness bound (a small and a large odd divisor at the widest
    /// dividends that a 64-bit magic allows).
    #[test]
    fn reciprocals_equal_integer_division() {
        check_reciprocal(375, 57);
        check_reciprocal(1_953_125, 55);
        check_reciprocal(244_140_625, 52);
        check_reciprocal(3, 63);
        check_reciprocal(4_294_967_291, 63);
        check_reciprocal(1 << 20, 63);
    }

    /// [`SampleRate::div_rem`] is the integer quotient and remainder, for
    /// every value class: small, around whole seconds, wide and random.
    #[test]
    fn rate_div_rem_equals_integer_division() {
        for rate in SampleRate::ALL {
            let r = u64::from(rate.hz());
            let expect = |m: u64| (m / r, u32::try_from(m % r).unwrap());
            let whole = (0..64).filter_map(|k| (1_u64 << k).checked_mul(r));
            let samples = (0..3 * r)
                .chain((0..100_000).map(|k| u64::MAX - k))
                .chain(whole.flat_map(|m| [m - 1, m, m.saturating_add(1)]))
                .chain(inputs(r).take(100_000));
            for m in samples {
                assert_eq!(rate.div_rem(m), expect(m), "{m} at {r} Hz");
            }
        }
    }

    /// The exact [TIME-02] formula for instant(m) in 128-bit arithmetic.
    fn reference_instant(m: u64, rate: SampleRate) -> Result<PtpTimestamp, TimeError> {
        let r = u128::from(rate.hz());
        let (s, rem) = (u128::from(m) / r, u128::from(m) % r);
        let ns = (rem * u128::from(NANOS_PER_SECOND)).div_ceil(r);
        PtpTimestamp::new(u64::try_from(s).unwrap(), u32::try_from(ns).unwrap())
    }

    /// instant(m) equals the 128-bit formula for every sample of whole
    /// seconds at the bottom, at today's times, at 2^47 seconds and at the
    /// largest seconds field, and for random media times (including those
    /// beyond the 48-bit seconds field).
    #[test]
    fn instant_equals_the_exact_formula() {
        for rate in SampleRate::ALL {
            let r = u64::from(rate.hz());
            let last = (u64::MAX / r).min(PtpTimestamp::MAX_SECONDS);
            for seconds in [0, 1, S, 1 << 47, last - 1, last] {
                for rem in 0..r {
                    let Some(m) = seconds.checked_mul(r).and_then(|m| m.checked_add(rem)) else {
                        continue;
                    };
                    assert_eq!(MediaTime(m).instant(rate), reference_instant(m, rate));
                }
            }
            for m in inputs(r).take(200_000).chain([u64::MAX, u64::MAX - 1]) {
                assert_eq!(MediaTime(m).instant(rate), reference_instant(m, rate));
            }
        }
    }

    /// The exact [TIME-02] formula for the media time of a PTP time, in
    /// 128-bit arithmetic.
    fn reference_media(seconds: u64, ns: u32, rate: SampleRate) -> Result<MediaTime, TimeError> {
        let r = u128::from(rate.hz());
        let m = u128::from(seconds) * r + u128::from(ns) * r / u128::from(NANOS_PER_SECOND);
        u64::try_from(m)
            .map(MediaTime)
            .map_err(|_| TimeError::MediaTimeOverflow)
    }

    /// The media time of a PTP time equals the 128-bit formula for every
    /// nanosecond value. Both are non-decreasing in ns and the reference
    /// is a step function, so checking at both sides of each of its R
    /// steps per second (ns = ⌈f × 10^9 / R⌉ and the one before) covers
    /// every ns of a second; random times and the overflow edge besides.
    #[test]
    fn to_media_time_equals_the_exact_formula() {
        for rate in SampleRate::ALL {
            let r = u64::from(rate.hz());
            let check = |seconds: u64, ns: u32| {
                assert_eq!(
                    ptp(seconds, ns).to_media_time(rate),
                    reference_media(seconds, ns, rate),
                    "{seconds} s {ns} ns"
                );
            };
            for f in 0..r {
                let step = u32::try_from((f * NANOS_PER_SECOND).div_ceil(r)).unwrap();
                for seconds in [0, S, PtpTimestamp::MAX_SECONDS] {
                    check(seconds, step);
                    check(seconds, step.saturating_sub(1));
                }
            }
            check(S, 999_999_999);
            let overflow = u64::MAX / r;
            for seconds in [overflow - 1, overflow, overflow + 1] {
                if seconds <= PtpTimestamp::MAX_SECONDS {
                    check(seconds, 0);
                    check(seconds, 999_999_999);
                }
            }
            for n in inputs(r).take(200_000) {
                check(
                    (n >> 16) & PtpTimestamp::MAX_SECONDS,
                    u32::try_from(n % NANOS_PER_SECOND).unwrap(),
                );
            }
        }
    }

    /// The nanoseconds since the epoch split into whole seconds and
    /// nanoseconds exactly: around whole seconds near 0, near the 48-bit
    /// seconds limit and at the 64-bit edge, and at random.
    #[test]
    fn from_nanos_splits_exactly() {
        let check = |nanos: u64| {
            let expect = PtpTimestamp::new(
                nanos / NANOS_PER_SECOND,
                u32::try_from(nanos % NANOS_PER_SECOND).unwrap(),
            );
            assert_eq!(
                PtpTimestamp::from_nanos(u128::from(nanos)),
                expect,
                "{nanos}"
            );
        };
        let edge = u64::MAX / NANOS_PER_SECOND;
        for seconds in (0..1_000).chain(edge - 1_000..=edge) {
            for offset in [0, 1, NANOS_PER_SECOND - 1] {
                if let Some(nanos) = (seconds * NANOS_PER_SECOND).checked_add(offset) {
                    check(nanos);
                }
            }
        }
        inputs(NANOS_PER_SECOND).take(200_000).for_each(check);
        check(u64::MAX);
    }

    /// The packet-time helpers equal integer arithmetic by N.
    #[test]
    fn packet_time_arithmetic_equals_integer_arithmetic() {
        for packet_time in PacketTime::ALL {
            let n = u64::from(packet_time.samples());
            for value in (0..1_000)
                .chain(u64::MAX - 1_000..=u64::MAX)
                .chain(inputs(n).take(10_000))
            {
                assert_eq!(packet_time.remainder(value), value % n);
                assert_eq!(packet_time.floor(value), value - value % n);
                assert_eq!(packet_time.div_ceil(value), value.div_ceil(n));
                let time = MediaTime(value);
                assert_eq!(time.is_packet_aligned(packet_time), value % n == 0);
                assert_eq!(time.packet_floor(packet_time).0, value - value % n);
                assert_eq!(
                    time.packet_ceil(packet_time).map(|t| t.0),
                    ceil_to(value, n)
                );
            }
        }
    }
}
