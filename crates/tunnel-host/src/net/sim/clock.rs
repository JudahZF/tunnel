//! The clocks of simulated hosts: virtual time through an offset and a
//! drift.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tunnel_types::Instant;

use super::HostClock;
use crate::clock::Clock;

/// Parts per billion in one.
const PPB: i128 = 1_000_000_000;

/// The host's monotonic time at virtual time `virtual_ns`:
/// offset + v + ⌊v × drift / 10⁹⌋. It never goes back while v grows,
/// because the drift is above −10⁹ ppb.
pub(super) fn local(clock: &HostClock, virtual_ns: u64) -> Instant {
    let elapsed = i128::from(virtual_ns);
    let drifted = elapsed + (elapsed * i128::from(clock.drift_ppb)).div_euclid(PPB);
    let nanos = i128::try_from(clock.offset.as_nanos()).unwrap_or(i128::MAX) + drifted;
    Instant::from_nanos(u64::try_from(nanos.max(0)).unwrap_or(u64::MAX))
}

/// The earliest virtual time at which the host's clock reads `at` or
/// later: when to wake a driver for a deadline on its host's clock.
pub(super) fn virtual_at(clock: &HostClock, at: Instant) -> u64 {
    let offset = i128::try_from(clock.offset.as_nanos()).unwrap_or(i128::MAX);
    let distance = i128::from(at.as_nanos()) - offset;
    if distance <= 0 {
        return 0;
    }
    let factor = PPB + i128::from(clock.drift_ppb);
    // Round up, then correct the rounding of the forward map.
    let mut guess =
        u64::try_from((distance * PPB + factor - 1).div_euclid(factor)).unwrap_or(u64::MAX);
    while guess < u64::MAX && local(clock, guess) < at {
        guess += 1;
    }
    while guess > 0 && local(clock, guess - 1) >= at {
        guess -= 1;
    }
    guess
}

/// The [`Clock`] of one simulated host.
#[derive(Debug)]
pub(super) struct SimClock {
    time: Arc<AtomicU64>,
    clock: HostClock,
}

impl SimClock {
    pub(super) const fn new(time: Arc<AtomicU64>, clock: HostClock) -> Self {
        Self { time, clock }
    }
}

impl Clock for SimClock {
    fn now(&self) -> Instant {
        local(&self.clock, self.time.load(Ordering::Relaxed))
    }

    /// UTC follows virtual time: the real-time clock of every host is
    /// right, so systems created on different hosts start close together.
    fn utc(&self) -> Duration {
        self.clock
            .utc
            .saturating_add(Duration::from_nanos(self.time.load(Ordering::Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deadline on a drifting host clock maps to the first virtual
    /// nanosecond at which that clock has reached it, for fast and slow
    /// clocks: the scheduler never wakes a driver early.
    #[test]
    fn virtual_at_inverts_local() {
        for drift_ppb in [-200_000, 0, 1, 199_999] {
            let clock = HostClock {
                offset: Duration::from_millis(7),
                drift_ppb,
                utc: Duration::ZERO,
            };
            for deadline in [0, 7_000_000, 7_000_001, 1_234_567_891, 86_400_000_000_000] {
                let at = Instant::from_nanos(deadline);
                let when = virtual_at(&clock, at);
                assert!(local(&clock, when) >= at);
                assert!(when == 0 || local(&clock, when - 1) < at);
            }
        }
    }
}
