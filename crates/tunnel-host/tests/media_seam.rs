//! The judge seam of the media driver: the CPU receiver judges the flows
//! that a packet backend owns, and only accepted datagrams reach it, with
//! the held map that judged them. A scripted network gives each datagram
//! its reader stamp and the time that it becomes readable, so batched
//! readers with a drain watermark can be modelled.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Waker;
use std::time::Duration;

use tunnel_host::audio::{AudioApp, Block};
use tunnel_host::driver::Driver;
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::packet::{
    Admit, Cadence, Health, PacketRx, PacketStats, RxBackend, RxCycle, RxPacket,
};
use tunnel_host::media::types::{ArrivalOffset, MediaConfig, MediaStats};
use tunnel_host::net::{
    BatchSpec, BindSpec, Interfaces, Memberships, Net, NetError, Received, SocketId,
};
use tunnel_host::ptp_clock::{ClockMapping, PtpClock, PtpClockWriter};
use tunnel_media::{MediaHeader, pack_test_pattern};
use tunnel_types::{
    ChannelRef, ClockRole, DeviceCounters, DeviceId, DeviceTable, Dscp, EndpointDecl, EndpointId,
    EndpointKind, FlowId, FlowRx, Generation, Instant, Interface, MediaTime, PacketTime, Path,
    PtpTimestamp, RoutePolicy, RxMap, RxStats, SampleRate, SystemConfig, TableVersion,
};

const RATE: SampleRate = SampleRate::Hz96000;
const SINK: EndpointId = EndpointId([7; 16]);
const LATENCY: u64 = 144;
const SLOT: u64 = 12;
/// Media time at host time 0: PTP 1.9 s, so the report that crosses 2 s
/// comes after 100 ms.
const FIRST: u64 = 182_400;
const REPORT_AT: Instant = Instant::from_nanos(100_000_000);
const SOCKET: SocketId = SocketId(1);
const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const FROM: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5004);
const BATCH: BatchSpec = BatchSpec {
    period: Duration::from_millis(1),
    guard: Duration::from_micros(200),
};

/// A media datagram as the network holds it.
#[derive(Clone, Debug)]
struct Datagram {
    /// The reader's receive timestamp.
    stamp: Instant,
    /// When a reader can first take it.
    ready: Instant,
    /// The mapping captured with the stamp.
    mapping: ClockMapping,
    bytes: Vec<u8>,
}

/// One host with path A only and one media socket. A datagram becomes
/// readable at its `ready` time, by [`Self::release`].
#[derive(Debug, Default)]
struct ScriptNet {
    /// Not yet readable, in stamp order; `ready` never decreases.
    pending: VecDeque<Datagram>,
    /// Readable, in stamp order.
    ring: VecDeque<Datagram>,
    /// The media socket's bind.
    spec: Option<BindSpec>,
    captures: bool,
    /// What [`Net::drained_until`] reports for the media socket.
    watermark: Option<Instant>,
}

impl ScriptNet {
    fn release(&mut self, at: Instant) {
        while let Some(datagram) = self.pending.pop_front_if(|datagram| datagram.ready <= at) {
            self.ring.push_back(datagram);
        }
    }
}

#[derive(Debug)]
struct NoGroups;

impl Memberships for NoGroups {
    fn join(&mut self, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }

    fn leave(&mut self, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }
}

impl Net for ScriptNet {
    fn interfaces(&self) -> Interfaces {
        Interfaces {
            a: Interface {
                address: ADDRESS,
                prefix: 24,
            },
            b: None,
        }
    }

    fn link_up(&self, _: Path) -> bool {
        true
    }

    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError> {
        self.spec = Some(*spec);
        Ok(SOCKET)
    }

    fn bind_with_mapping(&mut self, spec: &BindSpec, _: &PtpClock) -> Result<SocketId, NetError> {
        self.captures = true;
        self.bind(spec)
    }

    fn local_addr(&self, _: SocketId) -> Result<SocketAddrV4, NetError> {
        Ok(SocketAddrV4::new(ADDRESS, 5004))
    }

    fn close(&mut self, _: SocketId) {}

    fn send(&mut self, _: SocketId, _: SocketAddrV4, _: &[u8]) -> Result<Instant, NetError> {
        Ok(Instant::ZERO)
    }

    fn recv_until(
        &mut self,
        _: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        let Some(datagram) = self.ring.pop_front_if(|datagram| datagram.stamp <= until) else {
            return Ok(None);
        };
        buf[..datagram.bytes.len()].copy_from_slice(&datagram.bytes);
        Ok(Some(Received {
            len: datagram.bytes.len(),
            from: FROM,
            at: datagram.stamp,
            path: Some(Path::A),
            dscp: None,
            mapping: self.captures.then_some(datagram.mapping),
        }))
    }

    fn join(&mut self, _: SocketId, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }

    fn leave(&mut self, _: SocketId, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }

    fn memberships(&mut self, _: SocketId, _: usize) -> Result<Box<dyn Memberships>, NetError> {
        Ok(Box::new(NoGroups))
    }

    fn set_dscp(&mut self, _: SocketId, _: Dscp) -> Result<(), NetError> {
        Ok(())
    }

    fn set_multicast_ttl(&mut self, _: SocketId, _: NonZeroU8) -> Result<(), NetError> {
        Ok(())
    }

    fn drained_until(&self, _: SocketId) -> Option<Instant> {
        self.watermark
    }
}

/// What the backend saw, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Packet {
        flow: u32,
        timestamp: u64,
        path: Path,
        stamp: Instant,
        /// T, the RX half and the presentation start of the selected map,
        /// and the start of its first entry.
        map: (MediaTime, FlowRx, MediaTime, MediaTime),
    },
    Cycle(RxCycle),
}

/// A backend that records what it sees.
struct Recorder {
    events: Arc<Mutex<Vec<Event>>>,
    cadence: Cadence,
}

fn lock(events: &Mutex<Vec<Event>>) -> MutexGuard<'_, Vec<Event>> {
    events.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PacketRx for Recorder {
    fn receive(&mut self, packet: &RxPacket<'_>) -> Admit {
        lock(&self.events).push(Event::Packet {
            flow: packet.header.flow.get(),
            timestamp: packet.header.timestamp.0,
            path: packet.header.path,
            stamp: packet.received,
            map: (
                packet.map.activation(),
                packet.map.flow().clone(),
                packet.map.presentation_start(),
                packet.map.entry_start(0),
            ),
        });
        Admit::Queued
    }

    fn cycle(&mut self, cycle: &RxCycle) -> Health {
        lock(&self.events).push(Event::Cycle(*cycle));
        Health::Ready
    }

    fn flow_stats(&mut self, _: FlowId) -> Option<RxStats> {
        None
    }

    fn counters(&mut self) -> DeviceCounters {
        DeviceCounters::default()
    }

    fn cadence(&self) -> Cadence {
        self.cadence
    }

    /// It never faults and the tests give it no CPU table: the receiver
    /// judges its flows without storing their samples.
    fn keeps_ownership(&self) -> bool {
        true
    }
}

struct Silent;

impl AudioApp for Silent {
    fn process(&mut self, _: &mut Block<'_>) {}
}

fn flow(id: u32, generation: u16, latency: u64, positions: &[(u16, u16)]) -> FlowRx {
    FlowRx {
        id: FlowId::new(id).unwrap(),
        generation: Generation(generation),
        packet_time: PacketTime::N12,
        channel_count: 2,
        map: positions
            .iter()
            .map(|&(position, channel)| RxMap {
                position,
                sink: ChannelRef {
                    endpoint: SINK,
                    channel,
                },
            })
            .collect(),
        declared_latency: u32::try_from(latency).unwrap(),
        sender: DeviceId([2; 8]),
        group_a: None,
        group_b: None,
        protect: None,
    }
}

fn table(rx: Vec<FlowRx>) -> DeviceTable {
    DeviceTable {
        version: TableVersion::default(),
        tx: Vec::new(),
        rx,
        active_endpoints: Vec::new(),
        clock_role: ClockRole {
            priority1: ClockRole::PRIORITY1_MASTER_CAPABLE,
            priority2: ClockRole::PRIORITY2_DEFAULT,
        },
        system_config: SystemConfig::defaults(RATE),
        route_policy: RoutePolicy::Open,
        protection: tunnel_types::ProtectGroups::none(),
    }
}

/// The C2 N12 L144 flow 7 of generation 0.
fn first_flow() -> FlowRx {
    flow(7, 0, LATENCY, &[(0, 0), (1, 1)])
}

/// A media datagram of 2 channels of the test pattern; `cut` bytes
/// shorter.
fn bytes(flow: u32, generation: u16, path: Path, time: u64, cut: usize) -> Vec<u8> {
    let header = MediaHeader {
        path,
        generation: Generation(generation),
        flow: FlowId::new(flow).unwrap(),
        timestamp: MediaTime(time),
    };
    let mut out = header.encode().to_vec();
    let mut payload = vec![0; PacketTime::N12.payload_len(2)];
    pack_test_pattern(PacketTime::N12, &[0, 1], MediaTime(time), &mut payload).unwrap();
    out.extend_from_slice(&payload);
    out.truncate(out.len() - cut);
    out
}

/// A media driver on a [`ScriptNet`]: CPU-only without a cadence, else
/// with a recording packet backend.
struct Rig {
    net: ScriptNet,
    driver: MediaDriver,
    handle: MediaHandle,
    mapping: ClockMapping,
    events: Arc<Mutex<Vec<Event>>>,
    polls: usize,
}

impl Rig {
    fn new(backend: Option<Cadence>) -> Self {
        let mut net = ScriptNet::default();
        let mut writer = PtpClockWriter::new();
        writer.set_time(Instant::ZERO, PtpTimestamp::new(1, 900_000_000).unwrap());
        writer.set_valid(true);
        let config = MediaConfig {
            port: 5004,
            endpoints: vec![EndpointDecl {
                id: SINK,
                kind: EndpointKind::Sink,
                channel_count: 2,
                label: String::from("sink"),
                channel_labels: None,
            }],
            max_tx_flows: 0,
            max_rx_flows: 4,
            cut_waker: None,
        };
        let events = Arc::default();
        let waker = Waker::noop().clone();
        let (driver, mut handle) = match backend {
            None => MediaDriver::new(&mut net, waker, config, writer.reader(), Box::new(Silent)),
            Some(cadence) => MediaDriver::new_with_packet_rx(
                &mut net,
                waker,
                config,
                writer.reader(),
                Box::new(Silent),
                Box::new(Recorder {
                    events: Arc::clone(&events),
                    cadence,
                }),
            ),
        }
        .unwrap();
        handle.start(RATE).unwrap();
        Self {
            net,
            driver,
            handle,
            mapping: writer.mapping(),
            events,
            polls: 0,
        }
    }

    /// The host time of media time `time`.
    fn at(&self, time: u64) -> Instant {
        self.mapping.mono_at(MediaTime(time), RATE).unwrap()
    }

    /// Queues datagrams with the mapping captured with their stamps. Each
    /// becomes readable at its stamp plus its delay, in stamp order with
    /// the datagrams already queued.
    fn script(&mut self, script: Vec<(Instant, Duration, Vec<u8>)>, mapping: ClockMapping) {
        let pending = &mut self.net.pending;
        pending.extend(script.into_iter().map(|(stamp, delay, bytes)| Datagram {
            stamp,
            ready: stamp.saturating_add(delay),
            mapping,
            bytes,
        }));
        pending
            .make_contiguous()
            .sort_by_key(|datagram| datagram.stamp);
        let mut ready = Instant::ZERO;
        for datagram in pending {
            ready = ready.max(datagram.ready);
            datagram.ready = ready;
        }
    }

    fn poll(&mut self, now: Instant) -> Instant {
        self.polls += 1;
        self.driver.poll(now, &mut self.net).unwrap()
    }

    /// One read per datagram: each is readable at once, and the driver
    /// wakes at its own deadlines up to `end`.
    fn run(&mut self, end: Instant) {
        let mut now = Instant::ZERO;
        while now <= end {
            self.net.release(now);
            now = self.poll(now);
        }
    }

    /// Batched readers: a drain starts every [`BATCH`] period, `late` after
    /// its grid point, takes what is readable, publishes its start less the
    /// guard when `publish`, and wakes the driver. The driver's own
    /// deadlines wake it too.
    fn run_batched(&mut self, end: Instant, publish: bool, mut late: impl FnMut() -> Duration) {
        if publish {
            self.net.watermark = Some(Instant::ZERO);
        }
        let mut timer = Instant::ZERO;
        let mut grid = Instant::ZERO.saturating_add(BATCH.period);
        let mut drain = grid.saturating_add(late());
        loop {
            let now = timer.min(drain);
            if now > end {
                break;
            }
            if drain <= timer {
                self.net.release(drain);
                if publish {
                    self.net.watermark = Some(before(drain, BATCH.guard));
                }
                grid = grid.saturating_add(BATCH.period);
                drain = grid.saturating_add(late());
            }
            timer = self.poll(now);
        }
    }

    fn events(&self) -> Vec<Event> {
        lock(&self.events).clone()
    }

    fn report(&mut self) -> MediaStats {
        self.handle.stats().expect("the run crossed a second")
    }
}

/// `at` less `duration`, or zero.
fn before(at: Instant, duration: Duration) -> Instant {
    let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
    Instant::from_nanos(at.as_nanos().saturating_sub(nanos))
}

/// Slot `k` of flow 7: its timestamp, and an in-time stamp for it.
fn slot(rig: &Rig, k: u64) -> (u64, Instant) {
    let t = FIRST + SLOT * k;
    (t, rig.at(t).saturating_add(Duration::from_micros(30)))
}

/// The slots of flow 7 that the scripts send in time to the end of a run.
const SLOTS: u64 = 780;

/// A small deterministic generator (xorshift64).
struct Noise(u64);

impl Noise {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn micros(&mut self, limit: u64) -> Duration {
        Duration::from_micros(self.below(limit))
    }
}

/// Flow 7: for 40 ms every disposition, A/B copies, and slots with no
/// valid copy; then one copy per slot. Returns the script and the slots
/// that must count as lost.
fn mixed_script(rig: &Rig) -> (Vec<(Instant, Duration, Vec<u8>)>, u64) {
    let mut noise = Noise(0x5eed_1234_abcd_0001);
    let mut script = Vec::new();
    let mut lost = 0;
    let mut push = |stamp: Instant, bytes| script.push((stamp, Duration::ZERO, bytes));
    for k in 0..SLOTS {
        let (t, _) = slot(rig, k);
        let a = bytes(7, 0, Path::A, t, 0);
        let in_time = rig
            .at(t)
            .saturating_add(Duration::from_micros(30 + noise.below(200)));
        // The first slots start the lost decisions with an accepted copy.
        let kind = if (2..320).contains(&k) {
            noise.below(12)
        } else {
            0
        };
        match kind {
            // Lost: no copy, or only copies that fail drop rule steps 5, 7 or 8.
            1 => lost += 1,
            2 => {
                push(in_time, bytes(7, 1, Path::A, t, 0));
                lost += 1;
            }
            3 => {
                push(in_time, bytes(7, 0, Path::A, t, 3));
                lost += 1;
            }
            4 => {
                push(before(rig.at(t - SLOT), Duration::from_micros(20)), a);
                lost += 1;
            }
            // Late, within 2 L: seen, so not lost.
            5 => {
                let late = noise.micros(400) + Duration::from_micros(1);
                push(rig.at(t + LATENCY).saturating_add(late), a);
            }
            // Just in time.
            6 => push(before(rig.at(t + LATENCY), noise.micros(60)), a),
            // A and B copies: one accepted, one duplicate.
            7 | 8 => {
                push(in_time, a);
                push(
                    in_time.saturating_add(noise.micros(300)),
                    bytes(7, 0, Path::B, t, 0),
                );
            }
            // An unknown flow and a misaligned timestamp beside the slot.
            9 => {
                push(in_time, a);
                push(in_time, bytes(9, 0, Path::A, t, 0));
                push(in_time, bytes(7, 0, Path::A, t + 1, 0));
            }
            _ => push(in_time, a),
        }
    }
    (script, lost)
}

fn counters(stats: &MediaStats) -> (Vec<RxStats>, DeviceCounters) {
    (stats.rx.clone(), stats.counters)
}

/// Judge equivalence: the same datagrams give the same per-flow counters
/// and margins and the same device counters whether the CPU owns the flow
/// or a packet backend does. Loss runs while the backend owns the flow,
/// and every accepted datagram reaches the backend once.
#[test]
fn the_judged_seam_counts_as_the_cpu_path_and_loss_runs_while_owned() {
    let mut cpu = Rig::new(None);
    let mut judged = Rig::new(Some(Cadence::default()));
    let (script, lost) = mixed_script(&cpu);
    assert!(lost > 20, "{lost} lost slots in the script");
    for (rig, owner) in [(&mut cpu, RxBackend::Cpu), (&mut judged, RxBackend::Packet)] {
        rig.handle
            .commit_with(&table(vec![first_flow()]), MediaTime(0), owner)
            .unwrap();
        rig.script(script.clone(), rig.mapping);
        rig.run(REPORT_AT);
    }
    let (cpu_stats, judged_stats) = (cpu.report(), judged.report());
    assert_eq!(counters(&judged_stats), counters(&cpu_stats));

    let [rx] = cpu_stats.rx.as_slice() else {
        panic!("one flow: {:?}", cpu_stats.rx);
    };
    assert_eq!(rx.lost, lost);
    assert!(
        rx.received > 600 && rx.late > 0 && rx.duplicate > 0,
        "{rx:?}"
    );
    assert!(rx.margin_us.is_some(), "{rx:?}");
    let device = cpu_stats.counters;
    assert!(device.invalid > 0 && device.unknown_flow > 0 && device.wrong_generation > 0);

    let packet = judged_stats.packet.unwrap();
    let forwarded = judged
        .events()
        .iter()
        .filter(|event| matches!(event, Event::Packet { .. }))
        .count();
    assert_eq!(
        packet,
        PacketStats {
            owner: RxBackend::Packet,
            forwarded: rx.received,
            full: 0,
            unmapped: 0,
            stale: 0,
            switches: 1,
        }
    );
    assert_eq!(u64::try_from(forwarded).unwrap(), rx.received);
}

/// [TIME-36], F3: a datagram of a packet-owned flow whose captured mapping
/// belongs to another timeline is dropped and counted before the judge: it
/// neither reaches the backend nor marks its slot, so a later valid copy
/// is accepted, and a slot with only stale copies is lost.
#[test]
fn stale_steps_are_dropped_and_counted_before_the_judge() {
    let mut rig = Rig::new(Some(Cadence::default()));
    rig.handle
        .commit_with(&table(vec![first_flow()]), MediaTime(0), RxBackend::Packet)
        .unwrap();
    let mapping = rig.mapping;
    let stale = ClockMapping {
        steps: mapping.steps + 1,
        ..mapping
    };
    // Slot 1 has only a stale copy; slot 2 a stale A copy before a
    // fresh B copy. Every other slot has a fresh A copy.
    let copy = |k: u64, path, delta: u64| {
        let (t, stamp) = slot(&rig, k);
        (
            stamp.saturating_add(Duration::from_micros(delta)),
            Duration::ZERO,
            bytes(7, 0, path, t, 0),
        )
    };
    let fresh = (0..SLOTS)
        .filter(|&k| k != 1)
        .map(|k| copy(k, if k == 2 { Path::B } else { Path::A }, 10))
        .collect();
    let old = vec![copy(1, Path::A, 0), copy(2, Path::A, 0)];
    rig.script(fresh, mapping);
    rig.script(old, stale);
    rig.run(REPORT_AT);

    let forwarded: Vec<_> = rig
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Packet {
                timestamp, path, ..
            } => Some((timestamp, path)),
            Event::Cycle(_) => None,
        })
        .take(3)
        .collect();
    assert_eq!(
        forwarded,
        [
            (FIRST, Path::A),
            (FIRST + 2 * SLOT, Path::B),
            (FIRST + 3 * SLOT, Path::A)
        ]
    );
    let stats = rig.report();
    let packet = stats.packet.unwrap();
    let [rx] = stats.rx.as_slice() else {
        panic!("one flow: {:?}", stats.rx);
    };
    assert_eq!((packet.stale, packet.forwarded), (2, rx.received));
    assert_eq!((rx.received, rx.lost, rx.duplicate), (SLOTS - 1, 1, 0));
}

/// F7: each accepted datagram carries the receiver's held map for its
/// timestamp. Around a commit at T that changes the generation, the map
/// and L, datagrams before T carry the first map and those from T the new
/// one, with the presentation start of [TIME-41].
#[test]
fn each_packet_carries_the_held_map_that_judged_it_around_t() {
    let t = FIRST + 960;
    let next = flow(7, 1, 192, &[(0, 1), (1, 0)]);
    let mut rig = Rig::new(Some(Cadence::default()));
    rig.handle
        .commit_with(&table(vec![first_flow()]), MediaTime(0), RxBackend::Packet)
        .unwrap();
    // The first table is current before the next commit comes.
    rig.run(Instant::ZERO);
    rig.handle
        .commit_with(&table(vec![next.clone()]), MediaTime(t), RxBackend::Packet)
        .unwrap();
    let script = [t - 2 * SLOT, t - SLOT, t, t + SLOT]
        .into_iter()
        .map(|time| {
            let generation = u16::from(time >= t);
            let stamp = rig.at(time).saturating_add(Duration::from_micros(30));
            (
                stamp,
                Duration::ZERO,
                bytes(7, generation, Path::A, time, 0),
            )
        })
        .collect();
    rig.script(script, rig.mapping);
    rig.run(rig.at(t + 4 * LATENCY));

    let maps: Vec<_> = rig
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Packet { timestamp, map, .. } => Some((timestamp, map)),
            Event::Cycle(_) => None,
        })
        .collect();
    let old = (
        MediaTime(0),
        first_flow(),
        MediaTime(LATENCY),
        MediaTime(LATENCY),
    );
    let new = (MediaTime(t), next, MediaTime(t + 192), MediaTime(t + 192));
    assert_eq!(
        maps,
        [
            (t - 2 * SLOT, old.clone()),
            (t - SLOT, old),
            (t, new.clone()),
            (t + SLOT, new)
        ]
    );
}

/// Accepted datagrams that reached the backend after the cycle that hands
/// off their first sample: the backend closed that block without them.
fn accepted_after_close(events: &[Event]) -> usize {
    let mut last = None;
    let mut count = 0;
    for event in events {
        match event {
            Event::Cycle(cycle) => last = Some(cycle.start.0),
            Event::Packet { timestamp, .. } => {
                count += usize::from(last.is_some_and(|start| start >= timestamp + LATENCY));
            }
        }
    }
    count
}

/// Sem S1/F1: batched readers make datagrams readable 0 to 1.5 ms after
/// their stamp. With the drain watermark and a timer wake every 8 cycles,
/// the backend sees the same packets and cycles in the same order as with
/// one read per datagram and a wake per cycle, so nothing is accepted
/// after its block closed, and the counters match. Without the watermark
/// the same readers do produce accepted-after-close datagrams. The driver
/// does not spin while a due cycle waits for a drain.
#[test]
fn the_drain_watermark_keeps_batched_cycles_identical_to_per_datagram_reads() {
    let batched = Cadence {
        wake_cycles: NonZeroU8::new(8).unwrap(),
        batch: Some(BATCH),
    };
    let mut reference = Rig::new(Some(Cadence::default()));
    let mut watermark = Rig::new(Some(batched));
    let mut blind = Rig::new(Some(batched));
    let (script, _) = mixed_script(&reference);
    let end = REPORT_AT.saturating_add(Duration::from_millis(2));
    // Readable up to 150 µs (less than the guard) after the stamp, in order.
    let mut noise = Noise(0x0dd_ba11);
    let delayed: Vec<_> = script
        .into_iter()
        .map(|(stamp, _, bytes)| (stamp, noise.micros(150), bytes))
        .collect();
    for rig in [&mut reference, &mut watermark, &mut blind] {
        rig.handle
            .commit_with(&table(vec![first_flow()]), MediaTime(0), RxBackend::Packet)
            .unwrap();
        rig.script(delayed.clone(), rig.mapping);
    }
    let spec = |rig: &Rig| rig.net.spec.map(|spec| (spec.wake, spec.batch));
    assert_eq!(spec(&reference), Some((false, None)));
    assert_eq!(spec(&watermark), Some((true, Some(BATCH))));

    reference
        .net
        .pending
        .iter_mut()
        .for_each(|datagram| datagram.ready = datagram.stamp);
    reference.run(REPORT_AT);
    // Drains start up to 350 µs late: stamp to drain is 0 to 1.5 ms.
    let mut noise = Noise(0xfeed);
    watermark.run_batched(end, true, || noise.micros(350));
    let mut noise = Noise(0xfeed);
    blind.run_batched(end, false, || noise.micros(350));

    // The batched run stops a drain later; compare the first 95 ms.
    let cut = |rig: &Rig| -> Vec<Event> {
        rig.events()
            .into_iter()
            .take_while(
                |event| !matches!(event, Event::Cycle(cycle) if cycle.start.0 >= FIRST + 9_120),
            )
            .collect()
    };
    let expected = cut(&reference);
    assert!(expected.len() > 1_000, "{} events", expected.len());
    assert_eq!(accepted_after_close(&expected), 0);
    assert_eq!(cut(&watermark), expected);
    assert_eq!(accepted_after_close(&watermark.events()), 0);
    assert!(
        accepted_after_close(&blind.events()) > 0,
        "the check sees the hazard"
    );
    assert_eq!(counters(&watermark.report()), counters(&reference.report()));
    // About one drain wake and one timer wake per drain period.
    assert!(
        watermark.polls <= 3 * 102,
        "{} polls in 102 ms",
        watermark.polls
    );
}

/// One early-drop run (W16): flow 7 slots sent by the sender at
/// instant(t0), on the wire 100 µs later. The receiver's PTP time is
/// `behind` the sender's, so the wire time reads `100 µs − behind` after
/// the receiver's instant(t0). The reader stamp is that plus
/// `stamp_delay`; the datagram is readable 0–150 µs after its stamp.
#[derive(Debug, PartialEq, Eq)]
struct EarlyRun {
    /// `invalid` counter: here only `Invalid::Early`.
    early: u64,
    lost: u64,
    received: u64,
    offset: Option<ArrivalOffset>,
}

fn early_run(
    batched: bool,
    behind_us: u64,
    stamp_delay: &mut dyn FnMut() -> Duration,
    drain_late_us: u64,
) -> EarlyRun {
    let transit = Duration::from_micros(100);
    let (mut rig, owner) = if batched {
        let cadence = Cadence {
            wake_cycles: NonZeroU8::new(8).unwrap(),
            batch: Some(BATCH),
        };
        (Rig::new(Some(cadence)), RxBackend::Packet)
    } else {
        (Rig::new(None), RxBackend::Cpu)
    };
    rig.handle
        .commit_with(&table(vec![first_flow()]), MediaTime(0), owner)
        .unwrap();
    let mut ready = Noise(0x5eed);
    let script = (0..SLOTS)
        .map(|k| {
            let t = FIRST + SLOT * k;
            let wire = before(
                rig.at(t).saturating_add(transit),
                Duration::from_micros(behind_us),
            );
            let stamp = wire.saturating_add(stamp_delay());
            (stamp, ready.micros(150), bytes(7, 0, Path::A, t, 0))
        })
        .collect();
    rig.script(script, rig.mapping);
    if batched {
        let mut late = Noise(0xfeed);
        rig.run_batched(
            REPORT_AT.saturating_add(Duration::from_millis(2)),
            true,
            || late.micros(drain_late_us.max(1)),
        );
    } else {
        rig.run(REPORT_AT);
    }
    let stats = rig.report();
    let (lost, received) = stats.rx.first().map_or((0, 0), |rx| (rx.lost, rx.received));
    EarlyRun {
        early: stats.counters.invalid,
        lost,
        received,
        offset: stats.arrival_offset,
    }
}

/// Stamp delays after the wire time: a kernel stamp without NAPI
/// deferral (0–50 µs), a kernel stamp with `gro_flush_timeout` 500 µs
/// (0–640 µs), and a user-space stamp after the wake and a drain (CPU path
/// on a loaded board: the deferral wait and 0–1.5 ms).
#[derive(Clone, Copy, Debug)]
enum Stamp {
    Kernel,
    Deferred,
    User,
}

fn delays(model: Stamp) -> impl FnMut() -> Duration {
    let mut noise = Noise(0xabc);
    move || match model {
        Stamp::Kernel => noise.micros(50),
        Stamp::Deferred => noise.micros(640),
        Stamp::User => noise.micros(640) + noise.micros(1_500),
    }
}

/// B0 (W16 reproduction A): a receiver PTP time behind the sender's by
/// more than the early slack N marks normal datagrams early ([TIME-45]),
/// and earlier (better) stamps give more of them. The seam's drain lag
/// changes no disposition, a receiver clock within the slack gives none
/// with any stamp, and `arrival_offset` reads the bias directly.
#[test]
fn early_drops_follow_the_receiver_clock_not_the_seam() {
    for behind in [0_u64, 150, 250, 400] {
        let short = early_run(true, behind, &mut delays(Stamp::Kernel), 50);
        let long = early_run(true, behind, &mut delays(Stamp::Kernel), 350);
        let deferred = early_run(true, behind, &mut delays(Stamp::Deferred), 350);
        let user = early_run(false, behind, &mut delays(Stamp::User), 0);
        assert_eq!(short, long, "early must not depend on the drain lag");
        if behind <= 150 {
            assert_eq!(
                (long.early, deferred.early, user.early),
                (0, 0, 0),
                "no early drops with a clock in the slack ({behind} µs behind)"
            );
        } else {
            assert!(
                long.early > deferred.early && deferred.early > user.early,
                "earlier stamps, more early: {long:?} {deferred:?} {user:?}"
            );
            assert!(long.lost > 0 && long.lost <= long.early, "{long:?}");
        }
        // Kernel stamps: arrival − instant(t0) = 100 µs − behind + 0..50 µs
        // (the first slots start at host time 0, so only the minimum is
        // exact).
        let offset = long.offset.expect("datagrams with a media header");
        let base = 100_000 - i64::try_from(behind).unwrap() * 1_000;
        assert!(
            (base - 1_000..base + 50_000).contains(&offset.min_ns),
            "{behind} µs behind: {offset:?}"
        );
        assert!(user.offset.is_some_and(|user| user.max_ns > offset.max_ns));
    }
}
