//! The timers of 07 section 6.2. They run on [`tunnel_types::Instant`],
//! which the caller makes from its microsecond clock with
//! [`Instant::from_micros`](tunnel_types::Instant::from_micros)
//! ([PROD-46]).

use core::time::Duration;

/// Retransmission timeouts of [PROD-26]. Entry *n* is the time from the
/// event that sets the timeout count to *n* until the next expiry. Entry 0
/// applies after a send with no timer running and after progress. The
/// expiry that makes the count 7 gives up, 3 150 ms after the last progress.
pub const RETRANSMIT_TIMEOUTS: [Duration; 7] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(800),
    Duration::from_millis(800),
];

/// The timeout count at which the sender resolves the destination again
/// ([PROD-26], [PROD-42]).
pub(crate) const RELOOKUP_COUNT: u8 = 2;

/// A sender lane with nothing in flight or queued, and a receiver lane with no
/// data, is deleted after this time ([PROD-32], [PROD-34]).
pub const LANE_IDLE_TIMEOUT: Duration = Duration::from_mins(1);

/// A location that is not used for this time leaves the cache ([PROD-41]).
pub const LOCATION_IDLE_TIMEOUT: Duration = Duration::from_mins(1);

/// The fewest receive lanes that a device supports at the same time, each
/// with a full 65 536-byte buffer ([PROD-20]).
pub const MIN_RECEIVE_LANES: usize = 4;

#[cfg(test)]
mod tests {
    use super::*;

    /// 07 section 6.2: the sender gives up 3 150 ms after the last progress.
    #[test]
    fn give_up_is_3150_ms_after_progress() {
        let total: Duration = RETRANSMIT_TIMEOUTS.iter().sum();
        assert_eq!(total, Duration::from_millis(3150));
    }
}
