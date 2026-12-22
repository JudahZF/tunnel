//! The network abstraction. The two implementations are in the submodules
//! [`udp`] and [`sim`].
//!
//! A [`Net`] is one driver's view of one host's network: the sockets that
//! the driver bound, on the host's path A and path B interfaces and its
//! loopback interface. It is the I/O handle of [`crate::driver::Driver::poll`].
//!
//! - [`udp::UdpNet`]: real UDP sockets (socket2). Each socket has a reader
//!   thread that blocks in `recv` and takes the software receive timestamp
//!   at once ([PROF-13], [PROF-34]), or, for a socket bound with a
//!   [`BatchSpec`], drains the socket on a fixed grid with kernel
//!   timestamps. `recv` takes a datagram from that thread's lock-free ring,
//!   so it never blocks and never makes a system call.
//! - [`sim::SimNet`]: the in-process simulated network of the simulation,
//!   with many virtual hosts and addresses, and per-link latency, jitter,
//!   loss, duplication, reordering and path-down impairments.

pub mod sim;
pub mod udp;

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tunnel_types::{Dscp, Instant, Interface, Path};

use crate::clock::Clock;
use crate::ptp_clock::{ClockMapping, PtpClock};

/// The largest UDP payload that a [`Net`] returns: the IPv4 MTU of 1500
/// bytes less the IPv4 and UDP headers. A longer datagram is dropped.
pub const MAX_DATAGRAM: usize = 1472;

/// Reads of the PTP mapping around one receive timestamp before the reader
/// gives up: each retry needs a new publication between two reads that are
/// a clock read apart, and the PTP driver publishes a few times a second.
const CAPTURE_TRIES: usize = 4;

/// The receive timestamp and the PTP mapping that was current at it
/// ([`Received::mapping`]). The mapping is read before and after the clock;
/// only a mapping that both reads saw is returned, so it was the published
/// one at the timestamp. `None` after [`CAPTURE_TRIES`] races.
fn capture(clock: &dyn Clock, ptp: Option<&PtpClock>) -> (Instant, Option<ClockMapping>) {
    let Some(ptp) = ptp else {
        return (clock.now(), None);
    };
    let mut before = ptp.mapping();
    let mut at = clock.now();
    for _ in 0..CAPTURE_TRIES {
        let after = ptp.mapping();
        if after == before {
            return (at, Some(after));
        }
        before = after;
        at = clock.now();
    }
    (at, None)
}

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
    /// Drain the socket in batches on a fixed grid instead of one blocking
    /// read per datagram, with kernel receive timestamps, and publish how
    /// far it has drained ([`Net::drained_until`]). With `wake`, the reader
    /// wakes the driver once per drain, after it publishes. `None` keeps
    /// the per-datagram reader. Only [`udp::UdpNet`] on Linux batches;
    /// elsewhere the socket reads as with `None`.
    pub batch: Option<BatchSpec>,
}

/// The grid of a batched reader ([`BindSpec::batch`]).
///
/// The reader wakes at every multiple of `period` on the host clock
/// (absolute, from [`Instant::ZERO`]; a late wake skips to the next one),
/// takes every queued datagram of its socket and of its group sockets
/// without waiting, and then publishes the drain start less `guard` as the
/// socket's drain watermark. `guard` covers the time from the kernel's
/// receive timestamp to the datagram's arrival in the socket queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BatchSpec {
    /// The drain period.
    pub period: Duration,
    /// How far the watermark trails the drain start.
    pub guard: Duration,
}

impl BatchSpec {
    /// A 1 ms grid with a 200 µs guard.
    pub const DEFAULT: Self = Self {
        period: Duration::from_millis(1),
        guard: Duration::from_micros(200),
    };
}

impl Default for BatchSpec {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The drain watermark of one batched reader thread: host [`Instant`]
/// nanoseconds, 0 before its first drain. After each drain the reader
/// pushes the drained datagrams, stores the drain start less the guard
/// here (`Release`), and then wakes its driver. Every datagram of the
/// reader's socket that was stamped at or before the watermark is in the
/// ring by then. [`Net::drained_until`] gives the minimum over the readers
/// of a socket.
#[derive(Clone, Debug, Default)]
pub struct DrainWatermark(Arc<AtomicU64>);

impl DrainWatermark {
    /// The watermark: [`Instant::ZERO`] before the first drain.
    pub fn get(&self) -> Instant {
        Instant::from_nanos(self.0.load(Ordering::Acquire))
    }

    /// Publishes a drain. It never goes back.
    pub(crate) fn publish(&self, until: Instant) {
        self.0.fetch_max(until.as_nanos(), Ordering::Release);
    }
}

/// The counters of the reader threads of one socket and its group sockets
/// ([`Net::reader_stats`]). Every counted datagram is lost or relabelled,
/// so each counter other than `drains`, `wide_offsets` and `clamped` must
/// stay 0 in a clean run.
///
/// The `max_*` fields are peaks of the batched readers, not counters: each
/// read of the stats takes them, so they cover the time since the previous
/// read of the same stats (per socket, or per process for
/// [`udp::reader_diagnostics`]). They show where a delivery hole was:
/// before the kernel's receive stamp (`max_stamp_gap_ns`) or in the reader
/// (`max_wake_late_ns`, `max_drain_ns`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReaderStats {
    /// Drains of the batched readers.
    pub drains: u64,
    /// Grid ticks that the batched readers woke too late for and skipped.
    pub missed_ticks: u64,
    /// Datagrams dropped because the reader's ring was full.
    pub ring_full: u64,
    /// Datagrams stamped with the drain start instead of their kernel
    /// timestamp: the stamp was missing, `CLOCK_REALTIME` jumped against
    /// the host clock around the drain, or the reader had no offset sample
    /// yet.
    pub stamp_fallback: u64,
    /// Datagrams dropped because the PTP mapping's `steps` changed across
    /// their drain, so their stamps could pair with the wrong mapping.
    pub stale_steps: u64,
    /// Datagrams longer than [`MAX_DATAGRAM`], dropped by a batched reader.
    pub too_long: u64,
    /// Receive calls that failed with an error other than a timeout, an
    /// interrupt or a per-datagram error. A batched drain that fails
    /// publishes no watermark.
    pub recv_errors: u64,
    /// `CLOCK_REALTIME` − host clock samples for which every bracket of
    /// host clock reads was too wide (an interrupt between the reads): the
    /// batched reader kept its last narrow sample. No datagram is lost or
    /// relabelled by it.
    pub wide_offsets: u64,
    /// Datagrams of the batched readers whose converted kernel stamp was
    /// later than the host clock read after the `recvmmsg` that took them,
    /// so the reader cut it to that read: a conversion error, by at most
    /// [`Self::max_clamp_ns`]. Relabelled, not lost.
    pub clamped: u64,
    /// The longest drain: from its start to the host clock read after its
    /// last batch, in ns. Peak since the last read.
    pub max_drain_ns: u64,
    /// The latest wake of a batched reader after its grid tick, in ns; a
    /// wake later than a period also counts `missed_ticks`. Peak since the
    /// last read.
    pub max_wake_late_ns: u64,
    /// The largest cut of a [`Self::clamped`] stamp, in ns. Peak since the
    /// last read.
    pub max_clamp_ns: u64,
    /// The largest gap between the kernel stamps of two datagrams that one
    /// batched reader read one after the other, in ns. Peak since the last
    /// read.
    pub max_stamp_gap_ns: u64,
    /// `CLOCK_MONOTONIC` in ns at the start of the last drain that woke too
    /// late for a grid tick ([`Self::missed_ticks`]); 0 before the first.
    pub last_missed_tick_ns: u64,
    /// The receive buffer of the socket as the OS reports it; 0 when the
    /// net did not set it.
    pub receive_buffer: usize,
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
    /// The PTP mapping that was current at `at`, captured with it by the
    /// receiver of a socket bound with [`Net::bind_with_mapping`]. It never
    /// changes while the datagram waits, so a later clock step or rate
    /// change does not relabel it. `None` for other sockets, and when the
    /// capture raced with publications too often.
    pub mapping: Option<ClockMapping>,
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

    /// As [`Net::bind`], and each datagram of the socket and of its
    /// multicast groups carries the mapping of `clock` that was current at
    /// its receive timestamp ([`Received::mapping`]). The receiver takes
    /// both together, where it takes the timestamp.
    ///
    /// # Errors
    ///
    /// As [`Net::bind`].
    fn bind_with_mapping(
        &mut self,
        spec: &BindSpec,
        clock: &PtpClock,
    ) -> Result<SocketId, NetError>;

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
    /// host's monotonic time just before the send call, so a preemption
    /// around the call makes it early, never late ([PROF-34], two-step
    /// Sync and `Delay_Req` t3).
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

    /// Sends one datagram as [`Net::send`] does, now or at the next
    /// [`Net::flush`] of the socket: a net may hold consecutive datagrams to
    /// one address and send the run with one system call. They leave in
    /// order, each as a datagram of its own with the same bytes. The caller
    /// flushes in the same cycle, after its last datagram. The default sends
    /// at once.
    ///
    /// # Errors
    ///
    /// As [`Net::send`]. The refusal of a held datagram counts at the
    /// [`Net::flush`].
    fn send_in_run(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<(), NetError> {
        self.send(socket, to, datagram).map(drop)
    }

    /// Sends what [`Net::send_in_run`] holds for a socket. Returns how many
    /// held datagrams the OS refused since the last flush.
    fn flush(&mut self, socket: SocketId) -> u64 {
        let _ = socket;
        0
    }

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

    /// As [`Self::recv_until`], but hands the datagram to `take`: lent
    /// from where the net holds it when it can, else copied into `buf`.
    /// False when no datagram arrived by `until`. The default copies.
    ///
    /// # Errors
    ///
    /// As [`Self::recv_until`].
    fn recv_until_with(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
        take: &mut dyn FnMut(&Received, &[u8]),
    ) -> Result<bool, NetError> {
        let Some(received) = self.recv_until(socket, buf, until)? else {
            return Ok(false);
        };
        take(&received, &buf[..received.len]);
        Ok(true)
    }

    /// For a socket with a batched reader ([`BindSpec::batch`]): every
    /// datagram of the socket and of its multicast groups that was stamped
    /// at or before the returned time can be read now. It is the minimum
    /// [`DrainWatermark`] over the socket's readers, [`Instant::ZERO`]
    /// before the first drain of any of them. `None` for a socket that does
    /// not batch, or that this net does not know: no limit.
    fn drained_until(&self, socket: SocketId) -> Option<Instant> {
        let _ = socket;
        None
    }

    /// The reader counters of a socket and its group sockets. `None` when
    /// this net keeps none.
    fn reader_stats(&self, socket: SocketId) -> Option<ReaderStats> {
        let _ = socket;
        None
    }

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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use tunnel_ptp::FrequencyAdjust;
    use tunnel_types::PtpTimestamp;

    use super::*;
    use crate::ptp_clock::PtpClockWriter;

    /// A host clock whose reads race with mapping publications: each of
    /// the first `races` reads publishes a new rate.
    struct Racing {
        writer: Mutex<PtpClockWriter>,
        races: AtomicU64,
        reads: AtomicU64,
    }

    impl Clock for Racing {
        fn now(&self) -> Instant {
            let read = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
            let now = Instant::from_nanos(read * 1_000);
            if self.races.load(Ordering::Relaxed) >= read {
                let mut writer = self.writer.lock().unwrap();
                writer.set_frequency(now, FrequencyAdjust(i64::try_from(read).unwrap()));
            }
            now
        }

        fn utc(&self) -> Duration {
            Duration::ZERO
        }
    }

    /// The receive timestamp gets the mapping that was published both
    /// before and after it was read; publications in between make the
    /// capture read again, a bounded number of times, and then give no
    /// mapping rather than a guessed one.
    #[test]
    fn capture_pairs_the_timestamp_with_the_mapping_current_at_it() {
        for races in 0..=CAPTURE_TRIES as u64 + 1 {
            let mut writer = PtpClockWriter::new();
            writer.set_time(Instant::ZERO, PtpTimestamp::new(1, 0).unwrap());
            let ptp = writer.reader();
            let clock = Racing {
                writer: Mutex::new(writer),
                races: AtomicU64::new(races),
                reads: AtomicU64::new(0),
            };
            let (at, mapping) = capture(&clock, Some(&ptp));
            if races < CAPTURE_TRIES as u64 {
                // The timestamp of the first read that no publication
                // followed, and the mapping published before it.
                assert_eq!(at, Instant::from_nanos((races + 1) * 1_000));
                let mapping = mapping.expect("a stable mapping");
                assert_eq!(mapping, ptp.mapping());
                assert_eq!(mapping.rate_ppt, i64::try_from(races).unwrap());
            } else {
                assert_eq!(mapping, None, "{races} races");
            }
        }
        let (at, mapping) = capture(&crate::clock::SystemClock::new(), None);
        assert_eq!(mapping, None);
        assert!(at < Instant::from_nanos(1_000_000_000));
    }
}
