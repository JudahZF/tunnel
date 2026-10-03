//! The network abstraction. The two implementations are in the submodules
//! [`udp`] and [`sim`].
//!
//! A [`Net`] is one driver's view of one host's network: the sockets that
//! the driver bound, on the host's path A and path B interfaces and its
//! loopback interface. It is the I/O handle of [`crate::driver::Driver::poll`].
//!
//! - [`udp::UdpNet`]: real UDP sockets (socket2). Each socket has a reader
//!   thread that blocks in `recv` and takes the software receive timestamp
//!   at once ([PROF-13], [PROF-34]). `recv` takes a datagram from that
//!   thread's lock-free ring, so it never blocks and never makes a system
//!   call.
//! - [`sim::SimNet`]: the in-process simulated network of the simulation,
//!   with many virtual hosts and addresses, and per-link latency, jitter,
//!   loss, duplication, reordering and path-down impairments.

pub mod sim;
pub mod udp;

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;

use tunnel_types::{Dscp, Instant, Interface, Path};

/// The largest UDP payload that a [`Net`] returns: the IPv4 MTU of 1500
/// bytes less the IPv4 and UDP headers. A longer datagram is dropped.
pub const MAX_DATAGRAM: usize = 1472;

/// A socket of one [`Net`]. It is valid only for the net that bound it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SocketId(pub u32);

impl fmt::Display for SocketId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "socket {}", self.0)
    }
}

/// The interfaces of a host, per path ([AB-01]). Path A always exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Interfaces {
    /// The path A interface.
    pub a: Interface,
    /// The path B interface, on an A/B device.
    pub b: Option<Interface>,
}

impl Interfaces {
    /// The interface of `path`.
    pub const fn get(&self, path: Path) -> Option<Interface> {
        match path {
            Path::A => Some(self.a),
            Path::B => self.b,
        }
    }
}

/// Where a socket is bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BindAt {
    /// The interface address of a path.
    Path(Path),
    /// 127.0.0.1: the control socket that takes `CreateSystem` ([CTL-01]),
    /// and a client that sends it.
    Loopback,
}

/// How to bind a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BindSpec {
    /// The address.
    pub at: BindAt,
    /// The UDP port; 0 picks a free port (clients, [CTL-03]).
    pub port: u16,
    /// The DSCP of every datagram that the socket sends: `IP_TOS` = DSCP × 4
    /// ([WIRE-04], [CTL-02], [PROD-02], [PROF-33]).
    pub dscp: Dscp,
    /// The TTL of multicast datagrams (`system-config` key 6 for PTP).
    /// Unicast datagrams use TTL 64 (02 section 4).
    pub multicast_ttl: NonZeroU8,
    /// Set the IPv4 Don't Fragment bit ([WIRE-01]).
    pub dont_fragment: bool,
    /// Wake the driver when a datagram arrives. The network thread binds its
    /// media sockets with `false`: it reads them at each cycle start
    /// ([PROF-38] step 2), so arrivals must not wake it.
    pub wake: bool,
    /// The receive timestamps of this socket must be precise: media
    /// arrival margins ([TIME-44]) and PTP event messages ([PROF-13]).
    /// [`udp::UdpNet`] runs the reader of such a socket at raised priority,
    /// below the network thread; the readers of other sockets run at normal
    /// priority, so a flood of control, product or PTP general datagrams
    /// cannot hold back the cycle ([PROF-37]).
    pub precise: bool,
}

/// The multicast groups of one socket, changed from a thread other than
/// the one that owns its [`Net`] ([`Net::memberships`]).
pub trait Memberships: Send + fmt::Debug {
    /// Joins `group` on the socket's interface ([WIRE-21]). Joining a group
    /// that is joined does nothing.
    ///
    /// # Errors
    ///
    /// The OS error, or an error when the handle has `groups` groups
    /// already or the net's thread has not taken the earlier changes.
    fn join(&mut self, group: Ipv4Addr) -> Result<(), NetError>;

    /// Leaves `group` at once. Leaving a group that is not joined does
    /// nothing.
    ///
    /// # Errors
    ///
    /// The OS error.
    fn leave(&mut self, group: Ipv4Addr) -> Result<(), NetError>;
}

/// One datagram that [`Net::recv`] wrote into the caller's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    /// The datagram length in bytes.
    pub len: usize,
    /// The source address.
    pub from: SocketAddrV4,
    /// The receive timestamp on the host's monotonic clock: the software
    /// timestamp of [PROF-13] and [TIME-42] before conversion to PTP time.
    pub at: Instant,
    /// The path of the interface that received it ([AB-11]); `None` on
    /// loopback.
    pub path: Option<Path>,
    /// The DSCP of the IPv4 header, when the platform reads it (08 PF-6).
    pub dscp: Option<Dscp>,
}

/// A network error.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    /// A socket cannot be bound. The device must not start, and must report
    /// the port and the reason ([PROF-29]).
    #[error("cannot bind {at}: {source}")]
    Bind {
        /// The address and port.
        at: SocketAddrV4,
        /// Why.
        source: io::Error,
    },
    /// The host has no interface for this path.
    #[error("no interface for path {0:?}")]
    NoInterface(Path),
    /// The socket is not bound on this net.
    #[error("{0} is not bound on this net")]
    UnknownSocket(SocketId),
    /// The datagram is longer than [`MAX_DATAGRAM`].
    #[error("datagram of {0} bytes is too long")]
    TooLong(usize),
    /// Any other I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// One driver's view of one host's network.
///
/// Every method returns at once: none blocks. A send that the OS refuses
/// (for example no route) is an error for that datagram only; drivers count
/// it and go on.
pub trait Net {
    /// The host's interfaces.
    fn interfaces(&self) -> Interfaces;

    /// True while the link of `path` is up ([AB-15], [AB-19]). The PTP
    /// driver reports changes to the clock state machine.
    fn link_up(&self, path: Path) -> bool;

    /// Binds a UDP socket.
    ///
    /// # Errors
    ///
    /// [`NetError::Bind`] when the address and port cannot be bound, and
    /// [`NetError::NoInterface`] for a path that the host does not have.
    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError>;

    /// The bound address of a socket: its port when it was bound with
    /// port 0.
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`].
    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError>;

    /// Closes a socket. Its queued datagrams are lost.
    fn close(&mut self, socket: SocketId);

    /// Sends one datagram. Returns the software transmit timestamp: the
    /// host's monotonic time just after the datagram left the socket
    /// ([PROF-34], two-step Sync and `Delay_Req` t3).
    ///
    /// # Errors
    ///
    /// [`NetError::TooLong`], [`NetError::UnknownSocket`], or the OS error.
    fn send(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<Instant, NetError>;

    /// Takes the next queued datagram of a socket into `buf`, or gives
    /// `None` when none waits. `buf` must hold [`MAX_DATAGRAM`] bytes.
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error of the reader.
    fn recv(&mut self, socket: SocketId, buf: &mut [u8]) -> Result<Option<Received>, NetError> {
        self.recv_until(socket, buf, Instant::MAX)
    }

    /// As [`Net::recv`], but only a datagram that arrived at or before
    /// `until`; later ones stay queued. The network thread reads with the
    /// start of the cycle as `until`, so a cycle that runs late to catch up
    /// takes only the datagrams that were there when it was due ([PROF-38]
    /// step 2), and a datagram never reaches the receiver before the
    /// samples that it would overwrite are presented.
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error of the reader.
    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError>;

    /// Joins a multicast group on the socket's interface ([TIME-12],
    /// [WIRE-21]).
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error.
    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError>;

    /// Leaves a multicast group.
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error.
    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError>;

    /// A handle that joins and leaves multicast groups of `socket` from
    /// another thread, for up to `groups` groups at a time. Call it before
    /// the driver runs. The thread of this net then sees each change at its
    /// next [`Net::recv`] of the socket, with no system call, lock or
    /// allocation: the work of a join (a group socket, its reader, IGMP)
    /// stays on the handle's thread ([PROF-36]).
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error.
    fn memberships(
        &mut self,
        socket: SocketId,
        groups: usize,
    ) -> Result<Box<dyn Memberships>, NetError>;

    /// Changes the DSCP of a socket: a new `system-config` takes effect at
    /// its commit time ([NET-04]).
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error.
    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError>;

    /// Changes the multicast TTL of a socket (`system-config` key 6).
    ///
    /// # Errors
    ///
    /// [`NetError::UnknownSocket`], or the OS error.
    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError>;
}
