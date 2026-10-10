//! The operating system calls of the Tunnel host runtime that the standard
//! library and socket2 do not wrap: the IPv4 Don't Fragment option
//! ([WIRE-01]), on Linux the batched media receive ([`batch`]) and, on Windows, the high-resolution timer and the MMCSS
//! task of [PROF-35].
//!
//! The rest of the workspace forbids `unsafe` code. Here each foreign call
//! sits in one small function: its arguments are plain values that live
//! for the call, and its result is checked. Each `unsafe` block says why
//! the call is sound.

#[cfg(target_os = "linux")]
pub mod batch;
#[cfg(target_os = "linux")]
mod linux_policy;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod unix;
#[cfg(windows)]
pub mod windows;

/// A role in the private Zybo startup scheduling diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticThreadRole {
    /// FIFO85 on CPU0, with reset-on-fork.
    Output,
    /// FIFO80 on CPU1, with reset-on-fork.
    Media,
    /// FIFO70 on CPU0, with reset-on-fork.
    PreciseReader,
    /// FIFO90 on CPU0, with reset-on-fork, for both PTP socket readers.
    PtpReader,
    /// FIFO90 on CPU0, with reset-on-fork, for the device control group.
    Control,
    /// Normal priority on CPUs 0 and 1.
    Ordinary,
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
        linux_policy::apply(role, zybo_diagnostic_thread_policy_enabled())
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
