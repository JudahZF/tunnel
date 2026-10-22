//! The hardware class (09 section 5.1) in a simulated system: a
//! hardware-class device and a host-class device.
//!
//! The hardware-class device runs the board's drivers on models of its PL
//! (`tunnel_device::hardware`): its PTP driver gets MAC timestamps from the
//! MAC model and steers the fabric clock model through the bridge driver;
//! its committed flows program the PL media engine model through the
//! engine driver, and that model receives, presents and sends the media on
//! the fabric clock. Nothing here is board qualification: the models
//! follow the RTL contracts, and the co-simulations check the drivers
//! against the RTL.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tunnel_core::media::test_pattern;
use tunnel_device::{
    Client, ClientError, DeviceConfig, DeviceIndex, DeviceStatus, SimDeviceSpec, SimHardware,
    SimSystem,
};
use tunnel_host::audio::{AudioApp, Block};
use tunnel_host::net::Interfaces;
use tunnel_host::net::sim::{HostClock, Impairment};
use tunnel_host::pl::PlShape;
use tunnel_host::pl::model::{PlSink, PlSource};
use tunnel_routing::master::QueryValue;
use tunnel_types::{
    ClockState, EndpointDecl, EndpointId, EndpointKind, ErrorCode, Instant, Interface,
    LatencyClass, MediaTime, PacketTime, QueryKind, RouteOp, RouteOpKind, RouteRange, SampleRate,
    TxnReply,
};

const RATE: SampleRate = SampleRate::Hz96000;
const CHANNELS: u16 = 2;
/// The host-class declared latency at 96 kHz ([ROUTE-40]): a flow with a
/// host-class member is host class.
const LATENCY: u32 = 144;
/// A PL build for the host-class flow: packet time 12, L = 144.
const SHAPE: PlShape = PlShape {
    channels: CHANNELS,
    packet_time: PacketTime::N12,
    latency: LATENCY,
    rate: RATE,
    internal_delay_ns: 0,
};
/// The hardware-class bound with transparent clocks or direct cables
/// ([TIME-32]).
const BOUND_A_NS: i128 = 500;
const REQUEST: Duration = Duration::from_secs(15);
const SETTLE: Duration = Duration::from_secs(30);

/// Presented samples by media time, one per channel.
type Log = Arc<Mutex<BTreeMap<u64, [i32; 2]>>>;

fn endpoint(n: u8, marker: u8, kind: EndpointKind) -> EndpointDecl {
    EndpointDecl {
        id: EndpointId([n, marker, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        kind,
        channel_count: CHANNELS,
        label: format!("device {n} {kind:?}"),
        channel_labels: None,
    }
}

fn interfaces(n: u8) -> Interfaces {
    Interfaces {
        a: Interface {
            address: [10, 0, 0, n].into(),
            prefix: 24,
        },
        b: None,
    }
}

/// The PL processing domain: it records what the engine presents.
struct Processing(Log);

impl PlSink for Processing {
    fn present(&mut self, time: MediaTime, frame: &[i32], _missing: bool, _at: Instant) {
        self.0.lock().unwrap().insert(time.0, [frame[0], frame[1]]);
    }
}

/// The PL source: the test pattern (10 section 2.4) with channel tags from
/// `first_tag`.
struct Pattern(u16);

impl PlSource for Pattern {
    fn sample(&mut self, channel: u16, time: MediaTime) -> i32 {
        test_pattern(self.0 + channel, time).get()
    }
}

/// The host app: the test pattern on its source, a record of its sink.
struct Probe {
    first_tag: u16,
    log: Log,
}

impl AudioApp for Probe {
    fn process(&mut self, block: &mut Block<'_>) {
        let start = block.time().0;
        for channel in 0..CHANNELS {
            if let Some(samples) = block.source(0, channel) {
                for (time, sample) in (start..).zip(samples.iter_mut()) {
                    *sample = test_pattern(self.first_tag + channel, MediaTime(time)).get();
                }
            }
        }
        let mut log = self.log.lock().unwrap();
        for channel in 0..CHANNELS {
            let Some(samples) = block.sink(1, channel) else {
                continue;
            };
            for (time, &sample) in (start..).zip(samples) {
                log.entry(time).or_default()[usize::from(channel)] = sample;
            }
        }
    }
}

/// One device: its source and sink endpoints, its source tags and what its
/// sink presented.
struct Station {
    device: DeviceIndex,
    source: EndpointDecl,
    sink: EndpointDecl,
    first_tag: u16,
    log: Log,
}

impl Station {
    fn clock(n: u8) -> HostClock {
        HostClock {
            offset: Duration::from_micros(1_700 * u64::from(n)),
            drift_ppb: if n.is_multiple_of(2) { 30_000 } else { -45_000 },
            ..HostClock::default()
        }
    }

    /// A hardware-class device at 10.0.0.`n` whose PL oscillator is
    /// `oscillator_ppb` off its host's.
    fn hardware(sim: &mut SimSystem, n: u8, first_tag: u16, oscillator_ppb: i64) -> Self {
        let (source, sink) = (
            endpoint(n, 1, EndpointKind::Source),
            endpoint(n, 2, EndpointKind::Sink),
        );
        let log = Log::default();
        let config = DeviceConfig::hardware(
            &format!("qubit {n}"),
            interfaces(n),
            SHAPE,
            vec![source.clone(), sink.clone()],
        );
        assert_eq!(config.capabilities.latency_class, LatencyClass::Hardware);
        let spec = SimDeviceSpec {
            config,
            clock: Self::clock(n),
            app: Box::new(tunnel_host::audio::apps::Silence),
        };
        let device = sim
            .add_hardware_device(
                spec,
                SimHardware {
                    shape: SHAPE,
                    oscillator_ppb,
                    sink: Box::new(Processing(Arc::clone(&log))),
                    source: Box::new(Pattern(first_tag)),
                },
            )
            .unwrap();
        Self {
            device,
            source,
            sink,
            first_tag,
            log,
        }
    }

    /// A host library device at 10.0.0.`n`.
    fn host(sim: &mut SimSystem, n: u8, first_tag: u16) -> Self {
        let (source, sink) = (
            endpoint(n, 1, EndpointKind::Source),
            endpoint(n, 2, EndpointKind::Sink),
        );
        let log = Log::default();
        let mut spec = SimDeviceSpec::host(&format!("pc {n}"), [10, 0, 0, n]);
        spec.clock = Self::clock(n);
        spec.config.endpoints = vec![source.clone(), sink.clone()];
        spec.app = Box::new(Probe {
            first_tag,
            log: Arc::clone(&log),
        });
        Self {
            device: sim.add_device(spec).unwrap(),
            source,
            sink,
            first_tag,
            log,
        }
    }

    fn route_to(&self, to: &Self) -> RouteOp {
        RouteOp {
            kind: RouteOpKind::Add,
            range: RouteRange {
                source: self.source.id,
                source_first: 0,
                sink: to.sink.id,
                sink_first: 0,
                count: NonZeroU16::new(CHANNELS).unwrap(),
            },
        }
    }

    /// Asserts that every sample presented from media time `first` on is
    /// `sender`'s pattern exactly `LATENCY` samples later, with no gap, for
    /// at least `samples` samples, and that nothing but silence came
    /// before ([TIME-40], [CONF-10]).
    fn assert_hears(&self, sender: &Self, first: u64, samples: u64) {
        let log = self.log.lock().unwrap();
        let (&last, _) = log.last_key_value().expect("nothing presented");
        assert!(
            last >= first + samples,
            "presented up to {last}, need {}",
            first + samples
        );
        let mut checked = 0;
        for (&time, frame) in log.range(..first + samples) {
            for channel in 0..CHANNELS {
                let expected = if time < first {
                    0
                } else {
                    test_pattern(
                        sender.first_tag + channel,
                        MediaTime(time - u64::from(LATENCY)),
                    )
                    .get()
                };
                assert_eq!(
                    frame[usize::from(channel)],
                    expected,
                    "sample at {time} on channel {channel} (first {first})"
                );
            }
            checked += u64::from(time >= first);
        }
        assert_eq!(checked, samples, "a presentation gap");
    }

    /// Asserts that the last `samples` samples presented are contiguous
    /// and `sender`'s pattern exactly `LATENCY` samples later.
    fn assert_tail_hears(&self, sender: &Self, samples: usize) {
        let log = self.log.lock().unwrap();
        let tail: Vec<_> = log.iter().rev().take(samples).collect();
        assert_eq!(tail.len(), samples);
        for (n, (&time, frame)) in tail.into_iter().enumerate() {
            assert_eq!(
                time + n as u64,
                *log.last_key_value().unwrap().0,
                "a gap at {time}"
            );
            for channel in 0..CHANNELS {
                let expected = test_pattern(
                    sender.first_tag + channel,
                    MediaTime(time - u64::from(LATENCY)),
                );
                assert_eq!(
                    frame[usize::from(channel)],
                    expected.get(),
                    "sample at {time} on channel {channel}"
                );
            }
        }
    }
}

fn follows(status: &DeviceStatus) -> bool {
    status.registered && status.clock == Some(ClockState::Locked)
}

/// Creates the system on `master` and adopts `other`; runs until both
/// settled.
fn system(sim: &mut SimSystem, master: DeviceIndex, other: DeviceIndex) {
    sim.create_system(master, RATE).unwrap();
    sim.adopt(master, other).unwrap();
    let settled = sim.run_until(SETTLE, |sim| {
        sim.status(master).master && follows(&sim.status(other))
    });
    assert!(settled, "the system did not settle");
}

fn query(sim: &mut SimSystem, client: &Client, kind: QueryKind) -> QueryValue {
    sim.wait(client.query(kind, None), REQUEST).unwrap()
}

fn wait_for_endpoints(sim: &mut SimSystem, client: &Client) {
    let mut last = None;
    for _ in 0..40 {
        let value = query(sim, client, QueryKind::Endpoints);
        if let QueryValue::Endpoints(records) = &value
            && records.len() == 4
            && records.iter().all(|r| r.active_host.is_some())
        {
            return;
        }
        last = Some(value);
        sim.run_for(Duration::from_millis(500));
    }
    panic!("the endpoints did not become active: {last:?}");
}

fn route(sim: &mut SimSystem, client: &Client, ops: &[RouteOp]) -> Result<TxnReply, ClientError> {
    for _ in 0..20 {
        match sim.wait(client.route(ops.to_vec()), REQUEST) {
            Err(ClientError::Rejected(error)) if error.code.effective() == ErrorCode::Busy => {
                sim.run_for(Duration::from_millis(500));
            }
            result => return result,
        }
    }
    panic!("the master stayed busy");
}

/// The largest |PTP time of `device` − PTP time of `master`| over `span`,
/// sampled every 100 ms at one virtual time.
fn worst_offset(
    sim: &mut SimSystem,
    master: DeviceIndex,
    device: DeviceIndex,
    span: Duration,
) -> i128 {
    let mut worst = 0;
    for _ in 0..span.as_millis() / 100 {
        sim.run_for(Duration::from_millis(100));
        let offset = sim.ptp_now_ns(device).unwrap() - sim.ptp_now_ns(master).unwrap();
        worst = worst.max(offset.abs());
    }
    worst
}

fn lan(sim: &SimSystem) {
    // A switched LAN with strict priority: little jitter.
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(10),
        jitter: Duration::from_micros(2),
        ..Impairment::LAN
    });
}

/// [TIME-31], [PROF-11]: a host-class master and a hardware-class
/// follower. The follower's fabric clock locks to the master through MAC
/// timestamps and the bridge driver within bound A (on a clean LAN: the
/// simulated master's timestamps are exact, so the offset shows the
/// hardware time base, not jitter); a route from the master's source to
/// the follower's PL sink programs the PL engine, and the engine presents
/// the pattern bit-exact, exactly L samples late on the fabric clock, with
/// no gap, late or lost packet.
#[test]
fn hardware_follower_locks_and_its_pl_presents_bit_exact() {
    let mut sim = SimSystem::new(201);
    sim.net().set_default(Impairment::LAN);
    let pc = Station::host(&mut sim, 1, 20);
    let qubit = Station::hardware(&mut sim, 2, 40, 25_000);
    system(&mut sim, pc.device, qubit.device);

    let pl = sim.pl(qubit.device).unwrap().clone();
    assert!(pl.fabric.time_valid(), "the fabric clock got STATE valid");
    // Locked under a host-class master means within its bound; the servo
    // then converges further.
    sim.run_for(Duration::from_secs(10));
    let worst = worst_offset(&mut sim, pc.device, qubit.device, Duration::from_secs(5));
    println!("hardware follower: worst fabric offset over 5 s {worst} ns");
    assert!(worst < BOUND_A_NS, "fabric offset {worst} ns");
    let counts = pl.timestamps.counts();
    assert!(counts.rx_taken >= 40 && counts.tx_taken >= 20, "{counts:?}");
    assert_eq!(
        (counts.rx_missing, counts.tx_missing, counts.clock_errors),
        (0, 0, 0),
        "{counts:?}"
    );

    let client = sim.device_client(pc.device).unwrap();
    wait_for_endpoints(&mut sim, &client);
    let reply = route(&mut sim, &client, &[pc.route_to(&qubit)]).unwrap();
    assert!(pl.engine.flow().is_some(), "the commit armed the PL engine");
    sim.run_for(Duration::from_secs(3));

    let first = reply.at.0 + u64::from(LATENCY);
    qubit.assert_hears(&pc, first, 2 * u64::from(RATE.hz()));
    let engine = pl.engine.counters();
    println!("hardware follower: PL engine {engine:?}");
    assert!(engine.received >= 16_000, "{engine:?}");
    assert_eq!(
        (engine.late, engine.lost, engine.invalid, engine.duplicate),
        (0, 0, 0, 0)
    );
    assert_eq!(
        (pl.engine.refused(), pl.fabric.refused()),
        (0, 0),
        "a refused access"
    );
    // The status shows the engine's counters for the flow.
    let media = sim.status(qubit.device).media.unwrap();
    assert!(
        media
            .rx
            .iter()
            .any(|flow| flow.received > 0 && flow.lost == 0),
        "{media:?}"
    );
}

/// [ROUTE-14], [PROF-10]: the hardware-class device creates the system and
/// is the master; the host follows its fabric clock. A route from the
/// PL source programs the engine's send settings, and the host presents
/// the PL's pattern bit-exact at L with no gap.
#[test]
fn hardware_master_sends_from_its_pl_bit_exact() {
    let mut sim = SimSystem::new(202);
    lan(&sim);
    let qubit = Station::hardware(&mut sim, 1, 60, -15_000);
    let pc = Station::host(&mut sim, 2, 80);
    system(&mut sim, qubit.device, pc.device);
    assert!(sim.status(qubit.device).master);

    let client = sim.device_client(qubit.device).unwrap();
    wait_for_endpoints(&mut sim, &client);
    let reply = route(&mut sim, &client, &[qubit.route_to(&pc)]).unwrap();
    sim.run_for(Duration::from_secs(3));

    let first = reply.at.0 + u64::from(LATENCY);
    pc.assert_hears(&qubit, first, 2 * u64::from(RATE.hz()));
    let pl = sim.pl(qubit.device).unwrap();
    let engine = pl.engine.counters();
    println!("hardware master: PL engine {engine:?}");
    assert!(engine.sent >= 16_000 && engine.tx_errors == 0, "{engine:?}");
    assert_eq!(
        (pl.engine.refused(), pl.fabric.refused()),
        (0, 0),
        "a refused access"
    );
    let worst = worst_offset(&mut sim, qubit.device, pc.device, Duration::from_secs(2));
    println!("hardware master: worst host offset over 2 s {worst} ns");
}

/// The PL engine has one flow ID for receive and send, so a table with an
/// RX and a TX flow of their own does not stage on the hardware-class
/// device ([PROF-18]: it never runs a table that it cannot run), and the
/// route that needs it is refused.
#[test]
fn a_table_that_the_pl_cannot_run_is_refused() {
    let mut sim = SimSystem::new(203);
    lan(&sim);
    let pc = Station::host(&mut sim, 1, 20);
    let qubit = Station::hardware(&mut sim, 2, 40, 0);
    system(&mut sim, pc.device, qubit.device);
    let client = sim.device_client(pc.device).unwrap();
    wait_for_endpoints(&mut sim, &client);
    let both = [pc.route_to(&qubit), qubit.route_to(&pc)];
    let result = sim.wait(client.route(both.to_vec()), REQUEST);
    println!("both directions: {result:?}");
    assert!(result.is_err(), "{result:?}");
    assert_eq!(sim.pl(qubit.device).unwrap().engine.flow(), None);
}

/// [ROUTE-32]: the PS of the hardware-class device restarts while its PL
/// keeps running, so the fabric clock keeps its time. The device restores
/// its table, which programs the PL engine again, and locks again. Its
/// software mirror takes the running fabric time, so later commits swap at
/// their T: the route is removed and added again, and the PL presents the
/// host's pattern bit-exact again.
#[test]
fn a_ps_restart_restores_the_pl_flow() {
    let mut sim = SimSystem::new(204);
    lan(&sim);
    let pc = Station::host(&mut sim, 1, 20);
    let qubit = Station::hardware(&mut sim, 2, 40, 10_000);
    system(&mut sim, pc.device, qubit.device);
    let client = sim.device_client(pc.device).unwrap();
    wait_for_endpoints(&mut sim, &client);
    let reply = route(&mut sim, &client, &[pc.route_to(&qubit)]).unwrap();
    sim.run_for(Duration::from_secs(2));

    sim.power_off(qubit.device);
    sim.run_for(Duration::from_secs(1));
    sim.power_on(qubit.device, Box::new(tunnel_host::audio::apps::Silence))
        .unwrap();
    assert!(sim.run_until(SETTLE, |sim| follows(&sim.status(qubit.device))));
    sim.run_for(Duration::from_secs(3));

    let table = sim.status(qubit.device).table_version;
    assert_eq!(table.txn, reply.txn, "the restored table");
    assert!(
        sim.pl(qubit.device).unwrap().engine.flow().is_some(),
        "the PL engine is armed again"
    );

    let add = pc.route_to(&qubit);
    let remove = RouteOp {
        kind: RouteOpKind::Remove,
        ..add
    };
    for op in [remove, add] {
        let reply = route(&mut sim, &client, &[op]).unwrap();
        let swapped = sim.run_until(Duration::from_secs(5), |sim| {
            sim.status(qubit.device).table_version.txn == reply.txn
        });
        assert!(swapped, "{op:?} did not swap on the hardware-class device");
    }
    sim.run_for(Duration::from_secs(2));
    qubit.assert_tail_hears(&pc, usize::try_from(RATE.hz()).unwrap());
}
