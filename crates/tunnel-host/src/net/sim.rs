//! The simulated network.
//!
//! One [`SimNet`] holds every simulated host, the virtual time, and the
//! datagrams in flight. The [`crate::runtime::sim::Scheduler`] owns it and
//! moves virtual time on; each driver gets a [`SimHost`] view.
//!
//! Model:
//!
//! - Hosts have a path A interface, an optional path B interface and a
//!   loopback interface (127.0.0.1, host-local). Path A interfaces of all
//!   hosts share one network, and path B interfaces share another
//!   ([AB-01]): there is no traffic between paths.
//! - Unicast goes to the socket bound on the destination address and port.
//!   Multicast goes to every socket that joined the group on that path,
//!   in the sender's subnet only (a router does not forward it, [WIRE-19]).
//!   Multicast loop is off: the sending host gets no copy.
//! - Each directed link (sender host, receiver host, path) has an
//!   [`Impairment`]: latency, jitter, loss, duplication and reordering. A
//!   path that is down on a host carries nothing in or out, and
//!   [`crate::net::Net::link_up`] reports it.
//! - Each host has its own monotonic clock ([`HostClock`]): an offset and a
//!   drift against virtual time, so PTP has real work. Timestamps are exact
//!   in the receiving host's clock. A socket bound with
//!   [`Net::bind_with_mapping`] reads the PTP mapping when the datagram
//!   reaches it, with the timestamp.
//! - All randomness comes from one seeded generator, so a run repeats.

mod clock;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Waker;
use std::time::Duration;

use tunnel_types::{Dscp, Instant, Interface, Path};

use self::clock::SimClock;
use super::{
    BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Memberships, Net, NetError, Received, SocketId,
};
use crate::clock::Clock;
use crate::ptp_clock::{ClockMapping, PtpClock};
use crate::random::SeededRandom;

/// The one-way delay of the loopback interface.
const LOOPBACK_LATENCY: Duration = Duration::from_micros(1);

/// The datagrams that one socket queues before it drops new ones, like the
/// receive buffer of a real socket.
const SOCKET_QUEUE: usize = 4096;

/// The first port that a bind with port 0 gets (the IANA dynamic range).
const EPHEMERAL_PORTS: std::ops::RangeInclusive<u16> = 49_152..=65_535;

/// Parts per million in one.
const PPM: u64 = 1_000_000;

/// Names a simulated host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostId(pub u32);

/// The monotonic clock of a simulated host against virtual time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostClock {
    /// The host's monotonic time at virtual time 0.
    pub offset: Duration,
    /// The host oscillator's error in parts per billion; positive runs
    /// fast. Real oscillators stay within ±200 ppm (±200 000 ppb).
    pub drift_ppb: i32,
    /// UTC at virtual time 0, for `ClockAction::SetFromRealTimeClock`.
    pub utc: Duration,
}

impl Default for HostClock {
    /// No offset, no drift, and UTC 1 790 000 000 s (September 2026).
    fn default() -> Self {
        Self {
            offset: Duration::ZERO,
            drift_ppb: 0,
            utc: Duration::from_secs(1_790_000_000),
        }
    }
}

/// A simulated host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSpec {
    /// A name for diagnostics.
    pub name: String,
    /// The path A and path B interfaces.
    pub interfaces: Interfaces,
    /// The host clock.
    pub clock: HostClock,
}

/// The impairment of one directed link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Impairment {
    /// The one-way delay.
    pub latency: Duration,
    /// Extra delay, uniform from 0 to this value, per datagram.
    pub jitter: Duration,
    /// Datagrams lost, in parts per million.
    pub loss_ppm: u32,
    /// Datagrams delivered twice, in parts per million.
    pub duplicate_ppm: u32,
    /// Datagrams held back by `reorder_delay`, in parts per million.
    pub reorder_ppm: u32,
    /// The extra delay of a reordered datagram.
    pub reorder_delay: Duration,
}

impl Impairment {
    /// A clean switched LAN: 20 µs, nothing else.
    pub const LAN: Self = Self {
        latency: Duration::from_micros(20),
        jitter: Duration::ZERO,
        loss_ppm: 0,
        duplicate_ppm: 0,
        reorder_ppm: 0,
        reorder_delay: Duration::ZERO,
    };
}

impl Default for Impairment {
    fn default() -> Self {
        Self::LAN
    }
}

/// A datagram on the simulated network, as a filter or a capture sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimPacket {
    /// The source address.
    pub from: SocketAddrV4,
    /// The destination address (a group for multicast).
    pub to: SocketAddrV4,
    /// The path; `None` on loopback.
    pub path: Option<Path>,
    /// The virtual time of the send.
    pub sent: Instant,
    /// The DSCP mark.
    pub dscp: Dscp,
    /// The UDP payload.
    pub bytes: Vec<u8>,
}

/// What a filter does with a datagram, before the link impairment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Deliver it as the link does.
    Deliver,
    /// Drop it.
    Drop,
    /// Deliver it this much later than the link would.
    Delay(Duration),
}

/// A filter: the rule-based impairment of the reference peer ([CONF-05]),
/// for example "drop path A packets with timestamps from x to y". It sees
/// each datagram once, before multicast fan-out.
pub type Filter = Box<dyn FnMut(&SimPacket) -> Verdict + Send>;

/// Counters of the simulated network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SimNetStats {
    /// Datagrams sent.
    pub sent: u64,
    /// Datagram copies delivered to sockets.
    pub delivered: u64,
    /// Datagrams lost to impairments, filters, down paths or no socket: one
    /// per lost copy. A multicast copy that reaches a host with no member
    /// socket is not counted.
    pub dropped: u64,
    /// Extra copies made by duplication.
    pub duplicated: u64,
}

/// The simulated network: a cheap handle; clones share it.
#[derive(Clone)]
pub struct SimNet {
    shared: Arc<Shared>,
}

/// The state behind every [`SimNet`] handle.
struct Shared {
    /// The virtual time in nanoseconds. Host clocks read it without a lock.
    time: Arc<AtomicU64>,
    world: Mutex<World>,
}

impl fmt::Debug for SimNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let world = self.world();
        f.debug_struct("SimNet")
            .field("now", &self.now())
            .field("hosts", &world.hosts.len())
            .field("sockets", &world.sockets.len())
            .field("in_flight", &world.in_flight.len())
            .field("stats", &world.stats)
            .finish_non_exhaustive()
    }
}

impl SimNet {
    /// An empty network at virtual time 0 whose randomness starts at
    /// `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            shared: Arc::new(Shared {
                time: Arc::new(AtomicU64::new(0)),
                world: Mutex::new(World::new(seed)),
            }),
        }
    }

    /// The virtual time.
    pub fn now(&self) -> Instant {
        Instant::from_nanos(self.shared.time.load(Ordering::Relaxed))
    }

    /// Adds a host.
    ///
    /// # Panics
    ///
    /// When the host clock's drift is −10⁹ ppb or less: that clock would
    /// stop or run back.
    pub fn add_host(&self, spec: HostSpec) -> HostId {
        assert!(
            spec.clock.drift_ppb > -1_000_000_000,
            "the clock of host {} would not move forward",
            spec.name
        );
        let mut world = self.world();
        let id = HostId(u32::try_from(world.hosts.len()).unwrap_or(u32::MAX));
        world.hosts.push(Host {
            spec,
            up: [true; 2],
        });
        id
    }

    /// The monotonic clock of a host: virtual time through its
    /// [`HostClock`].
    ///
    /// # Panics
    ///
    /// When the host does not exist.
    pub fn clock(&self, host: HostId) -> Arc<dyn Clock> {
        Arc::new(SimClock::new(
            Arc::clone(&self.shared.time),
            self.world().host(host).spec.clock,
        ))
    }

    /// A network view of `host` for one driver. Arrivals on its sockets
    /// that were bound with `wake: true` wake `waker`. Dropping the view
    /// closes its sockets.
    ///
    /// # Panics
    ///
    /// When the host does not exist.
    pub fn view(&self, host: HostId, waker: Waker) -> SimHost {
        let mut world = self.world();
        world.host(host);
        world.next_view += 1;
        SimHost {
            net: self.clone(),
            host,
            view: world.next_view,
            waker,
        }
    }

    /// Sets the impairment of every link that has none of its own.
    pub fn set_default(&self, impairment: Impairment) {
        self.world().default = impairment;
    }

    /// Sets the impairment of the directed link from `from` to `to` on
    /// `path`.
    pub fn set_link(&self, from: HostId, to: HostId, path: Path, impairment: Impairment) {
        self.world().links.insert((from, to, path), impairment);
    }

    /// Takes a host's link on `path` down or up. A down link carries
    /// nothing in or out.
    ///
    /// # Panics
    ///
    /// When the host does not exist.
    pub fn set_link_up(&self, host: HostId, path: Path, up: bool) {
        self.world().host_mut(host).up[path_index(path)] = up;
    }

    /// Sets or clears the filter.
    pub fn set_filter(&self, filter: Option<Filter>) {
        self.world().filter = filter;
    }

    /// Starts or stops recording every datagram sent.
    pub fn set_capture(&self, on: bool) {
        let mut world = self.world();
        match (on, world.capture.is_some()) {
            (true, false) => world.capture = Some(Vec::new()),
            (false, true) => world.capture = None,
            _ => {}
        }
    }

    /// The datagrams recorded since the last call.
    pub fn take_capture(&self) -> Vec<SimPacket> {
        self.world()
            .capture
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// The counters.
    pub fn stats(&self) -> SimNetStats {
        self.world().stats
    }

    /// The local time of `host` at the current virtual time.
    pub(crate) fn host_now(&self, host: HostId) -> Instant {
        let clock = self.world().host(host).spec.clock;
        clock::local(&clock, self.now().as_nanos())
    }

    /// The earliest virtual time at which `host`'s clock reads `local` or
    /// later.
    pub(crate) fn virtual_at(&self, host: HostId, local: Instant) -> u64 {
        clock::virtual_at(&self.world().host(host).spec.clock, local)
    }

    /// Sets the virtual time. Only the scheduler moves it, never back.
    pub(crate) fn set_now(&self, nanos: u64) {
        self.shared.time.fetch_max(nanos, Ordering::Relaxed);
    }

    /// The virtual time of the next delivery, if a datagram is in flight.
    pub(crate) fn next_delivery(&self) -> Option<u64> {
        self.world()
            .in_flight
            .first_key_value()
            .map(|(&(at, _), _)| at)
    }

    /// Delivers every datagram in flight that is due at the virtual time:
    /// queues it on its sockets and wakes their drivers.
    pub(crate) fn deliver_due(&self) {
        let now = self.now().as_nanos();
        self.world().deliver_due(now);
    }

    fn world(&self) -> MutexGuard<'_, World> {
        // A panic in another simulation thread leaves the world as it was
        // between two operations, so a poisoned lock is still usable.
        self.shared
            .world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One driver's view of one simulated host.
pub struct SimHost {
    net: SimNet,
    host: HostId,
    view: u32,
    waker: Waker,
}

impl fmt::Debug for SimHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimHost")
            .field("host", &self.host)
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

impl Drop for SimHost {
    fn drop(&mut self) {
        let view = self.view;
        self.net
            .world()
            .sockets
            .retain(|_, socket| socket.view != view);
    }
}

impl SimHost {
    fn bind_socket(&mut self, spec: BindSpec, ptp: Option<PtpClock>) -> Result<SocketId, NetError> {
        let mut world = self.net.world();
        let address = match spec.at {
            BindAt::Path(path) => {
                world
                    .host(self.host)
                    .spec
                    .interfaces
                    .get(path)
                    .ok_or(NetError::NoInterface(path))?
                    .address
            }
            BindAt::Loopback => Ipv4Addr::LOCALHOST,
        };
        let in_use = |port: u16| {
            world.sockets.values().any(|socket| {
                socket.host == self.host && socket.at == spec.at && socket.port == port
            })
        };
        let port = if spec.port == 0 {
            EPHEMERAL_PORTS.clone().find(|&port| !in_use(port))
        } else {
            Some(spec.port).filter(|&port| !in_use(port))
        };
        let Some(port) = port else {
            return Err(NetError::Bind {
                at: SocketAddrV4::new(address, spec.port),
                source: io::ErrorKind::AddrInUse.into(),
            });
        };
        world.next_socket += 1;
        let id = world.next_socket;
        world.sockets.insert(
            id,
            SimSocket {
                host: self.host,
                view: self.view,
                at: spec.at,
                address,
                port,
                dscp: spec.dscp,
                waker: spec.wake.then(|| self.waker.clone()),
                ptp,
                queue: VecDeque::new(),
                groups: BTreeSet::new(),
            },
        );
        Ok(SocketId(id))
    }

    /// Runs `action` on the socket if this view bound it.
    fn with_socket<T>(
        &self,
        socket: SocketId,
        action: impl FnOnce(&mut SimSocket) -> T,
    ) -> Result<T, NetError> {
        let mut world = self.net.world();
        world
            .sockets
            .get_mut(&socket.0)
            .filter(|bound| bound.view == self.view)
            .map(action)
            .ok_or(NetError::UnknownSocket(socket))
    }
}

impl Net for SimHost {
    fn interfaces(&self) -> Interfaces {
        self.net.world().host(self.host).spec.interfaces
    }

    fn link_up(&self, path: Path) -> bool {
        let world = self.net.world();
        let host = world.host(self.host);
        host.spec.interfaces.get(path).is_some() && host.up[path_index(path)]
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
        self.with_socket(socket, |bound| SocketAddrV4::new(bound.address, bound.port))
    }

    fn close(&mut self, socket: SocketId) {
        let view = self.view;
        let mut world = self.net.world();
        if world
            .sockets
            .get(&socket.0)
            .is_some_and(|bound| bound.view == view)
        {
            world.sockets.remove(&socket.0);
        }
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
        let now = self.net.now().as_nanos();
        let mut world = self.net.world();
        let source = world
            .sockets
            .get(&socket.0)
            .filter(|bound| bound.view == self.view)
            .ok_or(NetError::UnknownSocket(socket))?;
        let path = match source.at {
            BindAt::Path(path) => Some(path),
            BindAt::Loopback => None,
        };
        // As on a real host: a loopback socket reaches only loopback, and an
        // interface socket cannot reach 127.0.0.0/8.
        if path.is_some() == to.ip().is_loopback() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let packet = SimPacket {
            from: SocketAddrV4::new(source.address, source.port),
            to,
            path,
            sent: Instant::from_nanos(now),
            dscp: source.dscp,
            bytes: datagram.to_vec(),
        };
        let host = source.host;
        world.send(now, host, packet);
        Ok(clock::local(&world.host(host).spec.clock, now))
    }

    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        self.with_socket(socket, |bound| {
            let due = bound.queue.front().is_some_and(|queued| queued.at <= until);
            due.then(|| bound.queue.pop_front())
                .flatten()
                .map(|queued| {
                    let len = queued.bytes.len().min(buf.len());
                    buf[..len].copy_from_slice(&queued.bytes[..len]);
                    Received {
                        len,
                        from: queued.from,
                        at: queued.at,
                        path: queued.path,
                        dscp: Some(queued.dscp),
                        mapping: queued.mapping,
                    }
                })
        })
    }

    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        if !group.is_multicast() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        self.with_socket(socket, |bound| {
            bound.groups.insert(group);
        })
    }

    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.with_socket(socket, |bound| {
            bound.groups.remove(&group);
        })
    }

    fn memberships(
        &mut self,
        socket: SocketId,
        groups: usize,
    ) -> Result<Box<dyn Memberships>, NetError> {
        self.with_socket(socket, |_| ())?;
        Ok(Box::new(SimMemberships {
            net: self.net.clone(),
            socket,
            limit: groups,
        }))
    }

    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError> {
        self.with_socket(socket, |bound| bound.dscp = dscp)
    }

    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError> {
        // Multicast never leaves the sender's subnet here, so the TTL has
        // no effect on delivery.
        let _ = ttl;
        self.with_socket(socket, |_| ())
    }
}

/// The [`Memberships`] of a simulated socket. The simulation has one thread,
/// so a change takes effect at once.
#[derive(Debug)]
struct SimMemberships {
    net: SimNet,
    socket: SocketId,
    limit: usize,
}

impl SimMemberships {
    fn with_groups<T>(
        &self,
        change: impl FnOnce(&mut BTreeSet<Ipv4Addr>) -> Result<T, NetError>,
    ) -> Result<T, NetError> {
        let mut world = self.net.world();
        let bound = world
            .sockets
            .get_mut(&self.socket.0)
            .ok_or(NetError::UnknownSocket(self.socket))?;
        change(&mut bound.groups)
    }
}

impl Memberships for SimMemberships {
    fn join(&mut self, group: Ipv4Addr) -> Result<(), NetError> {
        if !group.is_multicast() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let limit = self.limit;
        self.with_groups(|groups| {
            if !groups.contains(&group) && groups.len() >= limit {
                return Err(io::Error::from(io::ErrorKind::OutOfMemory).into());
            }
            groups.insert(group);
            Ok(())
        })
    }

    fn leave(&mut self, group: Ipv4Addr) -> Result<(), NetError> {
        self.with_groups(|groups| {
            groups.remove(&group);
            Ok(())
        })
    }
}

/// Everything the simulated network holds, behind one lock.
struct World {
    random: SeededRandom,
    hosts: Vec<Host>,
    default: Impairment,
    links: BTreeMap<(HostId, HostId, Path), Impairment>,
    filter: Option<Filter>,
    capture: Option<Vec<SimPacket>>,
    stats: SimNetStats,
    sockets: BTreeMap<u32, SimSocket>,
    next_socket: u32,
    next_view: u32,
    /// Copies in flight, by (virtual delivery time, send order).
    in_flight: BTreeMap<(u64, u64), InFlight>,
    next_copy: u64,
}

struct Host {
    spec: HostSpec,
    /// Link up, per path.
    up: [bool; 2],
}

struct SimSocket {
    host: HostId,
    view: u32,
    at: BindAt,
    address: Ipv4Addr,
    port: u16,
    dscp: Dscp,
    /// The view's waker, when the socket was bound with `wake: true`.
    waker: Option<Waker>,
    /// The clock whose mapping is read with each receive timestamp.
    ptp: Option<PtpClock>,
    queue: VecDeque<Queued>,
    groups: BTreeSet<Ipv4Addr>,
}

/// A datagram that waits in a socket.
struct Queued {
    bytes: Vec<u8>,
    from: SocketAddrV4,
    /// The receive timestamp in the receiving host's clock.
    at: Instant,
    /// The PTP mapping at `at` (`Received::mapping`).
    mapping: Option<ClockMapping>,
    path: Option<Path>,
    dscp: Dscp,
}

/// One copy of a datagram on its way to one host.
struct InFlight {
    host: HostId,
    packet: Arc<SimPacket>,
}

/// Index of a path in per-path arrays.
const fn path_index(path: Path) -> usize {
    match path {
        Path::A => 0,
        Path::B => 1,
    }
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            random: SeededRandom::new(seed),
            hosts: Vec::new(),
            default: Impairment::LAN,
            links: BTreeMap::new(),
            filter: None,
            capture: None,
            stats: SimNetStats::default(),
            sockets: BTreeMap::new(),
            next_socket: 0,
            next_view: 0,
            in_flight: BTreeMap::new(),
            next_copy: 0,
        }
    }

    fn host(&self, id: HostId) -> &Host {
        usize::try_from(id.0)
            .ok()
            .and_then(|index| self.hosts.get(index))
            .unwrap_or_else(|| panic!("{id:?} is not a simulated host"))
    }

    fn host_mut(&mut self, id: HostId) -> &mut Host {
        usize::try_from(id.0)
            .ok()
            .and_then(|index| self.hosts.get_mut(index))
            .unwrap_or_else(|| panic!("{id:?} is not a simulated host"))
    }

    /// True with probability `ppm` / 10⁶. Draws only when `ppm` is not 0.
    fn chance(&mut self, ppm: u32) -> bool {
        ppm > 0 && self.random.next_u64() % PPM < u64::from(ppm)
    }

    /// A uniform delay from 0 to `max`. Draws only when `max` is not 0.
    fn uniform(&mut self, max: Duration) -> u64 {
        let max = u64::try_from(max.as_nanos()).unwrap_or(u64::MAX);
        if max == 0 {
            0
        } else {
            self.random.next_u64() % max.saturating_add(1)
        }
    }

    /// Sends `packet` from `host` at virtual time `now`: capture, filter,
    /// fan-out to the receiving hosts, and the impairment of each link.
    fn send(&mut self, now: u64, host: HostId, packet: SimPacket) {
        self.stats.sent += 1;
        if let Some(capture) = &mut self.capture {
            capture.push(packet.clone());
        }
        let Some(path) = packet.path else {
            let at = now.saturating_add(nanos(LOOPBACK_LATENCY));
            self.schedule(at, host, Arc::new(packet));
            return;
        };
        if !self.host(host).up[path_index(path)] {
            self.stats.dropped += 1;
            return;
        }
        let extra = match self
            .filter
            .as_mut()
            .map_or(Verdict::Deliver, |filter| filter(&packet))
        {
            Verdict::Deliver => 0,
            Verdict::Drop => {
                self.stats.dropped += 1;
                return;
            }
            Verdict::Delay(delay) => nanos(delay),
        };
        let receivers = self.receivers(host, path, *packet.to.ip());
        if receivers.is_empty() && !packet.to.ip().is_multicast() {
            // No host has this address on this path.
            self.stats.dropped += 1;
            return;
        }
        let packet = Arc::new(packet);
        for receiver in receivers {
            let impairment = self
                .links
                .get(&(host, receiver, path))
                .copied()
                .unwrap_or(self.default);
            if self.chance(impairment.loss_ppm) {
                self.stats.dropped += 1;
                continue;
            }
            let copies = if self.chance(impairment.duplicate_ppm) {
                2
            } else {
                1
            };
            self.stats.duplicated += copies - 1;
            for _ in 0..copies {
                let mut delay = nanos(impairment.latency) + self.uniform(impairment.jitter);
                if self.chance(impairment.reorder_ppm) {
                    delay += nanos(impairment.reorder_delay);
                }
                let at = now.saturating_add(delay).saturating_add(extra);
                self.schedule(at, receiver, Arc::clone(&packet));
            }
        }
    }

    /// The hosts that get a datagram to `to` on `path` from `sender`: the
    /// owner of a unicast address (the sender too), or for multicast every
    /// other host in the sender's subnet.
    fn receivers(&self, sender: HostId, path: Path, to: Ipv4Addr) -> Vec<HostId> {
        let Some(source) = self.host(sender).spec.interfaces.get(path) else {
            return Vec::new();
        };
        let hosts = (0..self.hosts.len()).filter_map(|index| u32::try_from(index).ok().map(HostId));
        if to.is_multicast() {
            hosts
                .filter(|&id| id != sender)
                .filter(|&id| {
                    self.host(id)
                        .spec
                        .interfaces
                        .get(path)
                        .is_some_and(|interface: Interface| interface.same_subnet(&source))
                })
                .collect()
        } else {
            hosts
                .filter(|&id| {
                    self.host(id)
                        .spec
                        .interfaces
                        .get(path)
                        .is_some_and(|interface| interface.address == to)
                })
                .collect()
        }
    }

    fn schedule(&mut self, at: u64, host: HostId, packet: Arc<SimPacket>) {
        self.next_copy += 1;
        self.in_flight
            .insert((at, self.next_copy), InFlight { host, packet });
    }

    /// Delivers every copy due at `now` to the matching sockets.
    fn deliver_due(&mut self, now: u64) {
        while let Some(entry) = self.in_flight.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let InFlight { host, packet } = entry.remove();
            if packet
                .path
                .is_some_and(|path| !self.host(host).up[path_index(path)])
            {
                self.stats.dropped += 1;
                continue;
            }
            let at = clock::local(&self.host(host).spec.clock, now);
            let to = packet.to;
            let bind_at = packet.path.map_or(BindAt::Loopback, BindAt::Path);
            let mut delivered = false;
            for socket in self.sockets.values_mut().filter(|socket| {
                socket.host == host
                    && socket.at == bind_at
                    && socket.port == to.port()
                    && (!to.ip().is_multicast() || socket.groups.contains(to.ip()))
            }) {
                delivered = true;
                if socket.queue.len() >= SOCKET_QUEUE {
                    self.stats.dropped += 1;
                    continue;
                }
                socket.queue.push_back(Queued {
                    bytes: packet.bytes.clone(),
                    from: packet.from,
                    at,
                    // One thread runs the simulation: nothing publishes
                    // between the timestamp and this read.
                    mapping: socket.ptp.as_ref().map(PtpClock::mapping),
                    path: packet.path,
                    dscp: packet.dscp,
                });
                self.stats.delivered += 1;
                if let Some(waker) = &socket.waker {
                    waker.wake_by_ref();
                }
            }
            if !delivered && !to.ip().is_multicast() {
                self.stats.dropped += 1;
            }
        }
    }
}

/// A duration in nanoseconds, saturated to `u64`.
fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
