//! Linux and Apple systems: socket options through libc.

use std::io;
use std::os::fd::AsRawFd;

use libc::c_int;

/// Sets the IPv4 Don't Fragment bit on every datagram that `socket` sends
/// ([WIRE-01]).
///
/// Linux sets `IP_MTU_DISCOVER` to `IP_PMTUDISC_DO`: every datagram has DF,
/// whatever `net.ipv4.ip_no_pmtu_disc` says, and a datagram above the path
/// MTU fails to send instead of being fragmented. Apple systems set
/// `IP_DONTFRAG`.
///
/// # Errors
///
/// The OS error.
pub fn set_dont_fragment(socket: &socket2::Socket) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (name, value): (c_int, c_int) = (libc::IP_MTU_DISCOVER, libc::IP_PMTUDISC_DO);
    #[cfg(target_vendor = "apple")]
    let (name, value): (c_int, c_int) = (libc::IP_DONTFRAG, 1);
    let len = libc::socklen_t::try_from(size_of_val(&value)).map_err(io::Error::other)?;
    // SAFETY: the descriptor is an open socket that `socket` keeps open for
    // the whole call, and the option value is a `c_int` on the stack, passed
    // with its exact size.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            name,
            (&raw const value).cast(),
            len,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use socket2::{Domain, Protocol, Socket, Type};

    use super::*;

    /// [WIRE-01]: the option reads back as set.
    #[test]
    fn dont_fragment_is_set() {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        set_dont_fragment(&socket).unwrap();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (name, expected) = (libc::IP_MTU_DISCOVER, libc::IP_PMTUDISC_DO);
        #[cfg(target_vendor = "apple")]
        let (name, expected) = (libc::IP_DONTFRAG, 1);
        let mut value: c_int = 0;
        let mut len = libc::socklen_t::try_from(size_of_val(&value)).unwrap();
        // SAFETY: an open socket, and an out value of the size given.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                name,
                (&raw mut value).cast(),
                &raw mut len,
            )
        };
        assert_eq!((result, value), (0, expected));
    }
}
