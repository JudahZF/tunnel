//! Real UDP sockets.

mod links;
mod reader;
#[cfg(target_os = "linux")]
mod run;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::num::NonZeroU8;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tunnel_types::{Dscp, Instant, Path};

use self::links::Link;
pub use self::reader::reader_diagnostics;
use self::reader::{Counters, Options, Popped, Reader};
use super::{
    BatchSpec, BindAt, BindSpec, DrainWatermark, Interfaces, MAX_DATAGRAM, Memberships, Net,
    NetError, ReaderStats, Received, SocketId,
};
use crate::clock::Clock;
use crate::ptp_clock::PtpClock;

/// The TTL of unicast datagrams (02 section 4, [WIRE-05]).
const UNICAST_TTL: u32 = 64;

/// Ring slots of a socket that wakes its driver: the driver reads it soon.
const WAKE_SLOTS: usize = 256;

/// Ring slots of a socket that the network thread reads once per cycle
/// (media): room for a late cycle of every unicast flow.
const CYCLE_SLOTS: usize = 1_024;

/// Ring slots of a batched media socket. The media driver catches up at
/// most 64 cycles (8 ms at 96 kHz) after its drain wake; at 16 000
/// datagrams per second that is 128 datagrams. Each slot also holds
/// [`MAX_DATAGRAM`] bytes, so a larger ring would outgrow the board's L2
/// cache.
const BATCH_SLOTS: usize = 256;

/// Ring slots of a multicast group socket: one flow per group ([WIRE-18]).
const GROUP_SLOTS: usize = 128;

/// The receive buffer of a media socket. The kernel doubles it and charges
/// each datagram's buffer size (about 2.3 KB for a 1.5 KB datagram), so it
/// holds about 450 datagrams: 28 ms of 64 channels at 16 000 datagrams per
/// second, against 5 ms with the board's default `rmem_max`.
const MEDIA_RECEIVE_BUFFER: usize = 512 * 1024;

/// How long a link state reading stays fresh: reading it costs file I/O.
const LINK_REFRESH: Duration = Duration::from_millis(250);

/// `MSG_DONTWAIT`: this send does not wait, while the reader thread's
/// receive on the same socket still blocks. The value is fixed by the
/// kernel ABI; socket2 does not export it.
#[cfg(any(target_os = "linux", target_os = "android"))]
const MSG_DONTWAIT: i32 = 0x40;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
const MSG_DONTWAIT: i32 = 0x80;
/// No per-call flag on this system: a send waits only when the socket's
/// send buffer is full.
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
const MSG_DONTWAIT: i32 = 0;

/// One production driver's network: socket2 UDP sockets on the host's
/// interfaces.
///
/// Each socket has a reader thread that blocks in `recv`, reads the clock at
/// once for the software receive timestamp ([PROF-13], [PROF-34]), pushes
/// the datagram into a lock-free ring, and wakes the driver when the socket
/// was bound with `wake: true`. Only the readers of `precise` sockets run at
/// raised priority. Sockets set `IP_TOS` from the DSCP ([PROF-33]), the
/// multicast TTL, Don't Fragment when asked ([WIRE-01], through
/// `tunnel_os`), and no multicast loop.
///
/// - A media socket (bound with `wake: false` or with a batch spec) and its
///   group sockets get a [`MEDIA_RECEIVE_BUFFER`] receive buffer, with
///   `SO_RCVBUFFORCE` when `net.core.rmem_max` is lower and the process may.
/// - On Linux a socket bound with [`BindSpec::batch`] and each of its group
///   sockets have a batched reader that drains on the spec's grid with
///   kernel timestamps ([`Net::drained_until`]); elsewhere it reads as
///   without the spec.
/// - Sends use `MSG_DONTWAIT`, so they never block, and the OS computes
///   the UDP checksum ([WIRE-06]). Unicast TTL is 64. On Linux a media
///   socket sends consecutive datagrams of [`Net::send_in_run`] to one
///   address with one system call, when the interface can segment them.
/// - A socket bound to an interface address gets no multicast on Linux, so
///   a join opens a group socket bound to the group and port, joined on the
///   path's interface, with its own reader ([TIME-12], [WIRE-21]). On Linux
///   it takes only the groups that it joined (`IP_MULTICAST_ALL` off), so
///   path A and path B stay apart. [`Net::join`] does this on the net's
///   thread; [`Net::memberships`] does it on the handle's thread and hands
///   the reader over through a wait-free ring.
/// - The DSCP of received datagrams is not read (`dscp: None`): that needs
///   `IP_RECVTOS` control messages.
/// - A socket bound with [`Net::bind_with_mapping`] reads the PTP mapping
///   in its reader thread and in the reader of each of its groups, with the
///   receive timestamp.
/// - Link state comes from the OS on Linux (`/proc/net/route` and
///   `/sys/class/net`), read at most every 250 ms.
pub struct UdpNet {
    clock: Arc<dyn Clock>,
    interfaces: Interfaces,
    waker: Waker,
    sockets: BTreeMap<u32, Bound>,
    next: u32,
    links: RefCell<Links>,
}

impl fmt::Debug for UdpNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpNet")
            .field("interfaces", &self.interfaces)
            .field("sockets", &self.sockets)
            .finish_non_exhaustive()
    }
}

/// The link state of each path, and when it was read.
#[derive(Debug, Default)]
struct Links {
    read: Option<Instant>,
    paths: [Link; 2],
    up: [bool; 2],
}

/// One socket of the net: the bound socket and its group sockets.
#[derive(Debug)]
struct Bound {
    path: Option<Path>,
    /// The interface address (the multicast interface) and the port.
    local: SocketAddrV4,
    wake: bool,
    precise: bool,
    /// The clock whose mapping the readers capture with each timestamp.
    ptp: Option<PtpClock>,
    batch: Option<BatchSpec>,
    /// The counters of the main and group readers.
    counters: Arc<Counters>,
    main: Reader,
    /// The held datagrams of a media socket.
    #[cfg(target_os = "linux")]
    run: Option<run::Run>,
    /// The group sockets. A [`Net::memberships`] handle reserves room for
    /// its groups, so taking one over does not allocate.
    groups: Vec<(Ipv4Addr, Reader)>,
    /// This net's end of a [`Net::memberships`] handle.
    handed: Option<Handover>,
}

/// A change of the groups of a socket, from a [`UdpMemberships`].
#[derive(Debug)]
enum GroupChange {
    Join(Ipv4Addr, Reader),
    Leave(Ipv4Addr),
}

/// The net's end of the rings of a [`UdpMemberships`].
#[derive(Debug)]
struct Handover {
    changes: Consumer<GroupChange>,
    /// Readers of left groups, to be dropped on the handle's thread.
    returned: Producer<Reader>,
}

impl Bound {
    /// Takes the group changes of the memberships handle: no system call,
    /// no allocation ([PROF-36]).
    fn take_group_changes(&mut self) {
        let Some(handed) = &mut self.handed else {
            return;
        };
        while let Ok(change) = handed.changes.pop() {
            let returned = match change {
                GroupChange::Join(group, reader) if self.groups.len() < self.groups.capacity() => {
                    self.groups.push((group, reader));
                    None
                }
                GroupChange::Join(_, reader) => Some(reader),
                GroupChange::Leave(group) => self
                    .groups
                    .iter()
                    .position(|(joined, _)| *joined == group)
                    .map(|index| self.groups.swap_remove(index).1),
            };
            // A full ring frees the reader here: the handle has stopped
            // taking them back.
            if let Some(reader) = returned {
                let _ = handed.returned.push(reader);
            }
        }
    }
}

impl UdpNet {
    /// A network view on `interfaces` that stamps with `clock` and wakes
    /// `waker` (the driver's worker waker).
    pub fn new(clock: Arc<dyn Clock>, interfaces: Interfaces, waker: Waker) -> Self {
        Self {
            clock,
            interfaces,
            waker,
            sockets: BTreeMap::new(),
            next: 0,
            links: RefCell::default(),
        }
    }

    fn socket(&self, socket: SocketId) -> Result<&Bound, NetError> {
        self.sockets
            .get(&socket.0)
            .ok_or(NetError::UnknownSocket(socket))
    }

    fn socket_mut(&mut self, socket: SocketId) -> Result<&mut Bound, NetError> {
        self.sockets
            .get_mut(&socket.0)
            .ok_or(NetError::UnknownSocket(socket))
    }

    /// The reader of `socket` whose next datagram arrived by `until`, the
    /// main one before the groups', and the socket's path. Takes over the
    /// groups that [`Net::memberships`] joined.
    fn due_reader(
        &mut self,
        socket: SocketId,
        until: Instant,
    ) -> Result<(Option<Path>, Option<&mut Reader>), NetError> {
        let bound = self.socket_mut(socket)?;
        bound.take_group_changes();
        let due = |reader: &Reader| reader.next_arrival().is_some_and(|at| at <= until);
        let reader = if due(&bound.main) {
            Some(&mut bound.main)
        } else {
            bound
                .groups
                .iter_mut()
                .map(|(_, reader)| reader)
                .find(|reader| due(reader))
        };
        Ok((bound.path, reader))
    }

    fn bind_socket(&mut self, spec: BindSpec, ptp: Option<PtpClock>) -> Result<SocketId, NetError> {
        let (path, address) = match spec.at {
            BindAt::Path(path) => (
                Some(path),
                self.interfaces
                    .get(path)
                    .ok_or(NetError::NoInterface(path))?
                    .address,
            ),
            BindAt::Loopback => (None, Ipv4Addr::LOCALHOST),
        };
        let at = SocketAddrV4::new(address, spec.port);
        let bind_error = |source| NetError::Bind { at, source };
        let socket = open(spec, address).map_err(bind_error)?;
        socket.bind(&at.into()).map_err(bind_error)?;
        let local = socket
            .local_addr()
            .ok()
            .and_then(|local| local.as_socket_ipv4())
            .unwrap_or(at);
        let counters = Arc::new(Counters::default());
        if is_media(spec.wake, spec.batch) {
            let size = size_media_buffer(&socket).map_err(bind_error)?;
            counters.set_receive_buffer(size);
        }
        let main = Reader::spawn(
            UdpSocket::from(socket),
            Arc::clone(&self.clock),
            Options {
                slots: slots(spec.wake, spec.batch, false),
                ptp: ptp.clone(),
                waker: spec.wake.then(|| self.waker.clone()),
                precise: spec.precise,
                batch: spec.batch,
                counters: Arc::clone(&counters),
            },
        )
        .map_err(bind_error)?;
        #[cfg(target_os = "linux")]
        let run = is_media(spec.wake, spec.batch)
            .then(|| run::Run::new(&main.socket))
            .flatten();
        self.next += 1;
        self.sockets.insert(
            self.next,
            Bound {
                path,
                local,
                wake: spec.wake,
                precise: spec.precise,
                ptp,
                batch: spec.batch,
                counters,
                main,
                #[cfg(target_os = "linux")]
                run,
                groups: Vec::new(),
                handed: None,
            },
        );
        Ok(SocketId(self.next))
    }
}

/// The ring slots of a reader: a socket that wakes its driver per
/// datagram is read soon; a media socket, read per cycle or per drain,
/// holds a late cycle of every flow.
/// A datagram that a reader of a socket on `path` popped.
fn received_on(path: Option<Path>, (len, from, at, mapping): Popped) -> Received {
    Received {
        len,
        from,
        at,
        path,
        dscp: None,
        mapping,
    }
}

fn slots(wake: bool, batch: Option<BatchSpec>, group: bool) -> usize {
    match (is_media(wake, batch), group) {
        (false, _) => WAKE_SLOTS,
        (true, true) => GROUP_SLOTS,
        (true, false) if batch.is_some() => BATCH_SLOTS,
        (true, false) => CYCLE_SLOTS,
    }
}

/// A media socket: read once per cycle, or drained in batches.
fn is_media(wake: bool, batch: Option<BatchSpec>) -> bool {
    !wake || batch.is_some()
}

/// Sets the [`MEDIA_RECEIVE_BUFFER`] of a media or media group socket and
/// returns the size that the OS reports back.
fn size_media_buffer(socket: &Socket) -> io::Result<usize> {
    #[cfg(target_os = "linux")]
    {
        tunnel_os::batch::set_receive_buffer(socket, MEDIA_RECEIVE_BUFFER)
    }
    #[cfg(not(target_os = "linux"))]
    {
        socket.set_recv_buffer_size(MEDIA_RECEIVE_BUFFER)?;
        socket.recv_buffer_size()
    }
}

/// A UDP socket with the options of `spec` on interface `address`
/// ([PROF-33], [WIRE-01], [WIRE-04], [WIRE-05]).
fn open(spec: BindSpec, address: Ipv4Addr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_tos_v4(u32::from(spec.dscp.tos()))?;
    socket.set_ttl_v4(UNICAST_TTL)?;
    socket.set_multicast_ttl_v4(u32::from(spec.multicast_ttl.get()))?;
    socket.set_multicast_loop_v4(false)?;
    if !address.is_loopback() {
        socket.set_multicast_if_v4(&address)?;
    }
    if spec.dont_fragment {
        tunnel_os::set_dont_fragment(&socket)?;
    }
    Ok(socket)
}

/// A socket that receives `group` on `port` through the interface with
/// address `interface` ([TIME-12], [WIRE-21]).
fn group_socket(group: Ipv4Addr, interface: Ipv4Addr, port: u16, tos: u32) -> io::Result<Socket> {
    let receiver = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    receiver.set_reuse_address(true)?;
    #[cfg(unix)]
    receiver.set_reuse_port(true)?;
    #[cfg(target_os = "linux")]
    receiver.set_multicast_all_v4(false)?;
    receiver.set_tos_v4(tos)?;
    receiver.bind(&SocketAddrV4::new(group, port).into())?;
    receiver.join_multicast_v4(&group, &interface)?;
    Ok(receiver)
}

impl Net for UdpNet {
    fn interfaces(&self) -> Interfaces {
        self.interfaces
    }

    fn link_up(&self, path: Path) -> bool {
        let now = self.clock.now();
        let mut state = self.links.borrow_mut();
        if state
            .read
            .is_none_or(|read| now.saturating_since(read) >= LINK_REFRESH)
        {
            let Links { read, paths, up } = &mut *state;
            *read = Some(now);
            for ((link, up), path) in paths.iter_mut().zip(up).zip([Path::A, Path::B]) {
                *up = self
                    .interfaces
                    .get(path)
                    .is_some_and(|interface| link.is_up(interface));
            }
        }
        state.up[usize::from(path == Path::B)]
    }

    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError> {
        self.bind_socket(*spec, None)
    }

    fn bind_with_mapping(
        &mut self,
        spec: &BindSpec,
        clock: &PtpClock,
    ) -> Result<SocketId, NetError> {
        self.bind_socket(*spec, Some(clock.clone()))
    }

    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError> {
        Ok(self.socket(socket)?.local)
    }

    fn close(&mut self, socket: SocketId) {
        self.sockets.remove(&socket.0);
    }

    fn send(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<Instant, NetError> {
        if datagram.len() > MAX_DATAGRAM {
            return Err(NetError::TooLong(datagram.len()));
        }
        let bound = self.socket(socket)?;
        // The datagram leaves inside the call. A clock read after it also
        // carries any preemption after the send, and the PTP servo's
        // minimum filters pick exactly those samples (a late t3 or t1
        // shortens the measured delay); a read before carries preemption
        // that the minimum filters reject.
        let at = self.clock.now();
        SockRef::from(&*bound.main.socket).send_to_with_flags(
            datagram,
            &SocketAddr::V4(to).into(),
            MSG_DONTWAIT,
        )?;
        Ok(at)
    }

    #[cfg(target_os = "linux")]
    fn send_in_run(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<(), NetError> {
        if datagram.len() > MAX_DATAGRAM {
            return Err(NetError::TooLong(datagram.len()));
        }
        let Bound { main, run, .. } = self.socket_mut(socket)?;
        let Some(run) = run else {
            return self.send(socket, to, datagram).map(drop);
        };
        run.push(&main.socket, to, datagram);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn flush(&mut self, socket: SocketId) -> u64 {
        let Ok(Bound {
            main,
            run: Some(run),
            ..
        }) = self.socket_mut(socket)
        else {
            return 0;
        };
        run.send(&main.socket);
        run.take_refused()
    }

    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        let (path, reader) = self.due_reader(socket, until)?;
        let received = reader.and_then(|reader| reader.pop_into(buf));
        Ok(received.map(|popped| received_on(path, popped)))
    }

    /// Lends each datagram where it lies in its reader's ring: no copy.
    fn recv_until_with(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
        take: &mut dyn FnMut(&Received, &[u8]),
    ) -> Result<bool, NetError> {
        let (path, reader) = self.due_reader(socket, until)?;
        Ok(reader.is_some_and(|reader| {
            reader.pop_with(buf, |popped, bytes| take(&received_on(path, popped), bytes))
        }))
    }

    /// The minimum watermark over the main and group readers. A group
    /// that a [`Net::memberships`] handle joined counts from the next
    /// [`Net::recv`] of the socket, which takes it over.
    fn drained_until(&self, socket: SocketId) -> Option<Instant> {
        let bound = self.sockets.get(&socket.0)?;
        bound.batch?;
        std::iter::once(&bound.main)
            .chain(bound.groups.iter().map(|(_, reader)| reader))
            .map(|reader| reader.drained.as_ref().map(DrainWatermark::get))
            .min()
            .flatten()
    }

    fn reader_stats(&self, socket: SocketId) -> Option<ReaderStats> {
        Some(self.sockets.get(&socket.0)?.counters.snapshot())
    }

    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        let bound = self.socket(socket)?;
        if bound.groups.iter().any(|(joined, _)| *joined == group) {
            return Ok(());
        }
        let (interface, port) = (*bound.local.ip(), bound.local.port());
        let tos = SockRef::from(&*bound.main.socket).tos_v4()?;
        let receiver = group_socket(group, interface, port, tos)?;
        if is_media(bound.wake, bound.batch) {
            size_media_buffer(&receiver)?;
        }
        let reader = Reader::spawn(
            UdpSocket::from(receiver),
            Arc::clone(&self.clock),
            Options {
                slots: slots(bound.wake, bound.batch, true),
                ptp: bound.ptp.clone(),
                waker: bound.wake.then(|| self.waker.clone()),
                precise: bound.precise,
                batch: bound.batch,
                counters: Arc::clone(&bound.counters),
            },
        )?;
        self.socket_mut(socket)?.groups.push((group, reader));
        Ok(())
    }

    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        let bound = self.socket_mut(socket)?;
        if let Some(index) = bound.groups.iter().position(|(joined, _)| *joined == group) {
            let (_, reader) = bound.groups.swap_remove(index);
            // Leave at once; closing the socket would also leave, but only
            // when its reader thread has gone.
            let interface = *bound.local.ip();
            SockRef::from(&*reader.socket).leave_multicast_v4(&group, &interface)?;
        }
        Ok(())
    }

    fn memberships(
        &mut self,
        socket: SocketId,
        groups: usize,
    ) -> Result<Box<dyn Memberships>, NetError> {
        let clock = Arc::clone(&self.clock);
        let net_waker = self.waker.clone();
        let bound = self.socket_mut(socket)?;
        let tos = SockRef::from(&*bound.main.socket).tos_v4()?;
        // Each group can have a join and a leave in flight.
        let (changes, taken) = RingBuffer::new(2 * groups + 1);
        let (returned, collected) = RingBuffer::new(groups + 1);
        bound.groups.reserve_exact(groups);
        bound.handed = Some(Handover {
            changes: taken,
            returned,
        });
        Ok(Box::new(UdpMemberships {
            clock,
            ptp: bound.ptp.clone(),
            waker: bound.wake.then_some(net_waker),
            interface: *bound.local.ip(),
            port: bound.local.port(),
            tos,
            precise: bound.precise,
            batch: bound.batch,
            counters: Arc::clone(&bound.counters),
            limit: groups,
            changes,
            collected,
            joined: BTreeMap::new(),
        }))
    }

    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError> {
        let bound = self.socket(socket)?;
        SockRef::from(&*bound.main.socket).set_tos_v4(u32::from(dscp.tos()))?;
        Ok(())
    }

    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError> {
        let bound = self.socket(socket)?;
        SockRef::from(&*bound.main.socket).set_multicast_ttl_v4(u32::from(ttl.get()))?;
        Ok(())
    }
}

/// The [`Memberships`] of a [`UdpNet`] socket. A join makes the group
/// socket and its reader on the caller's thread and hands the reader to the
/// net's thread; a leave sends IGMP leave on the caller's thread at once,
/// and the reader comes back here to be dropped.
pub struct UdpMemberships {
    clock: Arc<dyn Clock>,
    ptp: Option<PtpClock>,
    waker: Option<Waker>,
    interface: Ipv4Addr,
    port: u16,
    tos: u32,
    precise: bool,
    batch: Option<BatchSpec>,
    counters: Arc<Counters>,
    limit: usize,
    changes: Producer<GroupChange>,
    collected: Consumer<Reader>,
    /// The socket of each joined group, to leave it at once.
    joined: BTreeMap<Ipv4Addr, Arc<UdpSocket>>,
}

impl fmt::Debug for UdpMemberships {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpMemberships")
            .field("interface", &self.interface)
            .field("port", &self.port)
            .field("joined", &self.joined.keys())
            .finish_non_exhaustive()
    }
}

impl UdpMemberships {
    /// Drops the readers of left groups that the net gave back.
    fn collect(&mut self) {
        while self.collected.pop().is_ok() {}
    }
}

impl Memberships for UdpMemberships {
    fn join(&mut self, group: Ipv4Addr) -> Result<(), NetError> {
        self.collect();
        if self.joined.contains_key(&group) {
            return Ok(());
        }
        if self.joined.len() >= self.limit {
            return Err(io::Error::from(io::ErrorKind::OutOfMemory).into());
        }
        let wake = self.waker.is_some();
        let receiver = group_socket(group, self.interface, self.port, self.tos)?;
        if is_media(wake, self.batch) {
            size_media_buffer(&receiver)?;
        }
        let reader = Reader::spawn(
            UdpSocket::from(receiver),
            Arc::clone(&self.clock),
            Options {
                slots: slots(wake, self.batch, true),
                ptp: self.ptp.clone(),
                waker: self.waker.clone(),
                precise: self.precise,
                batch: self.batch,
                counters: Arc::clone(&self.counters),
            },
        )?;
        let socket = Arc::clone(&reader.socket);
        // A full ring: the net's thread has not taken the earlier changes.
        // The reader goes away with the error.
        self.changes
            .push(GroupChange::Join(group, reader))
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        self.joined.insert(group, socket);
        Ok(())
    }

    fn leave(&mut self, group: Ipv4Addr) -> Result<(), NetError> {
        self.collect();
        let Some(socket) = self.joined.remove(&group) else {
            return Ok(());
        };
        // With a full ring the reader stays with the net until it closes;
        // its socket has left the group, so it gets nothing.
        let _ = self.changes.push(GroupChange::Leave(group));
        SockRef::from(&*socket).leave_multicast_v4(&group, &self.interface)?;
        Ok(())
    }
}
