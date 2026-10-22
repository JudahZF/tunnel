//! A Linux TAP interface: the netdev through which Linux sends and receives
//! the PL MAC's non-media frames (ARP, IGMP, PTP, control, discovery, the
//! product channel). The normal stack and the normal UDP sockets then work
//! on it unchanged; its carrier follows the PHY link.
//!
//! Attach to a persistent TAP that the system created for the service user
//! (`ip tuntap add mode tap user tunnel name tunnel-a`): then the process
//! needs no `CAP_NET_ADMIN`. The system sets its MAC and IPv4 address.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;

/// One open TAP queue, non-blocking, without packet information: each read
/// or write is one Ethernet frame, destination MAC first, no FCS.
#[derive(Debug)]
pub struct Tap {
    file: File,
}

/// `struct ifreq` with only the name and the flags of `TUNSETIFF`.
#[repr(C)]
struct IfReq {
    name: [libc::c_char; libc::IFNAMSIZ],
    flags: libc::c_short,
    _pad: [u8; 22],
}

impl Tap {
    /// Attaches to TAP interface `name`.
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a name of more than 15 bytes or with a NUL, or
    /// the OS error.
    pub fn open(name: &str) -> io::Result<Self> {
        if name.len() >= libc::IFNAMSIZ || name.bytes().any(|byte| byte == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bad interface name",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/net/tun")?;
        let mut request = IfReq {
            name: [0; libc::IFNAMSIZ],
            flags: libc::c_short::try_from(libc::IFF_TAP | libc::IFF_NO_PI)
                .map_err(io::Error::other)?,
            _pad: [0; 22],
        };
        for (to, from) in request.name.iter_mut().zip(name.bytes()) {
            *to = libc::c_char::from_ne_bytes([from]);
        }
        // SAFETY: an open tun descriptor and a live, initialised ifreq of
        // the kernel's layout (name, then the flags union member, padded to
        // 40 bytes).
        let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &raw mut request) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }

    /// One frame from Linux into `buffer`, or `None` when none waits.
    ///
    /// # Errors
    ///
    /// The OS error.
    pub fn recv(&self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        match (&self.file).read(buffer) {
            Ok(len) => Ok(Some(len)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// One frame to Linux.
    ///
    /// # Errors
    ///
    /// The OS error (for example `WouldBlock` when its queue is full).
    pub fn send(&self, frame: &[u8]) -> io::Result<()> {
        (&self.file).write(frame).map(|_| ())
    }

    /// Sets the carrier, so that the interface's operstate follows the PHY
    /// link.
    ///
    /// # Errors
    ///
    /// The OS error.
    pub fn set_carrier(&self, up: bool) -> io::Result<()> {
        let mut on = libc::c_int::from(up);
        // SAFETY: an attached tun descriptor and a live int argument.
        let result =
            unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TUNSETCARRIER, &raw mut on) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl AsFd for Tap {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request has the kernel's 40-byte `struct ifreq` size.
    #[test]
    fn request_layout() {
        assert_eq!(size_of::<IfReq>(), size_of::<libc::ifreq>());
    }

    #[test]
    fn refuses_bad_names() {
        assert_eq!(
            Tap::open("a-name-of-sixteen").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            Tap::open("a\0b").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
