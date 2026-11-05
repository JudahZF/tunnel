//! The packet seam of the media driver on the simulated network: what the
//! backend gets, what the CPU path skips, and when the owner changes.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Waker;

use tunnel_media::{Arrival, MediaHeader, pack_test_pattern, test_pattern};
use tunnel_ptp::FrequencyAdjust;
use tunnel_types::{
    ChannelRef, ClockRole, DeviceCounters, DeviceId, DeviceTable, Dscp, EndpointDecl, EndpointId,
    EndpointKind, FlowId, FlowRx, Generation, Instant, Interface, MediaTime, PacketTime, Path,
    PtpTimestamp, RoutePolicy, RxMap, RxStats, SampleRate, SystemConfig, TableVersion,
};

use super::MediaDriver;
use crate::audio::{AudioApp, Block};
use crate::driver::Driver;
use crate::media::handle::MediaHandle;
use crate::media::packet::{Admit, Health, PacketRx, RxBackend, RxCycle, RxPacket};
use crate::media::types::{MediaConfig, MediaStats};
use crate::net::sim::{HostClock, HostId, HostSpec, SimHost, SimNet};
use crate::net::{BindAt, BindSpec, Interfaces, Net, SocketId};
use crate::ptp_clock::{ClockMapping, PtpClockWriter};

const RATE: SampleRate = SampleRate::Hz96000;
const SINK: EndpointId = EndpointId([7; 16]);
const LATENCY: u32 = 144;
/// The first cycle start: PTP time 1 s at host time 0.
const FIRST: u64 = 96_000;
/// The packet backend's counters, which the report adds.
const BACKEND_INVALID: u64 = 5;

/// A datagram as the backend copied it, with the T and the RX half of
/// the held map that judged it.
#[derive(Debug)]
struct Copied {
    bytes: Vec<u8>,
    header: MediaHeader,
    received: Instant,
    mapping: ClockMapping,
    arrival: Arrival,
    map: (MediaTime, FlowRx),
}

#[derive(Debug, Default)]
struct Seen {
    packets: Vec<Copied>,
    cycles: Vec<RxCycle>,
    /// Each app callback: the cycle start and three sink channels.
    blocks: Vec<(MediaTime, [[i32; 12]; 3])>,
    /// The backend reports a fault at the end of each cycle.
    fault: bool,
}

fn lock(seen: &Mutex<Seen>) -> MutexGuard<'_, Seen> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A packet backend that copies what it takes. Allocation is fine in a
/// test.
struct Backend {
    seen: Arc<Mutex<Seen>>,
    admit: Admit,
    keeps: bool,
}

impl PacketRx for Backend {
    fn receive(&mut self, packet: &RxPacket<'_>) -> Admit {
        if self.admit == Admit::Queued {
            lock(&self.seen).packets.push(Copied {
                bytes: packet.datagram.to_vec(),
                header: packet.header,
                received: packet.received,
                mapping: packet.mapping,
                arrival: packet.arrival,
                map: (packet.map.activation(), packet.map.flow().clone()),
            });
        }
        self.admit
    }

    fn cycle(&mut self, cycle: &RxCycle) -> Health {
        let mut seen = lock(&self.seen);
        seen.cycles.push(*cycle);
        if seen.fault {
            Health::Fault
        } else {
            Health::Ready
        }
    }

    fn flow_stats(&mut self, flow: FlowId) -> Option<RxStats> {
        // A full backend gives no values: the CPU receiver's show.
        (self.admit == Admit::Queued).then_some(backend_stats(flow))
    }

    fn counters(&mut self) -> DeviceCounters {
        DeviceCounters {
            invalid: BACKEND_INVALID,
            ..DeviceCounters::default()
        }
    }

    fn keeps_ownership(&self) -> bool {
        self.keeps
    }
}

fn backend_stats(flow: FlowId) -> RxStats {
    RxStats {
        flow,
        received: 42,
        late: 1,
        lost: 2,
        duplicate: 3,
        margin_us: Some(-4),
        more: None,
    }
}

struct App(Arc<Mutex<Seen>>);

impl AudioApp for App {
    fn process(&mut self, block: &mut Block<'_>) {
        let mut samples = [[0; 12]; 3];
        for (channel, out) in (0..3).zip(&mut samples) {
            out.copy_from_slice(block.sink(0, channel).unwrap());
        }
        lock(&self.0).blocks.push((block.time(), samples));
    }
}

fn add_host(net: &SimNet, last: u8) -> HostId {
    net.add_host(HostSpec {
        name: format!("host {last}"),
        interfaces: Interfaces {
            a: Interface {
                address: Ipv4Addr::new(10, 0, 0, last),
                prefix: 24,
            },
            b: None,
        },
        clock: HostClock::default(),
    })
}

/// RX flow `id`: `positions` pairs a position with a sink channel.
fn flow(id: u32, packet_time: PacketTime, channel_count: u16, positions: &[(u16, u16)]) -> FlowRx {
    FlowRx {
        id: FlowId::new(id).unwrap(),
        generation: Generation(0),
        packet_time,
        channel_count,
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
        declared_latency: LATENCY,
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

/// The C2 N12 flow 7 of the first table.
fn first_table() -> DeviceTable {
    table(vec![flow(7, PacketTime::N12, 2, &[(0, 0), (1, 1)])])
}

/// A native datagram of the test pattern of source channels 0 to
/// `channels` − 1.
fn datagram(flow: u32, packet_time: PacketTime, channels: u16, time: u64) -> Vec<u8> {
    let header = MediaHeader {
        path: Path::A,
        generation: Generation(0),
        flow: FlowId::new(flow).unwrap(),
        timestamp: MediaTime(time),
    };
    let mut bytes = header.encode().to_vec();
    let mut payload = vec![0; packet_time.payload_len(channels)];
    let sources: Vec<u16> = (0..channels).collect();
    pack_test_pattern(packet_time, &sources, MediaTime(time), &mut payload).unwrap();
    bytes.extend_from_slice(&payload);
    bytes
}

/// A media driver with a packet backend on host 10.0.0.1, and two senders.
struct Rig {
    net: SimNet,
    driver: MediaDriver,
    handle: MediaHandle,
    view: SimHost,
    senders: Vec<(SimHost, SocketId)>,
    to: SocketAddrV4,
    writer: PtpClockWriter,
    seen: Arc<Mutex<Seen>>,
}

impl Rig {
    fn new(admit: Admit) -> Self {
        Self::with(admit, false)
    }

    /// With a backend that keeps its flows when `keeps`.
    fn with(admit: Admit, keeps: bool) -> Self {
        let net = SimNet::new(5);
        let host = add_host(&net, 1);
        let mut view = net.view(host, Waker::noop().clone());
        let mut writer = PtpClockWriter::new();
        writer.set_time(Instant::ZERO, PtpTimestamp::new(1, 0).unwrap());
        writer.set_valid(true);
        let seen = Arc::default();
        let (driver, mut handle) = MediaDriver::new_with_packet_rx(
            &mut view,
            Waker::noop().clone(),
            MediaConfig {
                port: 0,
                endpoints: vec![EndpointDecl {
                    id: SINK,
                    kind: EndpointKind::Sink,
                    channel_count: 3,
                    label: String::from("sink"),
                    channel_labels: None,
                }],
                max_tx_flows: 0,
                max_rx_flows: 4,
                cut_waker: None,
            },
            writer.reader(),
            Box::new(App(Arc::clone(&seen))),
            Box::new(Backend {
                seen: Arc::clone(&seen),
                admit,
                keeps,
            }),
        )
        .unwrap();
        handle.start(RATE).unwrap();
        let to = view.local_addr(driver.io.sockets[0].unwrap()).unwrap();
        let senders = [2, 3]
            .map(|last| {
                let mut sender = net.view(add_host(&net, last), Waker::noop().clone());
                let socket = sender
                    .bind(&BindSpec {
                        at: BindAt::Path(Path::A),
                        port: 0,
                        dscp: Dscp::CS0,
                        multicast_ttl: NonZeroU8::MIN,
                        dont_fragment: false,
                        wake: false,
                        precise: false,
                        batch: None,
                    })
                    .unwrap();
                (sender, socket)
            })
            .into();
        Self {
            net,
            driver,
            handle,
            view,
            senders,
            to,
            writer,
            seen,
        }
    }

    /// Sends a datagram from sender `from` now; it arrives 20 µs later.
    fn send(
        &mut self,
        from: usize,
        flow: u32,
        packet_time: PacketTime,
        channels: u16,
        time: u64,
    ) -> Vec<u8> {
        let bytes = datagram(flow, packet_time, channels, time);
        let (sender, socket) = &mut self.senders[from];
        sender.send(*socket, self.to, &bytes).unwrap();
        bytes
    }

    /// Delivers every datagram due by virtual time `nanos`, each at its own
    /// time, and moves virtual time to `nanos`.
    fn deliver_to(&self, nanos: u64) {
        while let Some(at) = self.net.next_delivery().filter(|&at| at <= nanos) {
            self.net.set_now(at);
            self.net.deliver_due();
        }
        self.net.set_now(nanos);
    }

    /// [`Self::deliver_to`], then a poll of the media driver.
    fn run_to(&mut self, nanos: u64) {
        self.deliver_to(nanos);
        self.driver.poll(Instant::from_nanos(nanos), &mut self.view);
    }

    /// Runs the cycle that crosses 2 s of media time, and returns its
    /// report.
    fn report(&mut self) -> MediaStats {
        let at = self
            .writer
            .mapping()
            .mono_at(MediaTime(2 * FIRST - 12), RATE)
            .unwrap();
        self.run_to(at.as_nanos());
        self.handle.stats().expect("the cycle crossed a second")
    }
}

/// The seam after `Receiver::receive`: a datagram of a flow that the
/// backend owns and that the receiver accepts reaches it byte for byte,
/// with its original receive timestamp, the mapping captured with it, the
/// arrival from that mapping and the held map that judged it, whatever the
/// sender. The receiver keeps a duplicate and an early copy from it and
/// counts them. A datagram of another flow goes to the CPU receiver only.
/// While the backend owns the table the app never runs, and Status takes
/// the backend's values.
#[test]
fn accepted_owned_datagrams_reach_the_backend_unchanged_with_their_map() {
    let mut rig = Rig::new(Admit::Queued);
    rig.handle
        .commit_with(&first_table(), MediaTime(0), RxBackend::Packet)
        .unwrap();
    rig.run_to(0);
    let sent = [
        rig.send(0, 7, PacketTime::N12, 2, FIRST),
        rig.send(1, 7, PacketTime::N12, 2, FIRST + 12),
    ];
    // A duplicate, and a copy before instant(t0 − N) ([TIME-45]).
    rig.send(1, 7, PacketTime::N12, 2, FIRST);
    rig.send(0, 7, PacketTime::N12, 2, FIRST + 24);
    rig.send(0, 9, PacketTime::N12, 2, FIRST + 12);
    rig.run_to(1_000_000);

    let seen = lock(&rig.seen);
    assert_eq!(seen.packets.len(), 2);
    for (copy, bytes) in seen.packets.iter().zip(&sent) {
        assert_eq!(copy.bytes, *bytes);
        assert_eq!(copy.header, MediaHeader::decode(bytes).unwrap());
        assert_eq!(copy.received, Instant::from_nanos(20_000));
        assert_eq!(copy.mapping, rig.writer.mapping());
        assert_eq!(Some(copy.arrival.time), copy.mapping.ptp(copy.received));
        assert_eq!(copy.arrival.interface, Path::A);
        assert_eq!(copy.map, (MediaTime(0), first_table().rx[0].clone()));
    }
    assert!(seen.blocks.is_empty(), "the app does not run");
    assert_eq!(seen.cycles.len(), 9);
    for (cycle, c) in seen.cycles.iter().zip((FIRST..).step_by(12)) {
        assert_eq!(cycle.start, MediaTime(c));
        assert_eq!(cycle.size, PacketTime::N12);
        assert_eq!(cycle.owner, RxBackend::Packet);
    }
    drop(seen);

    let stats = rig.report();
    let packet = stats.packet.unwrap();
    assert_eq!(packet.owner, RxBackend::Packet);
    assert_eq!(
        (packet.forwarded, packet.full, packet.unmapped, packet.stale),
        (2, 0, 0, 0)
    );
    assert_eq!(packet.switches, 1);
    assert_eq!(stats.rx, [backend_stats(FlowId::new(7).unwrap())]);
    // The CPU receiver counted the unknown flow and the early copy; the
    // backend adds its own.
    assert_eq!(stats.counters.unknown_flow, 1);
    assert_eq!(stats.counters.invalid, 1 + BACKEND_INVALID);
    let media = rig.driver.media.as_deref().unwrap();
    let counters = media
        .receiver
        .flow(FlowId::new(7).unwrap())
        .unwrap()
        .counters();
    assert_eq!((counters.received, counters.duplicate), (2, 1));
    assert!(lock(&rig.seen).blocks.is_empty());
}

/// A backend with no room loses the accepted datagram to the bridge: it
/// is counted, and the CPU does not present it.
#[test]
fn a_full_backend_counts_a_bridge_loss_without_cpu_fallback() {
    let mut rig = Rig::new(Admit::Full);
    rig.handle
        .commit_with(&first_table(), MediaTime(0), RxBackend::Packet)
        .unwrap();
    rig.run_to(0);
    rig.send(0, 7, PacketTime::N12, 2, FIRST + 12);
    rig.run_to(1_000_000);
    let stats = rig.report();
    let packet = stats.packet.unwrap();
    assert_eq!((packet.forwarded, packet.full), (0, 1));
    // The CPU receiver's own values: it judged and accepted the datagram.
    let [rx] = stats.rx.as_slice() else {
        panic!("one flow: {:?}", stats.rx);
    };
    assert_eq!((rx.received, rx.late, rx.duplicate), (1, 0, 0));
    assert_eq!(stats.counters.unknown_flow, 0);
    assert!(lock(&rig.seen).blocks.is_empty());
}

/// R2-2: the seam counts each datagram that the receiver accepted and
/// kept from the backend: of a flow that the table gives to the CPU, and
/// of every flow while the backend reports a fault.
#[test]
fn accepted_datagrams_that_the_seam_keeps_from_the_backend_are_counted() {
    for (owner, fault) in [(RxBackend::Cpu, false), (RxBackend::Packet, true)] {
        let mut rig = Rig::new(Admit::Queued);
        rig.handle
            .commit_with(&first_table(), MediaTime(0), owner)
            .unwrap();
        lock(&rig.seen).fault = fault;
        rig.run_to(0);
        let before = super::seam_skip_diagnostics();
        rig.send(0, 7, PacketTime::N12, 2, FIRST);
        rig.send(1, 7, PacketTime::N12, 2, FIRST + 12);
        rig.run_to(1_000_000);
        let after = super::seam_skip_diagnostics();
        let skipped: [u64; 3] = std::array::from_fn(|index| after[index] - before[index]);
        assert!(lock(&rig.seen).packets.is_empty());
        assert_eq!(rig.report().packet.unwrap().forwarded, 0);
        assert_eq!(skipped[2], 0, "no_map");
        if fault {
            // No other test reports a fault.
            assert_eq!(skipped[0], 2, "fault");
        } else {
            // Other tests can count CPU-owned datagrams meanwhile.
            assert!(skipped[1] >= 2, "cpu_owned {skipped:?}");
        }
    }
}

/// [TIME-36], [TIME-42]: a datagram keeps the mapping that its reader
/// captured, also when a rate change and a clock step come before the
/// cycle takes it. Whoever owns the flow, it is dropped and counted as a
/// datagram of the old timeline, before the receiver; one of the new
/// timeline is judged with its own mapping and reaches the owner.
#[test]
fn queued_datagrams_keep_their_receive_mapping_across_rate_and_step() {
    for backend in [RxBackend::Packet, RxBackend::Cpu] {
        let mut rig = Rig::new(Admit::Queued);
        rig.handle
            .commit_with(&first_table(), MediaTime(0), backend)
            .unwrap();
        rig.run_to(0);
        rig.send(0, 7, PacketTime::N12, 2, FIRST + 12);
        rig.deliver_to(30_000);
        let old = rig.writer.mapping();

        // After the receive, before the dequeue.
        rig.writer
            .set_frequency(Instant::from_nanos(30_000), FrequencyAdjust(100_000_000));
        rig.writer.step(Instant::from_nanos(30_000), 5_000_000);
        let new = rig.writer.mapping();
        assert_ne!(old.rate_ppt, new.rate_ppt);
        assert_eq!(new.steps, old.steps + 1);
        let at = Instant::from_nanos(50_000);
        let time = new.media(at, RATE).unwrap().0 / 12 * 12;
        rig.send(0, 7, PacketTime::N12, 2, time);
        rig.run_to(1_000_000);

        let seen = lock(&rig.seen);
        if backend == RxBackend::Packet {
            let [packet] = seen.packets.as_slice() else {
                panic!("one datagram: {:?}", seen.packets);
            };
            assert_eq!(packet.received, at);
            assert_eq!(packet.mapping, new);
            assert_eq!(Some(packet.arrival.time), new.ptp(at));
        } else {
            assert!(seen.packets.is_empty());
        }
        drop(seen);

        let stats = rig.report();
        let packet = stats.packet.unwrap();
        let [rx] = stats.rx.as_slice() else {
            panic!("one flow: {:?}", stats.rx);
        };
        if backend == RxBackend::Packet {
            assert_eq!((packet.forwarded, packet.stale), (1, 1));
            assert_eq!(*rx, backend_stats(rx.flow));
        } else {
            assert_eq!((packet.forwarded, packet.stale), (0, 1));
            assert_eq!((rx.received, rx.late), (1, 0));
        }
    }
}

/// Ownership by flow ID and timestamp around T: the backend owns the first
/// table; the next table (an N24 flow and an N12 flow, so not a backend
/// layout) goes to the CPU from T, either as committed or by the fallback
/// after a failed arming. Datagrams before T go to the backend, those from
/// T to the CPU receiver, which presents them L later. The receiver judged
/// the backend's flow too, so from T the CPU presents its last samples
/// until the new table's samples start at T + L. The switch is counted.
/// A backend that keeps its flows changes none of it: with a CPU table
/// committed before T the receiver stores the backend's samples too.
#[test]
fn the_owner_switches_by_timestamp_at_t_and_the_cpu_takes_unsupported_layouts() {
    let t = FIRST + 480;
    for (fallback, keeps) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut rig = Rig::with(Admit::Queued, keeps);
        rig.handle
            .commit_with(&first_table(), MediaTime(0), RxBackend::Packet)
            .unwrap();
        rig.run_to(0);
        let next = table(vec![
            flow(8, PacketTime::N24, 2, &[(0, 0), (1, 1)]),
            flow(9, PacketTime::N12, 1, &[(0, 2)]),
        ]);
        if fallback {
            rig.handle
                .commit_with(&next, MediaTime(t), RxBackend::Packet)
                .unwrap();
            rig.handle
                .set_backend(MediaTime(t), RxBackend::Cpu)
                .unwrap();
        } else {
            rig.handle
                .commit_with(&next, MediaTime(t), RxBackend::Cpu)
                .unwrap();
        }
        let end = t + 2 * u64::from(LATENCY) + 48;
        // Every source sends each packet at its timestamp.
        for time in (FIRST + 12..end).step_by(12) {
            let nanos = (time - FIRST) * 1_000_000_000 / FIRST;
            rig.run_to(nanos);
            rig.send(0, 7, PacketTime::N12, 2, time);
            if time >= t {
                rig.send(0, 9, PacketTime::N12, 1, time);
                if time % 24 == 0 {
                    rig.send(1, 8, PacketTime::N24, 2, time);
                }
            }
        }
        rig.run_to((end - FIRST) * 1_000_000_000 / FIRST);

        let seen = lock(&rig.seen);
        let forwarded: Vec<_> = seen
            .packets
            .iter()
            .map(|copy| (copy.header.flow.get(), copy.header.timestamp.0))
            .collect();
        let expected: Vec<_> = (FIRST + 12..t).step_by(12).map(|time| (7, time)).collect();
        assert_eq!(forwarded, expected);
        for cycle in &seen.cycles {
            let owner = if cycle.start.0 < t {
                RxBackend::Packet
            } else {
                RxBackend::Cpu
            };
            assert_eq!(cycle.owner, owner, "cycle {:?}", cycle.start);
        }
        assert_eq!(seen.blocks.first().map(|block| block.0), Some(MediaTime(t)));
        let mut checked = 0;
        for (c, samples) in &seen.blocks {
            for offset in 0..12 {
                let p = c.0 + offset as u64;
                let got = samples.map(|channel| channel[offset]);
                let time = MediaTime(p - u64::from(LATENCY));
                let pair = [test_pattern(0, time).get(), test_pattern(1, time).get()];
                // Flow 9 has only sink channel 2, from T.
                let expected = if time.0 >= t {
                    [pair[0], pair[1], test_pattern(0, time).get()]
                } else {
                    [pair[0], pair[1], 0]
                };
                assert_eq!(got, expected, "presentation time {p}");
                checked += usize::from(p >= t + u64::from(LATENCY));
            }
        }
        assert!(checked >= 48, "{checked} frames of the new table checked");
        drop(seen);

        let stats = rig.report();
        let packet = stats.packet.unwrap();
        assert_eq!(packet.owner, RxBackend::Cpu);
        assert_eq!(packet.switches, 2);
        // Flow 7 from T is not in the new table.
        assert!(stats.counters.unknown_flow > 0);
    }
}
