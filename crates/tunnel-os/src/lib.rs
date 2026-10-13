//! The operating system calls of the Tunnel host runtime that the standard
//! library and socket2 do not wrap: the IPv4 Don't Fragment option
//! ([WIRE-01]), on Linux the batched media receive ([`batch`]) and, on Windows, the high-resolution timer and the MMCSS
//! task of [PROF-35]. Also the datagram ring of the socket readers
//! ([`ring`]), whose windows a receive fills in place. On Linux, for the
//! hardware class: UIO register maps and interrupts ([`uio`]) and a TAP
//! interface ([`tap`]) for the PL MAC.
//!
//! The rest of the workspace forbids `unsafe` code. Here each foreign call
//! sits in one small function: its arguments are plain values that live
//! for the call, and its result is checked. Each `unsafe` block says why
//! the call is sound.

#[cfg(target_os = "linux")]
pub mod batch;
#[cfg(target_os = "linux")]
mod linux_policy;
pub mod ring;
#[cfg(target_os = "linux")]
pub mod tap;
#[cfg(target_os = "linux")]
pub mod uio;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod unix;
#[cfg(windows)]
pub mod windows;

use std::sync::atomic::{AtomicBool, Ordering};

/// A role in the private Zybo startup scheduling diagnostic. The policy of
/// each role depends on the [`ZyboPlacement`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticThreadRole {
    /// The Observer output worker: FIFO85 on CPU0 (clock90), FIFO68 on CPU1
    /// (frame).
    Output,
    /// The media thread: FIFO80 on CPU1 (clock90), FIFO70 on CPU1 (frame).
    Media,
    /// The readers of precise (media) sockets: FIFO70 on CPU0 (clock90),
    /// FIFO72 on CPU1 (frame), above the media thread that their drain
    /// watermark releases.
    PreciseReader,
    /// Both PTP socket readers: FIFO90 (clock90) or FIFO80 (frame) on CPU0.
    PtpReader,
    /// The device control group (the PTP, control and product drivers and
    /// the control socket readers): FIFO90 (clock90) or FIFO40 (frame) on
    /// CPU0. The group shares one level: its threads talk over std mpsc
    /// channels, and a receiver above a preempted sender on the same CPU
    /// spins in `sched_yield`.
    Control,
    /// Normal priority on CPUs 0 and 1.
    Ordinary,
}

/// The thread placement of the private Zybo board policy. Every FIFO role
/// is reset-on-fork.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ZyboPlacement {
    /// The capture-pool-16 placement: control and PTP above the output on
    /// CPU0, media alone on CPU1.
    #[default]
    Clock90,
    /// The frame path (Observer V0, plan H): PTP readers and the control
    /// group on CPU0, below threaded NAPI (FIFO85, set outside the
    /// process); reader, media and output on CPU1.
    Frame,
}

static FRAME_PLACEMENT: AtomicBool = AtomicBool::new(false);

/// Selects the placement that [`apply_zybo_diagnostic_thread_policy`]
/// applies from now on. Call it before the first thread starts: a running
/// thread keeps its policy.
pub fn set_zybo_placement(placement: ZyboPlacement) {
    FRAME_PLACEMENT.store(placement == ZyboPlacement::Frame, Ordering::Relaxed);
}

/// The placement that [`set_zybo_placement`] selected.
pub fn zybo_placement() -> ZyboPlacement {
    if FRAME_PLACEMENT.load(Ordering::Relaxed) {
        ZyboPlacement::Frame
    } else {
        ZyboPlacement::Clock90
    }
}

/// Whether the explicit private Linux board policy is enabled.
pub fn zybo_diagnostic_thread_policy_enabled() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("OBSERVER_ZYBO_DIAGNOSTIC_POLICY").as_deref()
            == Some(std::ffi::OsStr::new("1"))
}

/// Applies the private board policy to this thread before it starts work.
///
/// This is a no-op unless Linux and `OBSERVER_ZYBO_DIAGNOSTIC_POLICY=1`.
/// Affinity, scheduling, and readback are separate operations. On error,
/// an earlier operation may have succeeded; the caller must remain muted
/// or exit rather than continue under an unknown policy.
///
/// # Errors
///
/// The OS error, or an error when policy readback differs from the request.
pub fn apply_zybo_diagnostic_thread_policy(role: DiagnosticThreadRole) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux_policy::apply(
            role,
            zybo_placement(),
            zybo_diagnostic_thread_policy_enabled(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = role;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub use unix::set_dont_fragment;
#[cfg(windows)]
pub use windows::set_dont_fragment;

/// Sets the IPv4 Don't Fragment bit on every datagram that `socket` sends
/// ([WIRE-01]). Not available on this system.
///
/// # Errors
///
/// Always [`std::io::ErrorKind::Unsupported`].
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
pub fn set_dont_fragment(_socket: &socket2::Socket) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}
