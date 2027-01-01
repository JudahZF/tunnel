//! Linux batched UDP: receive with `recvmmsg` and `MSG_DONTWAIT`, kernel
//! receive timestamps and the receive buffer size, one send for a run of
//! datagrams (`UDP_SEGMENT`), and absolute sleeps on `CLOCK_MONOTONIC`.
//!
//! Kernel timestamps use `SO_TIMESTAMPNS_NEW` and its `struct
//! __kernel_timespec` (two `i64`) on every architecture. The `_OLD` option
//! that a 32-bit libc picks for `SO_TIMESTAMPNS` carries a `timespec` whose
//! width depends on the libc's time64 mode, so an armhf build could
//! misparse it.

use std::io;
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::time::Duration;

use libc::c_int;

/// Datagrams that one [`recv_batch`] call can take.
pub const BATCH: usize = 16;

/// `SO_TIMESTAMPNS_NEW`, also its `SCM_` control message type. The value
/// is the same in the asm-generic and x86 socket ABI (x86, Arm, `AArch64`,
/// RISC-V); alpha, MIPS, PA-RISC, PowerPC and SPARC differ and are not
/// supported: [`enable_timestamps`] fails there.
const SO_TIMESTAMPNS_NEW: Option<c_int> = if cfg!(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64"
)) {
    Some(64)
} else {
    None
};

/// `struct __kernel_timespec`: the time64 payload of `SCM_TIMESTAMPNS_NEW`.
#[repr(C)]
#[derive(Clone, Copy)]
struct KernelTimespec {
    sec: i64,
    nsec: i64,
}

/// Room for one `SCM_TIMESTAMPNS_NEW` control message (`CMSG_SPACE(16)` is
/// 28 bytes on 32-bit and 32 bytes on 64-bit Linux), aligned for
/// `cmsghdr`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Control([u8; 64]);

/// One datagram that [`recv_batch`] took.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Message {
    /// The bytes written into its buffer.
    pub len: usize,
    /// The datagram was longer than its buffer (`MSG_TRUNC`).
    pub truncated: bool,
    /// The IPv4 source; `None` for any other address family.
    pub from: Option<SocketAddrV4>,
    /// The kernel receive timestamp on `CLOCK_REALTIME`, as the time since
    /// the Unix epoch; `None` when the socket gave none.
    pub stamp: Option<Duration>,
}

/// Asks the kernel to stamp each received datagram of `socket` on
/// `CLOCK_REALTIME` with nanoseconds (`SO_TIMESTAMPNS_NEW`). The stamp is
/// taken when the datagram enters the stack, before the socket queue.
///
/// # Errors
///
/// The OS error, or [`io::ErrorKind::Unsupported`] on an architecture with
/// another socket option ABI.
pub fn enable_timestamps(socket: &impl AsRawFd) -> io::Result<()> {
    set_option(
        socket,
        SO_TIMESTAMPNS_NEW.ok_or(io::ErrorKind::Unsupported)?,
        1,
    )
}

/// Sets the receive buffer of `socket` to at least `bytes` and returns the
/// size that the kernel reports back (Linux doubles the request for its
/// bookkeeping). When `net.core.rmem_max` caps the request, it tries
/// `SO_RCVBUFFORCE`, which a process with `CAP_NET_ADMIN` may use; a
/// refusal leaves the capped size.
///
/// # Errors
///
/// The OS error of `SO_RCVBUF` or of the readback.
pub fn set_receive_buffer(socket: &impl AsRawFd, bytes: usize) -> io::Result<usize> {
    let request = c_int::try_from(bytes).map_err(io::Error::other)?;
    set_option(socket, libc::SO_RCVBUF, request)?;
    let mut size = receive_buffer(socket)?;
    if size < bytes && set_option(socket, libc::SO_RCVBUFFORCE, request).is_ok() {
        size = receive_buffer(socket)?;
    }
    Ok(size)
}

/// The receive buffer size of `socket` as the kernel reports it.
///
/// # Errors
///
/// The OS error.
pub fn receive_buffer(socket: &impl AsRawFd) -> io::Result<usize> {
    let mut value: c_int = 0;
    let mut len = libc::socklen_t::try_from(size_of_val(&value)).map_err(io::Error::other)?;
    // SAFETY: an open socket that the caller keeps open for the call, and
    // an out value on the stack with its exact size.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    usize::try_from(value).map_err(io::Error::other)
}

fn set_option(socket: &impl AsRawFd, name: c_int, value: c_int) -> io::Result<()> {
    let len = libc::socklen_t::try_from(size_of_val(&value)).map_err(io::Error::other)?;
    // SAFETY: an open socket that the caller keeps open for the call, and a
    // `c_int` on the stack passed with its exact size.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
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

/// Takes up to [`BATCH`] queued datagrams of `socket` in one `recvmmsg`
/// call that never waits (`MSG_DONTWAIT`): one datagram into each buffer
/// that `buffers` yields, in queue order. Describes datagram `i` in
/// `messages[i]` and returns how many it took; 0 when none waits or
/// `buffers` is empty. An empty buffer takes a datagram and discards its
/// bytes.
///
/// # Errors
///
/// The OS error. `ECONNREFUSED` reports an earlier send's ICMP error and
/// consumes it; the next call reads on.
pub fn recv_batch<'a>(
    socket: &impl AsRawFd,
    buffers: impl IntoIterator<Item = &'a mut [u8]>,
    messages: &mut [Message; BATCH],
) -> io::Result<usize> {
    // Plain C structs for which all zero bytes are valid (null pointers,
    // zero lengths).
    // SAFETY: see above; these are `mmsghdr`, `iovec` and `sockaddr_in`.
    let mut headers: [libc::mmsghdr; BATCH] = unsafe { MaybeUninit::zeroed().assume_init() };
    // SAFETY: as above.
    let mut vectors: [libc::iovec; BATCH] = unsafe { MaybeUninit::zeroed().assume_init() };
    // SAFETY: as above.
    let mut names: [libc::sockaddr_in; BATCH] = unsafe { MaybeUninit::zeroed().assume_init() };
    let mut controls = [Control([0; 64]); BATCH];
    let name_len = libc::socklen_t::try_from(size_of::<libc::sockaddr_in>()).unwrap_or(0);
    let mut count = 0;
    for (buffer, ((header, vector), (name, control))) in buffers.into_iter().zip(
        headers
            .iter_mut()
            .zip(&mut vectors)
            .zip(names.iter_mut().zip(&mut controls)),
    ) {
        vector.iov_base = buffer.as_mut_ptr().cast();
        vector.iov_len = buffer.len();
        header.msg_hdr.msg_name = (&raw mut *name).cast();
        header.msg_hdr.msg_namelen = name_len;
        header.msg_hdr.msg_iov = &raw mut *vector;
        header.msg_hdr.msg_iovlen = 1;
        header.msg_hdr.msg_control = (&raw mut control.0).cast();
        header.msg_hdr.msg_controllen = size_of::<Control>();
        count += 1;
    }
    if count == 0 {
        return Ok(0);
    }
    let vlen = libc::c_uint::try_from(count).map_err(io::Error::other)?;
    let taken = loop {
        // SAFETY: `headers[..count]` point at buffers, names and control
        // space that live until this function returns, with their sizes;
        // the borrowed buffers outlive the call. The descriptor is an open
        // socket that the caller keeps open. No timeout pointer is passed.
        let result = unsafe {
            libc::recvmmsg(
                socket.as_raw_fd(),
                headers.as_mut_ptr(),
                vlen,
                libc::MSG_DONTWAIT,
                std::ptr::null_mut(),
            )
        };
        if let Ok(taken) = usize::try_from(result) {
            break taken;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(0),
            _ => return Err(error),
        }
    };
    for (index, (header, message)) in headers.iter().zip(messages.iter_mut()).enumerate() {
        if index >= taken {
            break;
        }
        let hdr = &header.msg_hdr;
        let name = &names[index];
        let from = (hdr.msg_namelen >= name_len
            && name.sin_family == libc::sa_family_t::try_from(libc::AF_INET).unwrap_or(0))
        .then(|| {
            SocketAddrV4::new(
                Ipv4Addr::from(u32::from_be(name.sin_addr.s_addr)),
                u16::from_be(name.sin_port),
            )
        });
        *message = Message {
            len: usize::try_from(header.msg_len).unwrap_or(0),
            truncated: hdr.msg_flags & libc::MSG_TRUNC != 0,
            from,
            stamp: timestamp(hdr),
        };
    }
    Ok(taken)
}

/// Datagrams that one [`send_segments`] call can carry: the kernel's lowest
/// `UDP_MAX_SEGMENTS`.
pub const MAX_SEGMENTS: usize = 64;

/// Whether this kernel has UDP segmentation (`UDP_SEGMENT`, Linux 4.18).
pub fn has_segments(socket: &impl AsRawFd) -> bool {
    let mut value: c_int = 0;
    let Ok(mut len) = libc::socklen_t::try_from(size_of_val(&value)) else {
        return false;
    };
    // SAFETY: an open socket that the caller keeps open for the call, and
    // an out value on the stack with its exact size.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_UDP,
            libc::UDP_SEGMENT,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    result == 0
}

/// Sends `bytes` to `to` as consecutive UDP datagrams of `segment` bytes,
/// the last one shorter when `segment` does not divide the length
/// (`UDP_SEGMENT`). The kernel routes and queues them as one packet and
/// splits it at the network interface, so each one is a datagram of its own
/// on the wire, with the same UDP payload as from its own send. Never waits
/// (`MSG_DONTWAIT`).
///
/// # Errors
///
/// The OS error; then no datagram was sent. Also for more than
/// [`MAX_SEGMENTS`] datagrams on some kernels, a segment above the path MTU,
/// and a network interface that cannot segment.
pub fn send_segments(
    socket: &impl AsRawFd,
    to: SocketAddrV4,
    bytes: &[u8],
    segment: u16,
) -> io::Result<()> {
    // SAFETY: a plain C struct for which all zero bytes are valid.
    let mut name: libc::sockaddr_in = unsafe { MaybeUninit::zeroed().assume_init() };
    name.sin_family = libc::sa_family_t::try_from(libc::AF_INET).map_err(io::Error::other)?;
    name.sin_port = to.port().to_be();
    name.sin_addr.s_addr = u32::from(*to.ip()).to_be();
    let mut vector = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let mut control = Control([0; 64]);
    // SAFETY: as for `name`; null pointers and zero lengths.
    let mut header: libc::msghdr = unsafe { MaybeUninit::zeroed().assume_init() };
    header.msg_name = (&raw mut name).cast();
    header.msg_namelen = libc::socklen_t::try_from(size_of_val(&name)).map_err(io::Error::other)?;
    header.msg_iov = &raw mut vector;
    header.msg_iovlen = 1;
    header.msg_control = (&raw mut control.0).cast();
    // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are arithmetic only.
    let (space, len) = unsafe { (libc::CMSG_SPACE(2), libc::CMSG_LEN(2)) };
    header.msg_controllen = space as _;
    // SAFETY: the control space holds one aligned header with a two-byte
    // payload (`CMSG_SPACE(2)` is at most 24 bytes), so `CMSG_FIRSTHDR` is
    // not null and the header and the payload lie inside it.
    unsafe {
        let message = libc::CMSG_FIRSTHDR(&raw const header);
        (*message).cmsg_level = libc::SOL_UDP;
        (*message).cmsg_type = libc::UDP_SEGMENT;
        (*message).cmsg_len = len as _;
        libc::CMSG_DATA(message)
            .cast::<u16>()
            .write_unaligned(segment);
    }
    loop {
        // SAFETY: `header` points at the address, the vector, the borrowed
        // bytes (which the call only reads) and the control space, which
        // all live until this function returns, with their sizes. The
        // descriptor is an open socket that the caller keeps open.
        let sent = unsafe {
            libc::sendmsg(
                socket.as_raw_fd(),
                &raw const header,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if sent >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The `SCM_TIMESTAMPNS_NEW` stamp in the control messages of `header`.
fn timestamp(header: &libc::msghdr) -> Option<Duration> {
    if header.msg_flags & libc::MSG_CTRUNC != 0 {
        return None;
    }
    let payload = u32::try_from(size_of::<KernelTimespec>()).ok()?;
    // SAFETY: `header` was filled by `recvmmsg`; its control pointer and
    // length describe control space that is still alive. The CMSG macros
    // only walk inside that space.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(header) };
    while !cmsg.is_null() {
        // SAFETY: a non-null header inside the control space.
        let current = unsafe { &*cmsg };
        // SAFETY: `CMSG_LEN` is arithmetic only.
        let needed = unsafe { libc::CMSG_LEN(payload) };
        if current.cmsg_level == libc::SOL_SOCKET
            && Some(current.cmsg_type) == SO_TIMESTAMPNS_NEW
            && usize::try_from(needed).is_ok_and(|needed| current.cmsg_len >= needed)
        {
            // SAFETY: the message holds a `__kernel_timespec` payload (its
            // length was checked), which may be unaligned.
            let stamp = unsafe {
                libc::CMSG_DATA(cmsg)
                    .cast::<KernelTimespec>()
                    .read_unaligned()
            };
            return Some(Duration::new(
                u64::try_from(stamp.sec).ok()?,
                u32::try_from(stamp.nsec)
                    .ok()
                    .filter(|&n| n < 1_000_000_000)?,
            ));
        }
        // SAFETY: as for `CMSG_FIRSTHDR`.
        cmsg = unsafe { libc::CMSG_NXTHDR(header, cmsg) };
    }
    None
}

/// Waits up to `timeout` until `socket` has a datagram to read. True when
/// it has one; false on timeout or a signal.
///
/// # Errors
///
/// The OS error of `poll`.
pub fn wait_readable(socket: &impl AsRawFd, timeout: Duration) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: one initialized `pollfd` on the stack, live for the call.
    let ready = unsafe { libc::poll(&raw mut fd, 1, millis) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        };
    }
    Ok(ready > 0)
}

/// `CLOCK_MONOTONIC` in nanoseconds: the clock of [`std::time::Instant`]
/// on Linux.
pub fn monotonic_nanos() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: an out value on the stack of the type the call writes.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    u64::try_from(now.tv_sec)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::try_from(now.tv_nsec).unwrap_or(0))
}

/// Sleeps until `CLOCK_MONOTONIC` reads `nanos` (`TIMER_ABSTIME`), so a
/// late wake does not move the next one. Returns at once for a past time.
pub fn sleep_until_monotonic(nanos: u64) {
    let Ok(tv_sec) = libc::time_t::try_from(nanos / 1_000_000_000) else {
        return;
    };
    let deadline = libc::timespec {
        tv_sec,
        // Below 10⁹, so it fits every `c_long`.
        tv_nsec: libc::c_long::try_from(nanos % 1_000_000_000).unwrap_or(0),
    };
    // SAFETY: a deadline on the stack; no remaining-time out pointer.
    while unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &raw const deadline,
            std::ptr::null_mut::<libc::timespec>(),
        )
    } == libc::EINTR
    {}
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;
    use std::time::SystemTime;

    use super::*;

    fn pair() -> (UdpSocket, UdpSocket) {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sender.connect(receiver.local_addr().unwrap()).unwrap();
        (receiver, sender)
    }

    /// Batches keep queue order, report each source and length, carry a
    /// REALTIME kernel stamp taken before the call, flag truncation, and
    /// an empty queue returns 0 without waiting.
    #[test]
    fn batches_keep_order_lengths_sources_and_stamps() {
        let (receiver, sender) = pair();
        enable_timestamps(&receiver).unwrap();
        let mut messages = [Message::default(); BATCH];
        let mut buffers = vec![[0_u8; 64]; BATCH];
        assert_eq!(
            recv_batch(
                &receiver,
                buffers.iter_mut().map(|b| &mut b[..]),
                &mut messages
            )
            .unwrap(),
            0
        );
        let sent = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        for index in 0..20_u8 {
            let len = if index == 3 {
                100
            } else {
                usize::from(index) + 1
            };
            sender.send(&vec![index; len]).unwrap();
        }
        let taken = recv_batch(
            &receiver,
            buffers.iter_mut().map(|b| &mut b[..]),
            &mut messages,
        )
        .unwrap();
        let after = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(taken, BATCH);
        let source = match sender.local_addr().unwrap() {
            std::net::SocketAddr::V4(source) => source,
            std::net::SocketAddr::V6(_) => unreachable!(),
        };
        for (index, (message, buffer)) in messages.iter().zip(&buffers).enumerate() {
            let index_u8 = u8::try_from(index).unwrap();
            assert_eq!(message.from, Some(source));
            assert_eq!(message.truncated, index == 3);
            let len = if index == 3 { 64 } else { index + 1 };
            assert_eq!(message.len, len);
            assert!(buffer[..len].iter().all(|&byte| byte == index_u8));
            let stamp = message.stamp.expect("a kernel stamp");
            // Not monotonic in queue order: the stamp is taken per CPU
            // before the datagram reaches the queue.
            assert!(stamp + Duration::from_millis(50) >= sent && stamp <= after);
        }
        // Empty buffers discard; the rest of the queue follows in order.
        let taken = recv_batch(&receiver, [&mut [][..], &mut [][..]], &mut messages).unwrap();
        assert_eq!(taken, 2);
        assert!(messages[..2].iter().all(|m| m.len == 0 && m.truncated));
        let taken = recv_batch(
            &receiver,
            buffers.iter_mut().map(|b| &mut b[..]),
            &mut messages,
        )
        .unwrap();
        assert_eq!(taken, 2);
        assert_eq!(buffers[0][0], 18);
        assert_eq!(buffers[1][0], 19);
        // Without the option the kernel attaches no stamp.
        let (plain, sender) = pair();
        sender.send(&[1]).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            recv_batch(
                &plain,
                buffers.iter_mut().map(|b| &mut b[..]),
                &mut messages
            )
            .unwrap(),
            1
        );
        assert_eq!(messages[0].stamp, None);
    }

    /// The readback is the kernel's doubled size, at least the request
    /// unless `rmem_max` caps it for an unprivileged process.
    #[test]
    fn receive_buffer_reads_back() {
        let (receiver, _) = pair();
        let bytes = 512 * 1024;
        let size = set_receive_buffer(&receiver, bytes).unwrap();
        assert_eq!(size, receive_buffer(&receiver).unwrap());
        let rmem_max: usize = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(size >= bytes.min(2 * rmem_max), "{size} for {bytes}");
    }

    #[test]
    fn absolute_sleep_reaches_the_deadline() {
        let start = monotonic_nanos();
        sleep_until_monotonic(start + 2_000_000);
        assert!(monotonic_nanos() >= start + 2_000_000);
        // A past deadline returns at once.
        sleep_until_monotonic(start);
    }
}
