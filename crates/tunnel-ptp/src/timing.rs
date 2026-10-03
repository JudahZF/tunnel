//! The timer values of the profile (02 sections 4 and 7.3) that
//! `tunnel_types::constants` does not hold. Timers run on
//! [`tunnel_types::Instant`].

use core::time::Duration;

/// `T_announce_rx`: the Announce receipt timeout, announceReceiptTimeout ×
/// announce interval = 3 × 250 ms (02 section 7.3, clause 9.2.6.12).
pub const T_ANNOUNCE_RX: Duration = Duration::from_millis(750);

/// `T_sync_rx`: the Sync receipt timeout, 3 Sync intervals (02 section 7.3).
pub const T_SYNC_RX: Duration = Duration::from_millis(375);

/// `FOREIGN_MASTER_TIME_WINDOW`: 4 announce intervals (02 section 4).
pub const FOREIGN_MASTER_TIME_WINDOW: Duration = Duration::from_secs(1);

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
