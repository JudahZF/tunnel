//! Sample rate, packet time, media time and PTP time (02-timing.md section 2).

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::constants::{BYTES_PER_SAMPLE, COMMIT_ALIGNMENT};

/// Nanoseconds in one second.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Uses a u32 quotient seed only after checking its exact product and remainder.
/// Any failed check retains full-range integer division.
#[inline]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "The approximate seed is range-checked and accepted only after exact product and remainder checks"
)]
fn div_rem_bounded(numerator: u64, denominator: u32) -> (u64, u64) {
    let bounded = (|| {
        if denominator == 0 {
            return None;
        }
        let seed = (numerator as f64) / f64::from(denominator);
        if !(0.0..4_294_967_296.0).contains(&seed) {
            return None;
        }
        let mut quotient = seed as u32;
        let denominator = u64::from(denominator);
        let mut product = u64::from(quotient).checked_mul(denominator)?;
        for _ in 0..2 {
            if product > numerator {
                quotient = quotient.checked_sub(1)?;
                product -= denominator;
            } else if numerator - product >= denominator {
                quotient = quotient.checked_add(1)?;
                product = product.checked_add(denominator)?;
            }
        }
        let remainder = numerator.checked_sub(product)?;
        (remainder < denominator).then_some((u64::from(quotient), remainder))
    })();
    bounded.unwrap_or_else(|| {
        let denominator = u64::from(denominator);
        (numerator / denominator, numerator % denominator)
    })
}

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
        self.0.is_multiple_of(u64::from(packet_time.samples()))
    }

    /// Returns the timestamp of the packet that holds this sample: packet k
    /// holds samples k × N to k × N + N − 1 ([TIME-03]).
    #[must_use]
    pub fn packet_floor(self, packet_time: PacketTime) -> Self {
        Self(self.0 - self.0 % u64::from(packet_time.samples()))
    }

    /// Returns the first packet boundary at or after this media time
    /// ([TIME-03]), or `None` on overflow.
    #[must_use]
    pub fn packet_ceil(self, packet_time: PacketTime) -> Option<Self> {
        ceil_to(self.0, u64::from(packet_time.samples())).map(Self)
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
        let rate = rate.hz();
        let (seconds, remainder) = div_rem_bounded(self.0, rate);
        // r < R ≤ 96 000, so r × 10^9 < 2^47 and ns < 10^9.
        let (fraction, remainder) = div_rem_bounded(remainder * NANOS_PER_SECOND, rate);
        let nanoseconds = fraction + u64::from(remainder != 0);
        PtpTimestamp::new(
            seconds,
            u32::try_from(nanoseconds).map_err(|_| TimeError::NanosecondsOutOfRange)?,
        )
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
        let rate = u64::from(rate.hz());
        // ns < 10^9 and R ≤ 96 000, so ns × R < 2^47.
        let (fraction, _) = div_rem_bounded(u64::from(self.nanoseconds) * rate, 1_000_000_000);
        self.seconds
            .checked_mul(rate)
            .and_then(|whole| whole.checked_add(fraction))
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
            let (seconds, nanoseconds) = div_rem_bounded(nanos, 1_000_000_000);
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

    /// The float-seeded quotient and remainder always equal integer division,
    /// on both sides of the u32 seed range and at the conversion divisors.
    #[test]
    fn bounded_division_equals_integer_division() {
        for denominator in [1_u32, 3, 48_000, 96_000, 1_000_000_000, u32::MAX] {
            let d = u64::from(denominator);
            for quotient in [
                0,
                1,
                12_345,
                u64::from(u32::MAX) - 1,
                u64::from(u32::MAX),
                1 << 32,
            ] {
                for offset in [0, 1, d - 1] {
                    let Some(numerator) =
                        quotient.checked_mul(d).and_then(|n| n.checked_add(offset))
                    else {
                        continue;
                    };
                    assert_eq!(
                        div_rem_bounded(numerator, denominator),
                        (numerator / d, numerator % d),
                        "{numerator}/{denominator}"
                    );
                }
            }
            assert_eq!(
                div_rem_bounded(u64::MAX, denominator),
                (u64::MAX / d, u64::MAX % d)
            );
        }
        assert_eq!(div_rem_bounded(0, u32::MAX), (0, 0));
    }
}
