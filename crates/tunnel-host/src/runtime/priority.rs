//! Real-time priority of host threads, with the mechanism of each OS
//! ([PROF-35]).

#[cfg(windows)]
use tunnel_os::windows::ProAudio;

use crate::driver::Period;

/// The `SCHED_FIFO` priority of the network thread on Linux ([PROF-35]).
/// On Windows, a thread that asks for it enters MMCSS "Pro Audio".
pub const NETWORK: u8 = 80;

/// The `SCHED_FIFO` priority of the PTP driver on Linux: above the network
/// thread, so that it sends at its send timestamp. It runs for a few µs per
/// PTP message.
pub const PTP: u8 = 81;

/// The `SCHED_FIFO` priority of the readers of precise sockets: below the
/// network thread, so that a flood of datagrams cannot hold back the cycle
/// ([PROF-37]).
pub const READER: u8 = 70;

/// A real-time promotion of the calling thread. Keep it for as long as the
/// thread runs: on Windows, dropping it ends the MMCSS task.
pub struct Promotion {
    /// What the thread got, for diagnostics.
    pub granted: String,
    /// Whether that is below the priority that it asked for.
    pub(super) lowered: bool,
    _guard: Guard,
}

/// What keeps a promotion.
enum Guard {
    Thread(
        #[expect(dead_code, reason = "held for the life of the promotion")]
        audio_thread_priority::RtPriorityHandle,
    ),
    #[cfg(windows)]
    ProAudio(#[expect(dead_code, reason = "held for the life of the task")] ProAudio),
}

/// Promotes the calling thread to real-time priority ([PROF-35]):
///
/// - Linux: `SCHED_FIFO` at `priority`, or the highest below it that the
///   system permits (`CAP_SYS_NICE` or `RLIMIT_RTPRIO`).
/// - macOS: `THREAD_TIME_CONSTRAINT_POLICY` with the period of `period`.
/// - Windows: the MMCSS task "Pro Audio" at `AVRT_PRIORITY_CRITICAL` for
///   [`NETWORK`], and the "Audio" task below it.
///
/// # Errors
///
/// What the OS said when it refused.
pub fn promote(priority: u8, period: Period) -> Result<Promotion, String> {
    #[cfg(windows)]
    if priority >= NETWORK {
        return ProAudio::enter()
            .map(|task| Promotion {
                granted: String::from("MMCSS Pro Audio, critical"),
                lowered: false,
                _guard: Guard::ProAudio(task),
            })
            .map_err(|error| error.to_string());
    }
    promote_thread(priority, period)
}

/// Linux: tries `priority`, then each lower one. The priority that the
/// crate asks for is global, so a lock keeps two threads from mixing them.
#[cfg(target_os = "linux")]
fn promote_thread(priority: u8, period: Period) -> Result<Promotion, String> {
    use std::sync::{Mutex, PoisonError};

    static PROMOTING: Mutex<()> = Mutex::new(());
    let _promoting = PROMOTING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut refusal = String::new();
    for granted in (1..=priority).rev() {
        audio_thread_priority::set_rt_priority(Some(granted));
        match audio_thread_priority::promote_current_thread_to_real_time(period.frames, period.rate)
        {
            Ok(handle) => {
                return Ok(Promotion {
                    granted: format!("SCHED_FIFO {granted} (asked {priority})"),
                    lowered: granted < priority,
                    _guard: Guard::Thread(handle),
                });
            }
            Err(error) => refusal = error.to_string(),
        }
    }
    Err(refusal)
}

/// Other systems: the crate's mechanism, which has no priority level.
#[cfg(not(target_os = "linux"))]
fn promote_thread(_priority: u8, period: Period) -> Result<Promotion, String> {
    audio_thread_priority::promote_current_thread_to_real_time(period.frames, period.rate)
        .map(|handle| Promotion {
            granted: format!(
                "real-time, period {} frames at {} Hz",
                period.frames, period.rate
            ),
            lowered: false,
            _guard: Guard::Thread(handle),
        })
        .map_err(|error| error.to_string())
}
