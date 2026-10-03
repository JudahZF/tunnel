//! The operating system calls of the Tunnel host runtime that the standard
//! library and socket2 do not wrap: the IPv4 Don't Fragment option
//! ([WIRE-01]) and, on Windows, the high-resolution timer and the MMCSS
//! task of [PROF-35].
//!
//! The rest of the workspace forbids `unsafe` code. Here each foreign call
//! sits in one small function: its arguments are plain values that live
//! for the call, and its result is checked. Each `unsafe` block says why
//! the call is sound.

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod unix;
#[cfg(windows)]
pub mod windows;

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
