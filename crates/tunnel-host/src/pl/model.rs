//! A model of the PL media path for the simulation: the media control
//! block's registers ([`super::regs`]) and, at the datagram level, the MAC
//! media lane, `tunnel_net_rx`, `tunnel_media_engine` and `tunnel_net_tx`
//! of one hardware-class device, on the fabric clock model
//! ([`crate::ptp::fabric::model::SharedBridge`]).
//!
//! [`WithEngine`] wraps the device's media driver: its media sockets are
//! the MAC media lane, so every media datagram goes to the engine and none
//! to the CPU. The engine judges each datagram at its MAC receive time on
//! the fabric clock (the [TIME-43] deadline with the shape's D), presents
//! frame m at the fabric sample edge for m (sample m − L) to a [`PlSink`],
//! and sends packet c..c + N − 1 at the edge for c + N − 1 with samples
//! from a [`PlSource`]. It is checked against the RTL's contract
//! (`fpga/INTERFACE.md`), not against the RTL: losses are counted when
//! their frame is presented, and every apply completes at once.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex, MutexGuard};

use tunnel_media::{MediaHeader, PayloadShape, Sample, pack, unpack};
use tunnel_types::{Dscp, FlowId, Generation, Instant, MediaTime, Path, SampleRate};

use super::{PlCounters, PlShape, regs};
use crate::driver::{Driver, Period};
use crate::mac::registers::Registers;
use crate::net::{
    BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Memberships, Net, NetError, ReaderStats, Received,
    SocketId,
};
use crate::ptp::fabric::model::SharedBridge;
use crate::ptp_clock::PtpClock;

const NS_PER_S: i128 = 1_000_000_000;

/// Where the engine presents: the PL processing domain.
pub trait PlSink: Send {
    /// Frame `time` (sample `time` − L of each channel), handed off at the
    /// fabric sample edge `at`. `missing` when no packet gave it.
    fn present(&mut self, time: MediaTime, frame: &[i32], missing: bool, at: Instant);
}

/// Where the engine's source samples come from.
pub trait PlSource: Send {
    /// The sample of source channel `channel` at `time`, 24-bit.
    fn sample(&mut self, channel: u16, time: MediaTime) -> i32;
}

/// One armed flow and its held generations.
#[derive(Clone, Copy, Debug)]
struct Armed {
    flow: FlowId,
    activation: u64,
    generation: Generation,
    next: Option<(u64, Generation)>,
}

impl Armed {
    fn generation(&self, time: u64) -> Option<Generation> {
        if time < self.activation {
            return None;
        }
        Some(match self.next {
            Some((at, generation)) if time >= at => generation,
            _ => self.generation,
        })
    }
}

/// The receive and send settings that the engine applied.
#[derive(Clone, Copy, Debug)]
struct Network {
    rx: Option<(Ipv4Addr, Option<Ipv4Addr>)>,
    tx: Option<SocketAddrV4>,
}

struct Engine {
    shape: PlShape,
    clock: SharedBridge,
    media_port: u16,
    /// Settings words 0x040..0x09c.
    staging: [u32; 24],
    control: u32,
    errors: u32,
    network: Network,
    armed: Option<Armed>,
    counters: PlCounters,
    /// Received samples by media time, one frame of C each.
    store: BTreeMap<u64, Box<[i32]>>,
    /// The first packet accepted since the reset: losses count from it.
    first: Option<u64>,
    next_present: Option<u64>,
    next_packet: Option<u64>,
    sockets: [Option<SocketId>; 2],
    sink: Box<dyn PlSink>,
    source: Box<dyn PlSource>,
    refused: u64,
}

impl Engine {
    fn rate(&self) -> SampleRate {
        self.shape.rate
    }

    fn n(&self) -> u64 {
        u64::from(self.shape.packet_time.samples())
    }

    /// The fabric media time at host time `mono`.
    fn media_at(&self, mono: Instant) -> Option<u64> {
        let ns = self.clock.ns_at(mono)?;
        u64::try_from(ns * i128::from(self.rate().hz()) / NS_PER_S).ok()
    }

    /// The fabric time in ns of sample edge `m`: ⌈m × 10^9 / R⌉.
    fn edge_ns(&self, m: u64) -> i128 {
        let r = i128::from(self.rate().hz());
        (i128::from(m) * NS_PER_S + r - 1).div_euclid(r)
    }

    fn reset(&mut self) {
        self.armed = None;
        self.counters = PlCounters::default();
        self.store.clear();
        self.first = None;
        self.next_present = None;
        self.next_packet = None;
    }

    fn stage(&self, offset: u32) -> u32 {
        self.staging[((offset - regs::RX_MAC_LOW) / 4) as usize]
    }

    fn apply(&mut self, command: u32) -> bool {
        match command {
            regs::COMMAND_RESET => self.reset(),
            regs::COMMAND_APPLY_RX => {
                let ip = Ipv4Addr::from(self.stage(regs::RX_IP));
                let port = self.stage(regs::RX_PORT);
                let flags = self.stage(regs::RX_FLAGS);
                let group = (flags & regs::RX_MULTICAST != 0)
                    .then(|| Ipv4Addr::from(self.stage(regs::RX_GROUP)));
                let ok = port == u32::from(self.media_port)
                    && !ip.is_unspecified()
                    && group.is_none_or(|g| g.is_multicast());
                self.errors = if ok {
                    self.errors & !regs::RX_ERROR
                } else {
                    self.errors | regs::RX_ERROR
                };
                if ok {
                    self.network.rx = Some((ip, group));
                }
            }
            regs::COMMAND_APPLY_TX => {
                let ip = Ipv4Addr::from(self.stage(regs::TX_DST_IP));
                let port = u16::try_from(self.stage(regs::TX_PORTS) >> 16).unwrap_or(0);
                let resolved = self.stage(regs::TX_FLAGS) & regs::TX_RESOLVED != 0;
                let ok = resolved && !ip.is_unspecified() && port != 0;
                self.errors = if ok {
                    self.errors & !regs::TX_ERROR
                } else {
                    self.errors | regs::TX_ERROR
                };
                if ok {
                    self.network.tx = Some(SocketAddrV4::new(ip, port));
                }
            }
            regs::COMMAND_APPLY_FLOW => {
                let activation = u64::from(self.stage(regs::FLOW_ACTIVATE_LOW))
                    | (u64::from(self.stage(regs::FLOW_ACTIVATE_HIGH)) << 32);
                let generation = Generation(
                    u16::try_from(self.stage(regs::FLOW_GENERATION) & 0xffff).unwrap_or(0),
                );
                let flow = FlowId::new(self.stage(regs::FLOW_ID));
                let ok = match (flow, self.armed.as_mut()) {
                    (Some(flow), None) if activation.is_multiple_of(24) => {
                        self.armed = Some(Armed {
                            flow,
                            activation,
                            generation,
                            next: None,
                        });
                        true
                    }
                    (Some(flow), Some(armed))
                        if flow == armed.flow && activation.is_multiple_of(24) =>
                    {
                        // A third generation: the held one becomes the base
                        // (the engine keeps two).
                        if let Some((_, held)) = armed.next.take() {
                            armed.generation = held;
                        }
                        armed.next = Some((activation, generation));
                        true
                    }
                    _ => false,
                };
                self.errors = if ok {
                    self.errors & !regs::FLOW_ERROR
                } else {
                    self.errors | regs::FLOW_ERROR
                };
            }
            _ => return false,
        }
        true
    }

    fn status(&self) -> u32 {
        let mut status = self.errors;
        if self.armed.is_some() {
            status |= regs::ARMED;
        }
        if self.clock.time_valid() {
            status |= regs::TIME_VALID;
        }
        status
    }

    fn read(&mut self, offset: u32) -> u32 {
        let counters = &self.counters;
        let words = [
            counters.received,
            counters.duplicate,
            counters.late,
            counters.lost,
            counters.invalid,
            counters.unknown_flow,
            counters.wrong_generation,
            counters.path_mismatch,
            counters.sent,
            counters.tx_errors,
            counters.missing,
            counters.source_frames,
        ];
        match offset {
            regs::ID => regs::ID_VALUE,
            regs::ABI => regs::ABI_MAJOR << 16,
            regs::SHAPE => {
                u32::from(self.shape.channels) | (u32::from(self.shape.packet_time.samples()) << 16)
            }
            regs::LATENCY => self.shape.latency,
            regs::RATE => self.shape.rate.hz(),
            regs::INTERNAL_DELAY => self.shape.internal_delay_ns,
            regs::STATUS => self.status(),
            regs::CONTROL => self.control,
            0x040..=0x09c if offset.is_multiple_of(4) => self.stage(offset),
            0x100..=0x12c if offset.is_multiple_of(4) => {
                words[((offset - regs::COUNTERS) / 4) as usize]
            }
            _ => {
                self.refused += 1;
                0
            }
        }
    }

    fn write(&mut self, offset: u32, value: u32) {
        let accepted = match offset {
            regs::CONTROL if value >> 2 == 0 => {
                self.control = value;
                if value & regs::RX_ENABLE == 0 {
                    self.next_present = None;
                }
                if value & regs::TX_ENABLE == 0 {
                    self.next_packet = None;
                }
                true
            }
            regs::COMMAND => self.apply(value),
            0x040..=0x09c if offset.is_multiple_of(4) => {
                self.staging[((offset - regs::RX_MAC_LOW) / 4) as usize] = value;
                true
            }
            _ => false,
        };
        if !accepted {
            self.refused += 1;
        }
    }

    /// One datagram that the media lane took at host time `at`.
    fn receive(&mut self, datagram: &[u8], at: Instant) {
        if self.control & regs::RX_ENABLE == 0 || self.network.rx.is_none() {
            return;
        }
        let Some(arrival) = self.clock.ns_at(at).filter(|_| self.clock.time_valid()) else {
            return;
        };
        let Ok(header) = MediaHeader::decode(datagram) else {
            self.counters.invalid += 1;
            return;
        };
        let t = header.timestamp.0;
        let Some(armed) = self.armed.filter(|armed| armed.flow == header.flow) else {
            self.counters.unknown_flow += 1;
            return;
        };
        let Some(generation) = armed.generation(t) else {
            self.counters.unknown_flow += 1;
            return;
        };
        if header.generation != generation {
            self.counters.wrong_generation += 1;
            return;
        }
        let Ok(shape) = PayloadShape::new(self.shape.packet_time, self.shape.channels) else {
            return;
        };
        if datagram.len() != shape.datagram_len() || !t.is_multiple_of(self.n()) {
            self.counters.invalid += 1;
            return;
        }
        if header.path != Path::A {
            self.counters.path_mismatch += 1;
            return;
        }
        let deadline = self.edge_ns(t + u64::from(self.shape.latency))
            - i128::from(self.shape.internal_delay_ns);
        if arrival > deadline.max(0) {
            self.counters.late += 1;
            return;
        }
        if self.store.contains_key(&t) {
            self.counters.duplicate += 1;
            return;
        }
        let mut samples = vec![Sample::ZERO; shape.samples()];
        if unpack(shape, &datagram[MediaHeader::LEN..], &mut samples).is_err() {
            self.counters.invalid += 1;
            return;
        }
        let c = usize::from(self.shape.channels);
        for (s, frame) in (t..).zip(samples.chunks_exact(c)) {
            self.store
                .insert(s, frame.iter().map(|sample| sample.get()).collect());
        }
        self.counters.received += 1;
        self.first = Some(self.first.map_or(t, |first| first.min(t)));
    }

    /// Presents every frame up to the media time of `now`, and sends every
    /// packet whose last sample's edge has passed.
    fn advance(&mut self, now: Instant, net: &mut dyn Net) {
        let Some(m_now) = self.media_at(now).filter(|_| self.clock.time_valid()) else {
            self.next_present = None;
            self.next_packet = None;
            return;
        };
        if self.control & regs::RX_ENABLE != 0 {
            self.present_until(m_now);
        }
        if self.control & regs::TX_ENABLE != 0 {
            self.send_until(m_now, net);
        }
    }

    fn present_until(&mut self, m_now: u64) {
        let latency = u64::from(self.shape.latency);
        let n = self.n();
        let c = usize::from(self.shape.channels);
        let mut m = self.next_present.unwrap_or(m_now);
        while m <= m_now {
            let t = m.saturating_sub(latency);
            let (frame, missing) = match self.store.remove(&t) {
                Some(frame) => (frame, false),
                None => (vec![0; c].into_boxed_slice(), true),
            };
            if missing {
                self.counters.missing += 1;
                if t.is_multiple_of(n) && self.first.is_some_and(|first| t >= first) {
                    self.counters.lost += 1;
                }
            }
            let at = self
                .clock
                .instant_at(self.edge_ns(m))
                .unwrap_or(Instant::ZERO);
            self.sink.present(MediaTime(m), &frame, missing, at);
            self.store = self.store.split_off(&t);
            m += 1;
        }
        self.next_present = Some(m);
    }

    fn send_until(&mut self, m_now: u64, net: &mut dyn Net) {
        let n = self.n();
        let (Some(destination), Some(armed), Some(socket)) =
            (self.network.tx, self.armed, self.sockets[0])
        else {
            return;
        };
        let Ok(shape) = PayloadShape::new(self.shape.packet_time, self.shape.channels) else {
            return;
        };
        let mut c = self
            .next_packet
            .unwrap_or_else(|| m_now.next_multiple_of(n));
        let mut datagram = vec![0; shape.datagram_len()];
        let mut samples = vec![Sample::ZERO; shape.samples()];
        while c + n - 1 <= m_now {
            self.counters.source_frames += u32::try_from(n).unwrap_or(0);
            if let Some(generation) = armed.generation(c) {
                for (s, frame) in
                    (c..).zip(samples.chunks_exact_mut(usize::from(self.shape.channels)))
                {
                    for (channel, sample) in (0..).zip(frame.iter_mut()) {
                        let value = self.source.sample(channel, MediaTime(s));
                        *sample = Sample::new(value).unwrap_or(Sample::ZERO);
                    }
                }
                let header = MediaHeader {
                    path: Path::A,
                    generation,
                    flow: armed.flow,
                    timestamp: MediaTime(c),
                };
                datagram[..MediaHeader::LEN].copy_from_slice(&header.encode());
                let packed = pack(shape, &samples, &mut datagram[MediaHeader::LEN..]).is_ok();
                if packed && net.send(socket, destination, &datagram).is_ok() {
                    self.counters.sent += 1;
                } else {
                    self.counters.tx_errors += 1;
                }
            }
            c += n;
        }
        self.next_packet = Some(c);
    }

    /// The host time of the next sample edge at which work is due.
    fn next_wake(&self) -> Option<Instant> {
        let n = self.n();
        let edges = [
            self.next_present
                .filter(|_| self.control & regs::RX_ENABLE != 0)
                .map(|m| m + n - 1),
            self.next_packet
                .filter(|_| self.control & regs::TX_ENABLE != 0)
                .map(|c| c + n - 1),
        ];
        edges
            .into_iter()
            .flatten()
            .min()
            .and_then(|m| self.clock.instant_at(self.edge_ns(m)))
    }
}

/// The engine model, shared between the PS driver (as [`Registers`]),
/// [`WithEngine`] and the test.
#[derive(Clone)]
pub struct SharedEngine(Arc<Mutex<Engine>>);

impl std::fmt::Debug for SharedEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedEngine").finish_non_exhaustive()
    }
}

impl SharedEngine {
    /// An engine of `shape` after reset, on the fabric clock `clock`, whose
    /// media lane takes UDP port `media_port`.
    pub fn new(
        shape: PlShape,
        clock: SharedBridge,
        media_port: u16,
        sink: Box<dyn PlSink>,
        source: Box<dyn PlSource>,
    ) -> Self {
        Self(Arc::new(Mutex::new(Engine {
            shape,
            clock,
            media_port,
            staging: [0; 24],
            control: 0,
            errors: 0,
            network: Network { rx: None, tx: None },
            armed: None,
            counters: PlCounters::default(),
            store: BTreeMap::new(),
            first: None,
            next_present: None,
            next_packet: None,
            sockets: [None; 2],
            sink,
            source,
            refused: 0,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Engine> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The counters.
    pub fn counters(&self) -> PlCounters {
        self.lock().counters
    }

    /// Accesses that the RTL would refuse with SLVERR.
    pub fn refused(&self) -> u64 {
        self.lock().refused
    }

    /// The armed flow.
    pub fn flow(&self) -> Option<FlowId> {
        self.lock().armed.map(|armed| armed.flow)
    }
}

impl Registers for SharedEngine {
    fn read(&mut self, offset: u32) -> u32 {
        self.lock().read(offset)
    }

    fn write(&mut self, offset: u32, value: u32) {
        self.lock().write(offset, value);
    }
}

/// The media driver's net with the MAC media lane: the media sockets'
/// datagrams go to the engine.
pub struct LaneNet<'a> {
    net: &'a mut dyn Net,
    engine: &'a SharedEngine,
}

impl<'a> LaneNet<'a> {
    /// `net` with `engine`'s media lane.
    pub fn new(net: &'a mut dyn Net, engine: &'a SharedEngine) -> Self {
        Self { net, engine }
    }

    fn note_bind(&self, spec: &BindSpec, socket: SocketId) {
        let mut engine = self.engine.lock();
        if let (true, BindAt::Path(path)) = (spec.port == engine.media_port, spec.at) {
            engine.sockets[usize::from(path == Path::B)] = Some(socket);
        }
    }

    fn is_media(&self, socket: SocketId) -> bool {
        self.engine.lock().sockets.contains(&Some(socket))
    }

    /// Gives every datagram of the media sockets that arrived by `until` to
    /// the engine.
    fn drain(&mut self, until: Instant) {
        let sockets = self.engine.lock().sockets;
        let mut buf = vec![0; MAX_DATAGRAM];
        for socket in sockets.into_iter().flatten() {
            while let Ok(Some(received)) = self.net.recv_until(socket, &mut buf, until) {
                self.engine
                    .lock()
                    .receive(&buf[..received.len], received.at);
            }
        }
    }
}

impl Net for LaneNet<'_> {
    fn interfaces(&self) -> Interfaces {
        self.net.interfaces()
    }
    fn link_up(&self, path: Path) -> bool {
        self.net.link_up(path)
    }
    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError> {
        let socket = self.net.bind(spec)?;
        self.note_bind(spec, socket);
        Ok(socket)
    }
    fn bind_with_mapping(
        &mut self,
        spec: &BindSpec,
        clock: &PtpClock,
    ) -> Result<SocketId, NetError> {
        let socket = self.net.bind_with_mapping(spec, clock)?;
        self.note_bind(spec, socket);
        Ok(socket)
    }
    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError> {
        self.net.local_addr(socket)
    }
    fn close(&mut self, socket: SocketId) {
        self.net.close(socket);
    }
    fn send(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<Instant, NetError> {
        self.net.send(socket, to, datagram)
    }
    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        if !self.is_media(socket) {
            return self.net.recv_until(socket, buf, until);
        }
        self.drain(until);
        Ok(None)
    }
    fn drained_until(&self, socket: SocketId) -> Option<Instant> {
        self.net.drained_until(socket)
    }
    fn reader_stats(&self, socket: SocketId) -> Option<ReaderStats> {
        self.net.reader_stats(socket)
    }
    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.net.join(socket, group)
    }
    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.net.leave(socket, group)
    }
    fn memberships(
        &mut self,
        socket: SocketId,
        groups: usize,
    ) -> Result<Box<dyn Memberships>, NetError> {
        self.net.memberships(socket, groups)
    }
    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError> {
        self.net.set_dscp(socket, dscp)
    }
    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError> {
        self.net.set_multicast_ttl(socket, ttl)
    }
}

/// The media driver with the PL media path at its net: [`LaneNet`], and
/// the engine's presentation and sends at the fabric sample edges.
pub struct WithEngine<D> {
    driver: D,
    engine: SharedEngine,
}

impl<D: Driver> WithEngine<D> {
    /// Wraps `driver`, which was built on a [`LaneNet`] of `engine`.
    pub fn new(driver: D, engine: SharedEngine) -> Self {
        Self { driver, engine }
    }
}

impl<D: Driver> Driver for WithEngine<D> {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let wake = self.driver.poll(now, &mut LaneNet::new(net, &self.engine));
        LaneNet::new(net, &self.engine).drain(now);
        let mut engine = self.engine.lock();
        engine.advance(now, net);
        let due = engine.next_wake();
        match (wake, due) {
            (Some(wake), Some(due)) => Some(wake.min(due)),
            (wake, due) => wake.or(due),
        }
    }

    fn period(&self) -> Option<Period> {
        self.driver.period()
    }
}
