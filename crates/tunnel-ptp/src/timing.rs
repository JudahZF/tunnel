//! The timer values of the profile (02 sections 4 and 7.3) that
//! `tunnel_types::constants` does not hold. Timers run on
//! [`tunnel_types::Instant`].

use core::time::Duration;

use tunnel_types::constants::{ANNOUNCE_INTERVAL, SYNC_INTERVAL};

/// announceReceiptTimeout: the Announce intervals after a master's last
/// Announce at which its record ends (clause 9.2.6.12).
pub(crate) const ANNOUNCE_RECEIPT_TIMEOUT: u32 = 3;

/// The foreign master time window in Announce intervals (02 section 4).
pub(crate) const FOREIGN_MASTER_WINDOW_INTERVALS: u32 = 4;

/// `T_announce_rx`: the Announce receipt timeout, announceReceiptTimeout ×
/// announce interval = 3 × 250 ms (02 section 7.3, clause 9.2.6.12).
pub const T_ANNOUNCE_RX: Duration = ANNOUNCE_INTERVAL.saturating_mul(ANNOUNCE_RECEIPT_TIMEOUT);

/// `T_sync_rx` in Sync intervals (02 section 7.3).
pub(crate) const SYNC_RECEIPT_TIMEOUT: u32 = 3;

/// `T_sync_rx`: the Sync receipt timeout, 3 Sync intervals (02 section 7.3).
pub const T_SYNC_RX: Duration = SYNC_INTERVAL.saturating_mul(SYNC_RECEIPT_TIMEOUT);

/// `FOREIGN_MASTER_TIME_WINDOW`: 4 announce intervals (02 section 4).
pub const FOREIGN_MASTER_TIME_WINDOW: Duration =
    ANNOUNCE_INTERVAL.saturating_mul(FOREIGN_MASTER_WINDOW_INTERVALS);

/// `FOREIGN_MASTER_THRESHOLD`: Announce messages in the window that
/// qualify a foreign master (02 section 4).
pub const FOREIGN_MASTER_THRESHOLD: usize = 2;

/// Syncs in the offset filter window. The window is "full" when it holds
/// this many (02 section 7.2, `offset_f`).
pub const OFFSET_WINDOW: usize = 8;

/// Consecutive good Syncs that lock the clock, and consecutive bad Syncs
/// that unlock it (02 section 7.4, rows 10 and 11).
pub const LOCK_COUNT: u8 = 8;

/// Shortest interval between two `Delay_Req` messages on one port:
/// 2^logMinDelayReqInterval = 125 ms.
pub const DELAY_REQ_INTERVAL_MIN: Duration = Duration::from_millis(125);

/// Longest interval between two `Delay_Req` messages on one port:
/// 2^(logMinDelayReqInterval + 1) = 250 ms.
pub const DELAY_REQ_INTERVAL_MAX: Duration = Duration::from_millis(250);

/// The message intervals of the parent that the follower's timers scale
/// with. The Tunnel profile fixes them (02 section 4). In the open profile
/// they come from the parent's logMessageInterval, and the timers that the
/// Tunnel profile states in time scale by the ratio to its intervals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Intervals {
    /// The Sync interval.
    pub(crate) sync: Duration,
    /// The shortest `Delay_Req` interval; each is at most twice that.
    pub(crate) delay_req: Duration,
}

impl Intervals {
    /// The intervals of the Tunnel profile: 125 ms each.
    pub(crate) const TUNNEL: Self = Self {
        sync: SYNC_INTERVAL,
        delay_req: DELAY_REQ_INTERVAL_MIN,
    };

    /// Returns `T_sync_rx`: [`SYNC_RECEIPT_TIMEOUT`] Sync intervals.
    pub(crate) const fn sync_receipt_timeout(self) -> Duration {
        self.sync.saturating_mul(SYNC_RECEIPT_TIMEOUT)
    }

    /// Returns `span`, a time of the Tunnel profile's `Delay_Req` interval,
    /// at this one: the same number of exchanges.
    pub(crate) fn per_delay_req(self, span: Duration) -> Duration {
        let nanos = span.as_nanos() * self.delay_req.as_nanos() / DELAY_REQ_INTERVAL_MIN.as_nanos();
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }
}

/// Returns a duration in nanoseconds. Every duration of the crate fits.
pub(crate) fn nanos_of(duration: Duration) -> i128 {
    i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)
}

/// The shortest logMessageInterval that the crate uses: 2^-7 s, about 8 ms.
pub(crate) const LOG_INTERVAL_MIN: i8 = -7;

/// The longest logMessageInterval that the crate uses: 2^5 s = 32 s.
pub(crate) const LOG_INTERVAL_MAX: i8 = 5;

/// Returns 2^`log` seconds, the interval of a logMessageInterval, with
/// `log` limited to [`LOG_INTERVAL_MIN`] to [`LOG_INTERVAL_MAX`].
pub(crate) fn log_interval(log: i8) -> Duration {
    const SECOND: u64 = 1_000_000_000;
    let log = log.clamp(LOG_INTERVAL_MIN, LOG_INTERVAL_MAX);
    let shift = log.unsigned_abs();
    Duration::from_nanos(if log < 0 {
        SECOND >> shift
    } else {
        SECOND << shift
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_intervals() {
        assert_eq!(log_interval(-3), DELAY_REQ_INTERVAL_MIN);
        assert_eq!(log_interval(1), Duration::from_secs(2));
        assert_eq!(log_interval(i8::MIN), Duration::from_nanos(7_812_500));
        assert_eq!(log_interval(0x7F), Duration::from_secs(32));
    }
}
