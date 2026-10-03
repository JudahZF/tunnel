//! Time inputs of the state machines.

use core::time::Duration;

use tunnel_types::{Instant, MediaTime, SampleRate};

/// The current time, as an input to every event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Now {
    /// Monotonic time, for timers of fixed length (stage timer, staged
    /// expiry, rebuild window, device loss).
    pub mono: Instant,
    /// Media time of the local PTP clock, for commit times.
    pub media: MediaTime,
}

/// Returns `duration` in whole samples at `rate`, rounded down.
pub(crate) fn samples(duration: Duration, rate: SampleRate) -> u64 {
    let samples = duration.as_nanos() * u128::from(rate.hz()) / 1_000_000_000;
    u64::try_from(samples).unwrap_or(u64::MAX)
}
