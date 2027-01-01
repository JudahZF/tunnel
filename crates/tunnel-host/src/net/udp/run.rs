//! Runs of datagrams to one address, sent with one system call.
//!
//! Most of the cost of a send is the kernel's walk from the socket to the
//! network interface, not the system call: `sendmmsg` saves almost nothing.
//! With `UDP_SEGMENT` a run makes that walk once, and the interface (or the
//! kernel just above it) cuts it into its datagrams.

use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};

use socket2::SockRef;
use tunnel_os::batch::{MAX_SEGMENTS, has_segments, send_segments};

use super::MSG_DONTWAIT;
use crate::net::MAX_DATAGRAM;

/// Room for the held bytes: one IPv4 packet holds the whole run, headers
/// included, until it is cut.
const RUN_BYTES: usize = 44 * MAX_DATAGRAM;
const _: () = assert!(RUN_BYTES + 28 <= u16::MAX as usize);

/// The datagrams that one media socket holds: consecutive, to one address,
/// and all of one length except the last, which may be shorter.
#[derive(Debug)]
pub(super) struct Run {
    bytes: Box<[u8]>,
    held: usize,
    count: usize,
    /// The length of the first datagram.
    segment: usize,
    to: SocketAddrV4,
    /// The interface takes segments; cleared at its first refusal.
    segments: bool,
    /// Datagrams that the OS refused since the last [`Self::take_refused`].
    refused: u64,
}

impl Run {
    /// An empty run for `socket`; `None` when the kernel cannot segment.
    /// Allocates, and touches every page ([PROF-36]).
    pub(super) fn new(socket: &UdpSocket) -> Option<Self> {
        has_segments(socket).then(|| Self {
            bytes: vec![1; RUN_BYTES].into_boxed_slice(),
            held: 0,
            count: 0,
            segment: 0,
            to: SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, 0),
            segments: true,
            refused: 0,
        })
    }

    /// Holds one datagram, of at most [`MAX_DATAGRAM`] bytes. Sends the held
    /// ones first when it does not continue their run.
    pub(super) fn push(&mut self, socket: &UdpSocket, to: SocketAddrV4, datagram: &[u8]) {
        let continues = self.segments
            && self.to == to
            && self.count < MAX_SEGMENTS
            // Every held datagram has the full length, and this one at most.
            && self.held == self.count * self.segment
            && (1..=self.segment).contains(&datagram.len())
            && self.held + datagram.len() <= self.bytes.len();
        if !continues {
            self.send(socket);
            self.segment = datagram.len();
            self.to = to;
        }
        self.bytes[self.held..self.held + datagram.len()].copy_from_slice(datagram);
        self.held += datagram.len();
        self.count += 1;
    }

    /// Sends the held datagrams.
    pub(super) fn send(&mut self, socket: &UdpSocket) {
        let bytes = &self.bytes[..self.held];
        let count = std::mem::take(&mut self.count);
        self.held = 0;
        if count > 1 && self.segments {
            let sent = u16::try_from(self.segment)
                .map_err(io::Error::other)
                .and_then(|segment| send_segments(socket, self.to, bytes, segment));
            match sent {
                Ok(()) => return,
                // A full send buffer refuses the next sends too.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.refused += count as u64;
                    return;
                }
                // An interface without checksum offload, or a path MTU below
                // the segment: from now on each datagram has its own send.
                // Any other error (no route) is the datagrams' own.
                Err(_) => {}
            }
        }
        let to = SocketAddr::V4(self.to).into();
        let mut refused = 0;
        let mut rest = bytes;
        for _ in 0..count {
            let (datagram, after) = rest.split_at(self.segment.min(rest.len()));
            rest = after;
            let sent = SockRef::from(socket).send_to_with_flags(datagram, &to, MSG_DONTWAIT);
            refused += u64::from(sent.is_err());
        }
        if count > 1 && refused == 0 {
            self.segments = false;
        }
        self.refused += refused;
    }

    /// The datagrams that the OS refused since the last call.
    pub(super) fn take_refused(&mut self) -> u64 {
        std::mem::take(&mut self.refused)
    }
}
