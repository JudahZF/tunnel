//! The hardware-class time base of the PTP driver ([TIME-31]): event
//! timestamps from the PL MAC and the PL disciplined clock that the servo
//! steers. The host class uses [`TimeBase::Software`] and is unchanged.
//!
//! The MAC timestamps PTP event messages with the fabric clock
//! (`tunnel_disciplined_clock`, `fpga/clock`), so the clock actions must go
//! to that clock: [`FabricClock`]. The driver still applies them to its
//! software PTP clock too, so that the drivers that read
//! [`crate::ptp_clock::PtpClock`] keep `time_valid` and an approximate PTP
//! time; that mirror runs on the CPU oscillator and is not exact.
//!
//! Matching: the bridge ([`crate::mac::bridge`]) publishes each matched
//! record into [`HardwareTimestamps`]. The driver takes the RX timestamp of
//! each event datagram by path and PTP fields, and polls for the TX
//! timestamp of each Sync or `Delay_Req` it sent. A timestamp of another
//! timeline (before the last seed or step) is refused. Every missing,
//! stale or late timestamp is counted in the table
//! ([`crate::mac::timestamps::TableCounts`]); there is no fallback to
//! software timestamps.

use std::time::Duration;

use tunnel_ptp::FrequencyAdjust;
use tunnel_types::{ClockState, PtpTimestamp};

use crate::mac::timestamps::HardwareTimestamps;

/// How long the driver waits for the TX timestamp of a sent event message.
/// The MAC records it after the frame's FCS; the bridge waits on the MAC
/// interrupt, so it normally takes tens of microseconds.
pub const TX_TIMESTAMP_TIMEOUT: Duration = Duration::from_millis(20);

/// How often the driver looks for TX timestamps while one is due.
pub const TX_TIMESTAMP_POLL: Duration = Duration::from_millis(1);

/// An action on the fabric clock (`fpga/clock/README.md`, command
/// contract).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FabricAction {
    /// SEED: set the time (from `ClockAction::SetFromRealTimeClock`).
    Seed(PtpTimestamp),
    /// STEP by a signed number of nanoseconds.
    Step(i128),
    /// FREQUENCY in parts per trillion.
    Frequency(FrequencyAdjust),
}

/// A fabric clock command that did not apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FabricClockError {
    /// The clock refused it: the response error code (1..8) of the command
    /// contract.
    #[error("fabric clock refused the command: error {0}")]
    Refused(u8),
    /// The register bridge did not answer.
    #[error("the fabric clock bridge did not answer")]
    NoResponse,
}

/// The PL disciplined clock, as the PTP driver steers it. The board
/// implementation is [`super::fabric::BridgeClock`], through the register
/// bridge `fpga/clock/ps/tunnel_clock_axi.sv`.
pub trait FabricClock: Send {
    /// Applies `action`. Returns the clock's timeline afterwards: SEED and
    /// STEP start a new one and flush the timestamp queues.
    ///
    /// # Errors
    ///
    /// The refusal; the clock is unchanged.
    fn apply(&mut self, action: FabricAction) -> Result<u64, FabricClockError>;

    /// STATE: the machine's state and `time_valid`. Returns the timeline.
    ///
    /// # Errors
    ///
    /// The refusal.
    fn set_state(&mut self, state: ClockState, valid: bool) -> Result<u64, FabricClockError>;

    /// The fabric time now (a coherent snapshot), or `None` before a seed.
    fn now(&mut self) -> Option<PtpTimestamp>;
}

/// The hardware time base.
pub struct HardwareTime {
    /// The table that the MAC bridges fill.
    pub timestamps: HardwareTimestamps,
    /// The fabric clock.
    pub clock: Box<dyn FabricClock>,
}

impl std::fmt::Debug for HardwareTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardwareTime")
            .field("timestamps", &self.timestamps)
            .finish_non_exhaustive()
    }
}

/// Where the PTP driver's timestamps come from and which clock it steers.
#[derive(Debug, Default)]
pub enum TimeBase {
    /// Host class: socket timestamps on the software PTP clock.
    #[default]
    Software,
    /// Hardware class: MAC timestamps of the fabric clock.
    Hardware(HardwareTime),
}
