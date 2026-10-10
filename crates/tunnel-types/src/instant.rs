//! The caller's monotonic clock: the time input of every sans-IO timer.

use core::time::Duration;

use crate::time::PER_SECOND;

/// Nanoseconds in one microsecond.
const NANOS_PER_MICRO: u64 = 1_000;

/// A reading of the caller's monotonic clock, in nanoseconds from an origin
/// that the caller picks.
///
/// Every timer of the sans-IO crates uses this one type: control retries,
/// the duplicate cache and the adoption timer, the PTP clock state machine,
/// the routing stage, rebuild and liveness timers, and the product channel
/// timers. The state machines never read a clock. The caller passes the
/// current instant with each input, and asks each machine for its next
/// deadline.
///
/// It is not media time and it is not the PTP clock: a PTP clock step or
/// frequency change does not move it. Only the difference between two
/// instants has a meaning.
///
/// Intervals are [`Duration`]s: [`saturating_add`](Self::saturating_add)
/// gives a deadline and [`saturating_since`](Self::saturating_since) gives
/// the time between two instants. Arithmetic saturates at [`Instant::MAX`],
/// about 584 years after the origin, so a deadline never wraps.
///
/// The product channel takes time in microseconds ([PROD-46]).
/// [`from_micros`](Self::from_micros) and [`as_micros`](Self::as_micros)
/// convert exactly in both directions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Instant(u64);

impl Instant {
    /// The origin of the clock.
    pub const ZERO: Self = Self(0);

    /// The last instant: 2^64 − 1 ns after the origin.
    pub const MAX: Self = Self(u64::MAX);

    /// Returns the instant `nanos` nanoseconds after the origin.
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Returns the nanoseconds from the origin.
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Returns the instant `micros` microseconds after the origin. A value
    /// above `u64::MAX / 1000` (after [`Instant::MAX`]) gives
    /// [`Instant::MAX`].
    pub const fn from_micros(micros: u64) -> Self {
        match micros.checked_mul(NANOS_PER_MICRO) {
            Some(nanos) => Self(nanos),
            None => Self::MAX,
        }
    }

    /// Returns the whole microseconds from the origin, rounded down. For
    /// each `micros` that [`from_micros`](Self::from_micros) does not
    /// saturate, `Instant::from_micros(micros).as_micros() == micros`.
    pub const fn as_micros(self) -> u64 {
        self.0 / NANOS_PER_MICRO
    }

    /// Returns the instant `duration` after this one, or [`Instant::MAX`] if
    /// that is later.
    #[must_use]
    pub fn saturating_add(self, duration: Duration) -> Self {
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(nanos))
    }

    /// Returns the time from `earlier` to this instant, or zero when
    /// `earlier` is later. Splits the nanoseconds into seconds without a
    /// division ([`crate::Reciprocal`]): a cycle measures its lateness so.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the nanoseconds after the whole seconds are below 10^9"
    )]
    pub const fn saturating_since(self, earlier: Self) -> Duration {
        let nanos = self.0.saturating_sub(earlier.0);
        let seconds = PER_SECOND.quotient(nanos >> 9);
        Duration::new(seconds, (nanos - seconds * 1_000_000_000) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [PROD-46] gives time in microseconds: the conversion is exact both
    /// ways, and deadlines saturate at the end of the clock.
    #[test]
    fn microseconds_are_exact_and_deadlines_saturate() {
        let last = u64::MAX / NANOS_PER_MICRO;
        for micros in [0, 1, 3_150_000, last] {
            assert_eq!(Instant::from_micros(micros).as_micros(), micros);
        }
        assert_eq!(Instant::from_micros(last + 1), Instant::MAX);
        assert_eq!(
            Instant::from_micros(1).saturating_add(Duration::from_nanos(1)),
            Instant::from_nanos(1_001)
        );
        assert_eq!(
            Instant::from_micros(last).saturating_add(Duration::MAX),
            Instant::MAX
        );
        assert_eq!(
            Instant::ZERO.saturating_since(Instant::from_nanos(5)),
            Duration::ZERO
        );
    }

    /// The division-free split equals `Duration::from_nanos` around whole
    /// seconds, at the 64-bit edge and for spread-out values.
    #[test]
    fn saturating_since_equals_the_nanosecond_duration() {
        let second = 1_000_000_000_u64;
        let edge = u64::MAX / second;
        let around = (0..2_000).chain(edge - 2_000..=edge).flat_map(|s| {
            [0, 1, second - 1].map(move |offset| (s * second).saturating_add(offset))
        });
        let spread = (0..64).flat_map(|k| [(1_u64 << k) - 1, 1 << k, (1 << k) + 1]);
        for nanos in around.chain(spread).chain([u64::MAX]) {
            assert_eq!(
                Instant::from_nanos(nanos).saturating_since(Instant::ZERO),
                Duration::from_nanos(nanos),
                "{nanos}"
            );
        }
    }
}
