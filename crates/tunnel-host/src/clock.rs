//! The host clock.
//!
//! Every sans-IO timer runs on [`Instant`]: the host's monotonic clock. PTP
//! time is a mapping from it ([`crate::ptp_clock`], [PROF-34]); the host
//! library never sets or slews the OS clock.

use std::time::{Duration, SystemTime};

use tunnel_types::Instant;

/// A source of monotonic time for one host.
///
/// Production uses [`SystemClock`]. The simulation gives each simulated
/// host its own clock in virtual time, with its own offset and drift, so
/// that PTP has real work to do.
pub trait Clock: Send + Sync {
    /// The host's monotonic time now. It never goes back.
    fn now(&self) -> Instant;

    /// The host's real-time clock: UTC as the time since the Unix epoch.
    /// The PTP driver uses it only for `ClockAction::SetFromRealTimeClock`,
    /// the start of a new system timescale (02 section 7.4), and adds the
    /// TAI − UTC offset itself.
    fn utc(&self) -> Duration;
}

/// The OS clocks: [`std::time::Instant`] for monotonic time, and
/// [`SystemTime`] for UTC.
#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
    origin: std::time::Instant,
}

impl SystemClock {
    /// A clock whose [`Instant::ZERO`] is now.
    pub fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::ZERO.saturating_add(self.origin.elapsed())
    }

    fn utc(&self) -> Duration {
        // A clock set before 1970 reads as the epoch.
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
    }
}
