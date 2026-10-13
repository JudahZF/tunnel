//! Scale and target tests on the simulated network.
//!
//! These tests drive the plan's targets (plan section 01, 10 section 6) and
//! the hard multi-device cases through `SimSystem`, with live audio on
//! every flow:
//!
//! - 128 x 128 channels at 96 kHz between two host-class devices over a
//!   jittery switched LAN ([CONF-14], TM-HOST-01, TM-HOST-02);
//! - A/B redundancy through the failure of path A, then of path B (03);
//! - mixed latency classes: the master builds one flow per class
//!   ([ROUTE-36], [ROUTE-37], [ROUTE-40]);
//! - one transaction that switches routes on three devices at one media
//!   sample T ([ROUTE-53]);
//! - handover and master loss under live audio ([TIME-50], 05 section 5).
//!
//! Every source sends the test pattern of 10 section 2.4 with its own
//! channel tags, and every presented sink sample is checked ([CONF-10]).
//! Latency is measured handoff to handoff in virtual time. Run with
//! `--nocapture` to see the measured values.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tunnel_core::media::test_pattern;
use tunnel_device::{Client, ClientError, DeviceIndex, DeviceStatus, SimDeviceSpec, SimSystem};
use tunnel_host::audio::{AudioApp, Block};
use tunnel_host::media::types::MediaStats;
use tunnel_host::net::sim::{HostClock, HostId, Impairment, SimNet};
use tunnel_routing::master::QueryValue;
use tunnel_types::{
    BackupChange, ClockState, EndpointDecl, EndpointId, EndpointKind, ErrorCode, FlowId,
    FlowRecord, Instant, Interface, LatencyClass, MediaTime, PacketTime, Path, QueryKind,
    RoleChanges, RouteOp, RouteOpKind, RouteRange, RxStats, SampleRate, TxnReply,
};

/// Every test runs at the rate of the plan's targets.
const RATE: SampleRate = SampleRate::Hz96000;

/// The host-class declared latency at 96 kHz: 144 samples, 1.5 ms
/// ([ROUTE-40]).
const HOST_LATENCY: u32 = 144;

/// The hardware-class declared latency at 96 kHz: 16 samples, 167 us
/// ([ROUTE-40]).
const HARDWARE_LATENCY: u32 = 16;

/// The probes time one marker sample in this many: every 10 ms at 96 kHz.
/// It is a multiple of every packet time, so a marker starts a cycle at
/// the sender.
const MARKER: u64 = 960;

/// Long enough for any single request, including adoption.
const REQUEST: Duration = Duration::from_secs(15);

/// Long enough for PTP to lock and every device to register.
const SETTLE: Duration = Duration::from_secs(30);

/// How often the tests read the media telemetry of a device.
const TELEMETRY_STEP: Duration = Duration::from_millis(100);

/// The interruption bound of a master loss with no backup: under 1 s
/// (README, Constants; [TIME-50]). In samples at [`RATE`].
const DROPOUT_BOUND: u64 = 96_000;

/// What one sink channel presents during a run of samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    /// Zeros: nothing was presented ([TIME-48]).
    Silence,
    /// The test pattern of channel tag `tag` (10 section 2.4) at a fixed
    /// delay: the sample presented at p is v(tag, p - delay).
    Pattern { tag: u8, delay: u16 },
}

impl Signal {
    /// Reads the sample presented at `presentation`. `current` is the
    /// signal of the run so far: v(0, t) is 0 when t mod 65 536 is 0, so a
    /// zero that tag 0 predicts continues its run.
    fn read(sample: i32, presentation: MediaTime, current: Option<Self>) -> Self {
        let [.., now_high, now_low] = presentation.0.to_be_bytes();
        let now = u16::from_be_bytes([now_high, now_low]);
        if sample == 0 {
            return match current {
                Some(pattern @ Self::Pattern { tag: 0, delay }) if delay == now => pattern,
                _ => Self::Silence,
            };
        }
        // A 24-bit sample in an i32: sign byte, tag, time high, time low.
        let [_, tag, high, low] = sample.to_be_bytes();
        Self::Pattern {
            tag,
            delay: now.wrapping_sub(u16::from_be_bytes([high, low])),
        }
    }
}

/// A run of one [`Signal`] on one sink channel, from presentation time
/// `from` until the next run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    from: MediaTime,
    signal: Signal,
}

/// What a [`Probe`] saw. The test reads it between scheduler steps.
#[derive(Debug, Default)]
struct Log {
    /// Per sink channel, every run in time order.
    runs: Vec<Vec<Segment>>,
    /// The presentation time after the last one checked.
    end: MediaTime,
    /// The virtual time of the send handoff of each marker sample, by its
    /// media timestamp ([TIME-38]: the start of the cycle that holds it).
    sent: BTreeMap<MediaTime, Instant>,
    /// The virtual time of the receive handoff of each marker sample on
    /// sink channel 0, by its media timestamp ([TIME-40]).
    presented: BTreeMap<MediaTime, Instant>,
}

impl Log {
    /// Classifies the samples that sink channel `channel` presents from
    /// `start` on, in the cycle that runs at virtual time `now`.
    fn record(&mut self, channel: u16, start: MediaTime, samples: &[i32], now: Instant) {
        let index = usize::from(channel);
        if self.runs.len() <= index {
            self.runs.resize_with(index + 1, Vec::new);
        }
        let runs = &mut self.runs[index];
        for (time, &sample) in (start.0..).zip(samples) {
            let presentation = MediaTime(time);
            let current = runs.last().map(|run| run.signal);
            let signal = Signal::read(sample, presentation, current);
            if current != Some(signal) {
                runs.push(Segment {
                    from: presentation,
                    signal,
                });
            }
            if let Signal::Pattern { delay, .. } = signal
                && channel == 0
                && let Some(timestamp) = time.checked_sub(u64::from(delay))
                && timestamp.is_multiple_of(MARKER)
            {
                self.presented.insert(MediaTime(timestamp), now);
            }
        }
    }

    /// The runs of sink channel `channel` after its first silence: what it
    /// heard once audio arrived.
    fn heard(&self, channel: usize) -> Vec<Segment> {
        self.runs[channel]
            .iter()
            .skip_while(|run| run.signal == Signal::Silence)
            .copied()
            .collect()
    }

    /// The length in samples of `runs[index]`.
    fn length(&self, runs: &[Segment], index: usize) -> u64 {
        let next = runs.get(index + 1).map_or(self.end, |run| run.from);
        next.0 - runs[index].from.0
    }
}

/// A test app: the test pattern on a source endpoint, with channel tags
/// from `first_tag` on, and a check of every sample of a sink endpoint.
/// One thread runs the whole simulation, so the lock on the log is never
/// contended.
struct Probe {
    /// The position of the source endpoint in the device's declarations.
    source: usize,
    first_tag: u8,
    /// The position of the sink endpoint.
    sink: usize,
    /// Virtual time, for the handoff timestamps.
    net: SimNet,
    log: Arc<Mutex<Log>>,
}

impl AudioApp for Probe {
    fn process(&mut self, block: &mut Block<'_>) {
        let start = block.time();
        let frames = block.frames() as u64;
        let now = self.net.now();
        let mut log = self.log.lock().unwrap();
        for channel in 0_u16.. {
            let Some(samples) = block.source(self.source, channel) else {
                break;
            };
            let tag = u16::from(self.first_tag) + channel;
            for (time, sample) in (start.0..).zip(samples.iter_mut()) {
                *sample = test_pattern(tag, MediaTime(time)).get();
            }
        }
        let marker = start.0.next_multiple_of(MARKER);
        if marker < start.0 + frames {
            log.sent.insert(MediaTime(marker), now);
        }
        for channel in 0_u16.. {
            let Some(samples) = block.sink(self.sink, channel) else {
                break;
            };
            log.record(channel, start, samples, now);
        }
        log.end = MediaTime(start.0 + frames);
    }
}

/// What a test device declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    /// The host library profile (09 section 5.3).
    Host,
    /// The host library with a path B interface and A/B support
    /// ([AB-01]).
    HostAb,
    /// A hardware-class device (09 section 1.4): packet times 3, 6, 12 and
    /// 24. The simulation runs it on the host cycle; it does not model MAC
    /// timestamps.
    Hardware,
}

/// One test device: a source and a sink endpoint of the same channel
/// count, and the probe that drives and checks them.
struct Station {
    device: DeviceIndex,
    source: EndpointDecl,
    sink: EndpointDecl,
    first_tag: u8,
    log: Arc<Mutex<Log>>,
}

impl Station {
    /// Adds a device at 10.0.0.`n` (and 10.0.1.`n` on path B) with its own
    /// clock offset and drift, so PTP has real work.
    fn add(sim: &mut SimSystem, n: u8, profile: Profile, channels: u16, first_tag: u8) -> Self {
        let endpoint = |kind: EndpointKind, marker: u8| EndpointDecl {
            id: EndpointId([n, marker, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            kind,
            channel_count: channels,
            label: format!("device {n} {kind:?}"),
            channel_labels: None,
        };
        let (source, sink) = (
            endpoint(EndpointKind::Source, 1),
            endpoint(EndpointKind::Sink, 2),
        );
        let log = Arc::new(Mutex::new(Log::default()));
        let mut spec = SimDeviceSpec::host(&format!("device {n}"), [10, 0, 0, n]);
        let drift = 15_000 * i32::from(n);
        spec.clock = HostClock {
            offset: Duration::from_micros(1_700 * u64::from(n)),
            drift_ppb: if n.is_multiple_of(2) { drift } else { -drift },
            ..HostClock::default()
        };
        spec.config.endpoints = vec![source.clone(), sink.clone()];
        let capabilities = &mut spec.config.capabilities;
        match profile {
            Profile::Host => {}
            Profile::HostAb => {
                spec.config.interfaces.b = Some(Interface {
                    address: [10, 0, 1, n].into(),
                    prefix: 24,
                });
                capabilities.ab = true;
            }
            Profile::Hardware => {
                capabilities.latency_class = LatencyClass::Hardware;
                capabilities.packet_times = vec![
                    PacketTime::N3,
                    PacketTime::N6,
                    PacketTime::N12,
                    PacketTime::N24,
                ];
            }
        }
        spec.app = Box::new(Probe {
            source: 0,
            first_tag,
            sink: 1,
            net: sim.net().clone(),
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

    /// One route operation: this station's source channels 0 to
    /// `count` - 1 to the same sink channels of `to`.
    fn route_to(&self, to: &Self, count: u16) -> RouteOp {
        RouteOp {
            kind: RouteOpKind::Add,
            range: RouteRange {
                source: self.source.id,
                source_first: 0,
                sink: to.sink.id,
                sink_first: 0,
                count: NonZeroU16::new(count).unwrap(),
            },
        }
    }

    /// The segment that sink channel `channel` of a receiver of this
    /// station presents from `from` on: its pattern at `latency`.
    fn pattern(&self, channel: u16, latency: u32, from: MediaTime) -> Segment {
        let [_, tag] = (u16::from(self.first_tag) + channel).to_be_bytes();
        Segment {
            from,
            signal: Signal::Pattern {
                tag,
                delay: u16::try_from(latency).unwrap(),
            },
        }
    }

    /// Asserts that every sink channel of `self` was silent and then
    /// presented `sender`'s pattern from `from` on, bit-exact and with no
    /// gap ([TIME-40], [CONF-10]).
    fn assert_hears(&self, sender: &Self, latency: u32, from: MediaTime) {
        let log = self.log.lock().unwrap();
        assert_eq!(log.runs.len(), usize::from(self.sink.channel_count));
        for channel in 0..self.sink.channel_count {
            assert_eq!(
                log.heard(usize::from(channel)),
                [sender.pattern(channel, latency, from)],
                "sink channel {channel} of device {:?}",
                self.device
            );
        }
    }
}

/// True when `status` follows an accepted master and is registered.
fn follows(status: &DeviceStatus) -> bool {
    status.registered && status.clock == Some(ClockState::Locked)
}

/// Runs until `master` is master and every other device follows it.
fn settle(sim: &mut SimSystem, master: DeviceIndex, others: &[DeviceIndex]) {
    let settled = sim.run_until(SETTLE, |sim| {
        sim.status(master).master && others.iter().all(|&d| follows(&sim.status(d)))
    });
    assert!(settled, "the system did not settle");
}

/// Creates a system at [`RATE`] on the first device and adopts the others.
fn system(sim: &mut SimSystem, devices: &[DeviceIndex]) {
    let (&master, others) = devices.split_first().unwrap();
    sim.create_system(master, RATE).unwrap();
    for &other in others {
        sim.adopt(master, other).unwrap();
    }
    settle(sim, master, others);
}

fn query(sim: &mut SimSystem, client: &Client, kind: QueryKind) -> QueryValue {
    let pending = client.query(kind, None);
    sim.wait(pending, REQUEST).unwrap()
}

/// Runs until the master has made all `count` declared endpoints active
/// ([ROUTE-56]).
fn wait_for_endpoints(sim: &mut SimSystem, client: &Client, count: usize) {
    for _ in 0..40 {
        if let QueryValue::Endpoints(records) = query(sim, client, QueryKind::Endpoints)
            && records.len() == count
            && records.iter().all(|r| r.active_host.is_some())
        {
            return;
        }
        sim.run_for(Duration::from_millis(500));
    }
    panic!("the endpoints did not become active");
}

/// Sends one `RouteRequest`, and asks again while the master is busy
/// ([ROUTE-24]).
fn route(sim: &mut SimSystem, client: &Client, ops: &[RouteOp]) -> TxnReply {
    for _ in 0..20 {
        match sim.wait(client.route(ops.to_vec()), REQUEST) {
            Ok(reply) => return reply,
            Err(ClientError::Rejected(error)) if error.code.effective() == ErrorCode::Busy => {
                sim.run_for(Duration::from_millis(500));
            }
            Err(error) => panic!("route failed: {error}"),
        }
    }
    panic!("the master stayed busy");
}

fn flows(sim: &mut SimSystem, client: &Client) -> Vec<FlowRecord> {
    match query(sim, client, QueryKind::Flows) {
        QueryValue::Flows(flows) => flows,
        other => panic!("not flows: {other:?}"),
    }
}

/// The media telemetry that one device showed over a run.
#[derive(Debug, Default)]
struct Telemetry {
    /// The smallest arrival margin in us of each RX flow ([TIME-44]).
    margins: BTreeMap<FlowId, i32>,
    /// The last report.
    last: MediaStats,
}

impl Telemetry {
    /// Asserts that no RX flow had a late or lost slot and that each one
    /// accepted at least `slots` slots ([TIME-46], [TIME-47]).
    fn assert_clean(&self, slots: u64) {
        assert!(!self.last.rx.is_empty(), "no RX flow");
        for flow in &self.last.rx {
            assert_eq!((flow.late, flow.lost), (0, 0), "{flow:?}");
            assert!(flow.received >= slots, "{flow:?}");
        }
    }

    /// The smallest arrival margin of every RX flow.
    fn min_margin(&self) -> Duration {
        let margin = self.margins.values().min().copied().unwrap();
        Duration::from_micros(u64::try_from(margin).unwrap())
    }
}

/// Runs for `duration` and keeps, per device, the smallest arrival margin
/// of each RX flow and the last media report.
fn watch(sim: &mut SimSystem, devices: &[DeviceIndex], duration: Duration) -> Vec<Telemetry> {
    let mut seen: Vec<Telemetry> = devices.iter().map(|_| Telemetry::default()).collect();
    let end = sim.now().saturating_add(duration);
    while sim.now() < end {
        sim.run_for(TELEMETRY_STEP);
        for (telemetry, &device) in seen.iter_mut().zip(devices) {
            let Some(stats) = sim.status(device).media else {
                continue;
            };
            for flow in &stats.rx {
                if let Some(margin) = flow.margin_us {
                    telemetry
                        .margins
                        .entry(flow.flow)
                        .and_modify(|least| *least = (*least).min(margin))
                        .or_insert(margin);
                }
            }
            telemetry.last = stats;
        }
    }
    seen
}

/// The smallest and largest handoff-to-handoff latency in virtual time of
/// the marker samples that `sender` sent and `receiver` presented.
fn handoff_latency(sender: &Station, receiver: &Station) -> (Duration, Duration) {
    let sender = sender.log.lock().unwrap();
    let latencies: Vec<Duration> = receiver
        .log
        .lock()
        .unwrap()
        .presented
        .iter()
        .filter_map(|(time, &rx)| sender.sent.get(time).map(|&tx| rx.saturating_since(tx)))
        .collect();
    assert!(latencies.len() > 10, "too few markers: {}", latencies.len());
    (
        latencies.iter().min().copied().unwrap(),
        latencies.iter().max().copied().unwrap(),
    )
}

/// The true offset in ns of `follower`'s PTP clock from `master`'s at each
/// marker from media time `from` on that both sent: how much earlier in
/// virtual time the follower started the cycle of that media time.
/// Positive: the follower runs ahead (the sign of `status` key 3, local
/// minus master).
fn true_offsets(master: &Station, follower: &Station, from: MediaTime) -> Vec<i128> {
    let follower = follower.log.lock().unwrap();
    master
        .log
        .lock()
        .unwrap()
        .sent
        .range(from..)
        .filter_map(|(time, &at)| {
            let own = follower.sent.get(time)?;
            Some(i128::from(at.as_nanos()) - i128::from(own.as_nanos()))
        })
        .collect()
}

/// The time of `samples` at [`RATE`].
fn samples_to_duration(samples: u32) -> Duration {
    Duration::from_nanos(u64::from(samples) * 1_000_000_000 / u64::from(RATE.hz()))
}

/// The plan's PC target (plan section 01, [CONF-14], TM-HOST-01,
/// TM-HOST-02): two host-class devices exchange 128 channels each way at
/// 96 kHz through a switched LAN: 60 us of delay and up to 100 us of
/// jitter per datagram, as host software timestamps see it. The master
/// builds eight flows of packet time 12 and the host latency (40 channels
/// at most, the frame rule). Every sample of all 256 channels arrives
/// bit-exact at exactly L = 144 samples, with no late or lost slot, and
/// the one-way latency, handoff to handoff in virtual time, is under 2 ms.
#[test]
fn full_scale_128_by_128_at_96_khz_is_bit_exact_under_2_ms() {
    const CHANNELS: u16 = 128;
    const AUDIO: Duration = Duration::from_secs(5);
    let mut sim = SimSystem::new(101);
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(60),
        jitter: Duration::from_micros(100),
        ..Impairment::LAN
    });
    let a = Station::add(&mut sim, 1, Profile::Host, CHANNELS, 0);
    let b = Station::add(&mut sim, 2, Profile::Host, CHANNELS, 128);
    system(&mut sim, &[a.device, b.device]);
    let client = sim.device_client(a.device).unwrap();
    wait_for_endpoints(&mut sim, &client, 4);
    let reply = route(
        &mut sim,
        &client,
        &[a.route_to(&b, CHANNELS), b.route_to(&a, CHANNELS)],
    );

    let flows = flows(&mut sim, &client);
    assert_eq!(flows.len(), 8, "{flows:?}");
    for flow in &flows {
        assert_eq!(
            (
                flow.latency_class,
                flow.tx.packet_time,
                flow.declared_latency
            ),
            (LatencyClass::Host, PacketTime::N12, HOST_LATENCY)
        );
        assert!(flow.tx.channels.len() <= 40);
    }
    let channels: usize = flows.iter().map(|flow| flow.tx.channels.len()).sum();
    assert_eq!(channels, 2 * usize::from(CHANNELS));

    let telemetry = watch(&mut sim, &[a.device, b.device], AUDIO);
    let first = MediaTime(reply.at.0 + u64::from(HOST_LATENCY));
    b.assert_hears(&a, HOST_LATENCY, first);
    a.assert_hears(&b, HOST_LATENCY, first);
    // The last report can be 2 s old: 2 s of 12-sample slots at least, on
    // each of 4 flows per device.
    for seen in &telemetry {
        seen.assert_clean(2 * 8_000);
        assert_eq!(seen.last.rx.len(), 4);
        assert_eq!(seen.last.cycle, Some(PacketTime::N12));
        assert_eq!((seen.last.send_errors, seen.last.garbage_overruns), (0, 0));
    }

    let (ab_min, ab_max) = handoff_latency(&a, &b);
    let (ba_min, ba_max) = handoff_latency(&b, &a);
    let declared = samples_to_duration(HOST_LATENCY);
    for latency in [ab_min, ab_max, ba_min, ba_max] {
        assert!(latency < Duration::from_millis(2), "{latency:?}");
        // The cycles start on the PTP clock: only the PTP offset between
        // the two devices (bound A, [TIME-32]) adds to L / rate.
        assert!(latency.abs_diff(declared) <= LatencyClass::Host.accuracy_bound(false));
    }
    let offsets = true_offsets(&a, &b, reply.at);
    println!(
        "scale 128x128 @ 96 kHz: L = {HOST_LATENCY} samples ({declared:?}); one way A->B \
         {ab_min:?}..{ab_max:?}, B->A {ba_min:?}..{ba_max:?}; min arrival margin A {:?}, B {:?}; \
         true PTP offset of B {:?}..{:?} ns",
        telemetry[0].min_margin(),
        telemetry[1].min_margin(),
        offsets.iter().min().unwrap(),
        offsets.iter().max().unwrap(),
    );
}

/// [TIME-32], [PROF-14]: a host-class follower stays within bound A
/// (100 us) of the master under heavy delay jitter: 250 us, uniform and
/// independent on every datagram in both directions, so the jitter is
/// symmetric and a correct estimate has no bias. The true offset comes
/// from the cycle starts of both devices in virtual time. Early media
/// drops ([WIRE-28] step 8) follow when the follower runs ahead by more
/// than one packet time plus the network delay (185 us here). A path delay
/// filter that does not match the offset filter (a median against the
/// smallest t2 - t1) held the follower about 0.39 x jitter ahead.
#[test]
fn host_follower_holds_bound_a_under_heavy_jitter() {
    let mut sim = SimSystem::new(109);
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(60),
        jitter: Duration::from_micros(250),
        ..Impairment::LAN
    });
    let master = Station::add(&mut sim, 1, Profile::Host, 1, 1);
    let follower = Station::add(&mut sim, 2, Profile::Host, 1, 2);
    system(&mut sim, &[master.device, follower.device]);
    // Let the servo settle, then measure for 20 s.
    sim.run_for(Duration::from_secs(10));
    let from = master.log.lock().unwrap().end;
    sim.run_for(Duration::from_secs(20));

    let offsets = true_offsets(&master, &follower, from);
    let count = i128::try_from(offsets.len()).unwrap();
    let (min, max) = (offsets.iter().min().unwrap(), offsets.iter().max().unwrap());
    println!(
        "scale PTP under 250 us jitter: true offset {min}..{max} ns, mean {} ns",
        offsets.iter().sum::<i128>() / count
    );
    let bound = i128::try_from(LatencyClass::Host.accuracy_bound(false).as_nanos()).unwrap();
    assert!(
        offsets.iter().all(|offset| offset.abs() <= bound),
        "true offset {min}..{max} ns"
    );
}

/// The receiver's counters of its one RX flow, from its last media report.
fn rx_flow(sim: &SimSystem, receiver: DeviceIndex) -> RxStats {
    let stats = sim.status(receiver).media.unwrap();
    assert_eq!(stats.rx.len(), 1);
    stats.rx[0]
}

/// One phase of the A/B test.
struct Phase {
    /// The receiver's flow counters 2.5 s into the phase and at its end.
    /// Each report is at most 2 s old, so the two are different reports
    /// and both lie inside the phase.
    early: RxStats,
    end: RxStats,
    /// True when the receiver's clock was locked at every 10 ms check.
    locked: bool,
}

impl Phase {
    /// The 10 ms checks of a phase: 5 s.
    const CHECKS: u32 = 500;

    /// The slots of a 12-sample flow at 96 kHz in one phase.
    const SLOTS: u64 = 40_000;

    /// Runs one phase with `cut` down on every host of `hosts`: a path
    /// failure (03 section 6).
    fn run(
        sim: &mut SimSystem,
        hosts: &[HostId],
        cut: Option<Path>,
        receiver: DeviceIndex,
    ) -> Self {
        let set_links = |sim: &SimSystem, up: bool| {
            if let Some(path) = cut {
                for &host in hosts {
                    sim.net().set_link_up(host, path, up);
                }
            }
        };
        set_links(sim, false);
        let mut locked = true;
        let mut early = None;
        for check in 1..=Self::CHECKS {
            sim.run_for(Duration::from_millis(10));
            locked &= sim.status(receiver).clock == Some(ClockState::Locked);
            if check == Self::CHECKS / 2 {
                early = Some(rx_flow(sim, receiver));
            }
        }
        let end = rx_flow(sim, receiver);
        set_links(sim, true);
        Self {
            early: early.unwrap(),
            end,
            locked,
        }
    }

    /// The counter changes in the phase: (received, duplicate, late, lost,
    /// copies on path A, copies on path B).
    fn delta(&self) -> (u64, u64, u64, u64, u64, u64) {
        let copies = |stats: &RxStats| {
            let more = stats.more.unwrap();
            (more.copies_a.unwrap(), more.copies_b.unwrap())
        };
        let ((a0, b0), (a1, b1)) = (copies(&self.early), copies(&self.end));
        (
            self.end.received - self.early.received,
            self.end.duplicate - self.early.duplicate,
            self.end.late - self.early.late,
            self.end.lost - self.early.lost,
            a1 - a0,
            b1 - b0,
        )
    }

    /// Asserts the counters of 03 section 4 while only `path` carries the
    /// flow: every slot comes from that path, no duplicates ([AB-09],
    /// [AB-11]).
    fn assert_single_path(&self, path: Path) {
        let (received, duplicate, late, lost, a, b) = self.delta();
        let (live, dead) = match path {
            Path::A => (a, b),
            Path::B => (b, a),
        };
        assert!(received > 0);
        assert_eq!((duplicate, late, lost, dead), (0, 0, 0, 0));
        assert_eq!(live, received);
    }

    /// Asserts the counters with both paths up: duplicate about equal to
    /// received (03 section 4). Copies in flight at a report make the
    /// counts differ by a slot or two.
    fn assert_both_paths(&self) {
        let (received, duplicate, late, lost, a, b) = self.delta();
        assert!(received > 0);
        assert_eq!((late, lost), (0, 0));
        for count in [duplicate, a, b] {
            assert!(count.abs_diff(received) <= 2, "{count} vs {received}");
        }
    }
}

/// Two A/B devices with an 8-channel A/B flow, before the phases.
fn ab_pair(seed: u64) -> (SimSystem, Station, Station, MediaTime) {
    let mut sim = SimSystem::new(seed);
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(30),
        jitter: Duration::from_micros(20),
        ..Impairment::LAN
    });
    let sender = Station::add(&mut sim, 1, Profile::HostAb, 8, 10);
    let receiver = Station::add(&mut sim, 2, Profile::HostAb, 8, 30);
    // Path B has more hops: 60 us of skew ([AB-12], [AB-13]).
    let hosts = (sim.host(sender.device), sim.host(receiver.device));
    for (from, to) in [hosts, (hosts.1, hosts.0)] {
        sim.net().set_link(
            from,
            to,
            Path::B,
            Impairment {
                latency: Duration::from_micros(90),
                jitter: Duration::from_micros(20),
                ..Impairment::LAN
            },
        );
    }
    system(&mut sim, &[sender.device, receiver.device]);
    let client = sim.device_client(sender.device).unwrap();
    wait_for_endpoints(&mut sim, &client, 4);
    let reply = route(&mut sim, &client, &[sender.route_to(&receiver, 8)]);
    // AB-02: the sender and the receiver support A/B, so the flow is A/B.
    let flows = flows(&mut sim, &client);
    assert_eq!(flows.len(), 1);
    assert!(flows[0].tx.ab);
    assert!(flows[0].tx.destinations.iter().all(|d| d.b.is_some()));
    sim.run_for(Duration::from_secs(2));
    // A host-class follower locks once the delay floor of its parent port
    // settles (02 TIME-54), about 25 s. The floor of the other port settles
    // a little later; until then a change of parent port leaves Locked, so
    // wait for both before the phases check that the follower stays Locked.
    assert!(sim.run_until(Duration::from_mins(1), |sim| {
        sim.status(receiver.device).clock == Some(ClockState::Locked)
    }));
    sim.run_for(Duration::from_secs(30));
    let first = MediaTime(reply.at.0 + u64::from(HOST_LATENCY));
    (sim, sender, receiver, first)
}

/// 03 sections 4 and 6, CT-AB-02: an A/B flow rides through the failure of
/// path A, then of path B, on every host. The receiver presents the
/// pattern bit-exact with no gap from the first sample on ([AB-07],
/// [AB-14]). The counters follow 03 section 4: with both paths up,
/// duplicate is about equal to received; with one path, every slot comes
/// from it, with no duplicates; nothing is late or lost; the path counts
/// add up ([AB-09], [AB-11]).
#[test]
fn ab_flow_rides_through_the_loss_of_each_path() {
    let (mut sim, sender, receiver, first) = ab_pair(102);
    let hosts = [sim.host(sender.device), sim.host(receiver.device)];
    let rx = receiver.device;
    let phases = [
        (Phase::run(&mut sim, &hosts, None, rx), None),
        (
            Phase::run(&mut sim, &hosts, Some(Path::A), rx),
            Some(Path::B),
        ),
        (Phase::run(&mut sim, &hosts, None, rx), None),
        (
            Phase::run(&mut sim, &hosts, Some(Path::B), rx),
            Some(Path::A),
        ),
        (Phase::run(&mut sim, &hosts, None, rx), None),
    ];
    for (phase, only) in &phases {
        match only {
            Some(path) => phase.assert_single_path(*path),
            None => phase.assert_both_paths(),
        }
    }
    receiver.assert_hears(&sender, HOST_LATENCY, first);

    let stats = sim.status(rx).media.unwrap();
    let flow = stats.rx[0];
    let more = flow.more.unwrap();
    assert_eq!((flow.late, flow.lost), (0, 0));
    assert_eq!(
        more.copies_a.unwrap() + more.copies_b.unwrap(),
        flow.received + flow.duplicate
    );
    // AB-11: the paths are not joined anywhere.
    assert_eq!(stats.counters.path_mismatch, 0);
    // Each path was down for one phase, so the slots of two phases had one
    // copy only: received - duplicate counts exactly those.
    let single = flow.received - flow.duplicate;
    assert!(
        single.abs_diff(2 * Phase::SLOTS) <= 2,
        "{single} single-copy slots"
    );
    println!(
        "scale A/B: received {}, duplicate {}, copies A {:?}, B {:?}, single-copy slots {single}",
        flow.received, flow.duplicate, more.copies_a, more.copies_b
    );
}

/// [AB-19], [AB-20]: through the failure of either path, the A/B follower
/// changes its parent port to the other path and stays locked: holdover
/// only when neither port receives Sync.
#[test]
fn ab_follower_stays_locked_through_the_loss_of_each_path() {
    let (mut sim, sender, receiver, _) = ab_pair(103);
    let hosts = [sim.host(sender.device), sim.host(receiver.device)];
    for cut in [Path::A, Path::B] {
        let phase = Phase::run(&mut sim, &hosts, Some(cut), receiver.device);
        assert!(
            phase.locked,
            "the follower left the locked state without path {cut:?}"
        );
        Phase::run(&mut sim, &hosts, None, receiver.device);
    }
}

/// The plan's "mixed classes" decision and [ROUTE-36], [ROUTE-37],
/// [ROUTE-40]: under a hardware-class master, one source feeds a
/// hardware-class sink and a host-class sink. The master builds one flow
/// per class: packet time 3 and 16 samples for the hardware pair, packet
/// time 12 and 144 samples for the host sink, so the PC never slows the
/// FPGA. Both arrive bit-exact at their own L, the hardware-class device
/// runs a 3-sample cycle, and the hardware flow's one-way latency, handoff
/// to handoff in virtual time, is under 0.25 ms (plan section 01).
///
/// The simulation models a hardware-class device by its declarations and
/// its PTP bounds; it runs the host cycle and has no MAC timestamps.
#[test]
fn mixed_latency_classes_get_one_flow_per_class() {
    const CHANNELS: u16 = 4;
    let mut sim = SimSystem::new(104);
    // A switched LAN with strict priority: little jitter.
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(10),
        jitter: Duration::from_micros(2),
        ..Impairment::LAN
    });
    let source = Station::add(&mut sim, 1, Profile::Hardware, CHANNELS, 40);
    let fast = Station::add(&mut sim, 2, Profile::Hardware, CHANNELS, 60);
    let slow = Station::add(&mut sim, 3, Profile::Host, CHANNELS, 80);
    system(&mut sim, &[source.device, fast.device, slow.device]);
    let client = sim.device_client(source.device).unwrap();
    wait_for_endpoints(&mut sim, &client, 6);
    let reply = route(
        &mut sim,
        &client,
        &[
            source.route_to(&fast, CHANNELS),
            source.route_to(&slow, CHANNELS),
        ],
    );

    let fast_id = sim.status(fast.device).device;
    let slow_id = sim.status(slow.device).device;
    let mut planned: Vec<_> = flows(&mut sim, &client)
        .into_iter()
        .map(|flow| {
            (
                flow.latency_class,
                flow.tx.packet_time,
                flow.declared_latency,
                flow.receivers,
            )
        })
        .collect();
    planned.sort();
    assert_eq!(
        planned,
        [
            (
                LatencyClass::Hardware,
                PacketTime::N3,
                HARDWARE_LATENCY,
                vec![fast_id]
            ),
            (
                LatencyClass::Host,
                PacketTime::N12,
                HOST_LATENCY,
                vec![slow_id]
            ),
        ]
    );

    let telemetry = watch(
        &mut sim,
        &[source.device, fast.device, slow.device],
        Duration::from_secs(4),
    );
    fast.assert_hears(
        &source,
        HARDWARE_LATENCY,
        MediaTime(reply.at.0 + u64::from(HARDWARE_LATENCY)),
    );
    slow.assert_hears(
        &source,
        HOST_LATENCY,
        MediaTime(reply.at.0 + u64::from(HOST_LATENCY)),
    );
    let [sender, fast_seen, slow_seen] = &telemetry[..] else {
        unreachable!()
    };
    // The last report can be 2 s old: 1 s of slots at least, of 3 and of
    // 12 samples.
    fast_seen.assert_clean(32_000);
    slow_seen.assert_clean(8_000);
    assert_eq!(sender.last.cycle, Some(PacketTime::N3));
    assert_eq!(fast_seen.last.cycle, Some(PacketTime::N3));
    assert_eq!(slow_seen.last.cycle, Some(PacketTime::N12));

    let (fast_min, fast_max) = handoff_latency(&source, &fast);
    let (slow_min, slow_max) = handoff_latency(&source, &slow);
    assert!(fast_max < Duration::from_micros(250), "{fast_max:?}");
    assert!(slow_max < Duration::from_millis(2), "{slow_max:?}");
    println!(
        "scale mixed classes: hardware flow L = {HARDWARE_LATENCY} ({:?}), one way \
         {fast_min:?}..{fast_max:?}, min margin {:?}; host flow L = {HOST_LATENCY}, one way \
         {slow_min:?}..{slow_max:?}, min margin {:?}",
        samples_to_duration(HARDWARE_LATENCY),
        fast_seen.min_margin(),
        slow_seen.min_margin(),
    );
}

/// [ROUTE-35], [ROUTE-53], CT-ROUTE-01: three devices send in a ring. One
/// `RouteRequest` reverses the ring, so the transaction changes TX and RX
/// halves on all three devices. Every sink presents its old source up to
/// the sample with timestamp T - 1 and its new source from timestamp T,
/// with no gap and no mix, so every device switched at the same media
/// sample T.
#[test]
fn one_transaction_switches_three_devices_at_one_sample() {
    const CHANNELS: u16 = 2;
    let mut sim = SimSystem::new(105);
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(40),
        jitter: Duration::from_micros(100),
        ..Impairment::LAN
    });
    let stations = [
        Station::add(&mut sim, 1, Profile::Host, CHANNELS, 16),
        Station::add(&mut sim, 2, Profile::Host, CHANNELS, 32),
        Station::add(&mut sim, 3, Profile::Host, CHANNELS, 48),
    ];
    let [a, b, c] = &stations;
    let devices = stations.each_ref().map(|s| s.device);
    system(&mut sim, &devices);
    let client = sim.device_client(a.device).unwrap();
    wait_for_endpoints(&mut sim, &client, 6);
    let ring = route(
        &mut sim,
        &client,
        &[
            a.route_to(b, CHANNELS),
            b.route_to(c, CHANNELS),
            c.route_to(a, CHANNELS),
        ],
    );
    sim.run_for(Duration::from_secs(2));

    let reverse = route(
        &mut sim,
        &client,
        &[
            a.route_to(c, CHANNELS),
            c.route_to(b, CHANNELS),
            b.route_to(a, CHANNELS),
        ],
    );
    assert_ne!(reverse.txn, TxnReply::NO_CHANGE.txn);
    let epoch = sim.status(a.device).accepted_epoch;
    let swapped = sim.run_until(Duration::from_secs(2), |sim| {
        devices.iter().all(|&d| {
            let version = sim.status(d).table_version;
            (version.epoch, version.txn) == (epoch, reverse.txn)
        })
    });
    assert!(swapped, "the transaction did not swap on every device");
    sim.run_for(Duration::from_secs(1));

    let old = MediaTime(ring.at.0 + u64::from(HOST_LATENCY));
    let new = MediaTime(reverse.at.0 + u64::from(HOST_LATENCY));
    for (sink, before, after) in [(b, a, c), (c, b, a), (a, c, b)] {
        let log = sink.log.lock().unwrap();
        for channel in 0..CHANNELS {
            assert_eq!(
                log.heard(usize::from(channel)),
                [
                    before.pattern(channel, HOST_LATENCY, old),
                    after.pattern(channel, HOST_LATENCY, new),
                ],
                "sink channel {channel} of device {:?}",
                sink.device
            );
        }
    }
    println!(
        "scale atomic switch: T = {} on 3 devices, first new sample presented at {}",
        reverse.at.0, new.0
    );
}

/// Three devices with live audio both ways between the second and the
/// third, and the client of the master (the first).
fn live_trio(seed: u64) -> (SimSystem, DeviceIndex, Station, Station, Client, MediaTime) {
    let mut sim = SimSystem::new(seed);
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(40),
        jitter: Duration::from_micros(100),
        ..Impairment::LAN
    });
    let master = sim
        .add_device(SimDeviceSpec::host("master", [10, 0, 0, 1]))
        .unwrap();
    let b = Station::add(&mut sim, 2, Profile::Host, 2, 20);
    let c = Station::add(&mut sim, 3, Profile::Host, 2, 40);
    system(&mut sim, &[master, b.device, c.device]);
    let client = sim.device_client(master).unwrap();
    wait_for_endpoints(&mut sim, &client, 4);
    let reply = route(&mut sim, &client, &[b.route_to(&c, 2), c.route_to(&b, 2)]);
    sim.run_for(Duration::from_secs(2));
    let first = MediaTime(reply.at.0 + u64::from(HOST_LATENCY));
    (sim, master, b, c, client, first)
}

/// [ROUTE-18], [ROUTE-19], CT-ROUTE-07, [TIME-50]: a handover under live
/// audio between the master and another device. The target claims, the
/// old master follows it, the new master rebuilds, and both directions
/// of audio between them have no gap.
#[test]
fn handover_under_live_audio_has_no_gap() {
    let mut sim = SimSystem::new(106);
    sim.net().set_default(Impairment {
        latency: Duration::from_micros(40),
        jitter: Duration::from_micros(100),
        ..Impairment::LAN
    });
    let old = Station::add(&mut sim, 1, Profile::Host, 2, 20);
    let new = Station::add(&mut sim, 2, Profile::Host, 2, 40);
    system(&mut sim, &[old.device, new.device]);
    let client = sim.device_client(old.device).unwrap();
    wait_for_endpoints(&mut sim, &client, 4);
    let reply = route(
        &mut sim,
        &client,
        &[old.route_to(&new, 2), new.route_to(&old, 2)],
    );
    sim.run_for(Duration::from_secs(2));

    let target = sim.status(new.device).device;
    let handover = client.set_roles(RoleChanges {
        master: Some(target),
        ..RoleChanges::default()
    });
    sim.wait(handover, REQUEST).unwrap();
    assert!(sim.run_until(SETTLE, |sim| {
        sim.status(new.device).master && follows(&sim.status(old.device))
    }));
    // The new master's rebuild window, and audio after it.
    sim.run_for(Duration::from_secs(5));

    let first = MediaTime(reply.at.0 + u64::from(HOST_LATENCY));
    new.assert_hears(&old, HOST_LATENCY, first);
    old.assert_hears(&new, HOST_LATENCY, first);
}

/// 05 section 5.3, [ROUTE-21], CT-ROUTE-08, [TIME-50]: the master is lost
/// while two other devices exchange audio; one of them is the backup. It
/// claims, wins, rebuilds, and the audio between the two never has a gap.
#[test]
fn master_loss_with_a_backup_has_no_audio_gap() {
    let (mut sim, master, b, c, client, first) = live_trio(107);
    let backup = client.set_roles(RoleChanges {
        backup: Some(BackupChange::Name(sim.status(b.device).device)),
        ..RoleChanges::default()
    });
    sim.wait(backup, REQUEST).unwrap();
    sim.run_for(Duration::from_secs(1));
    drop(client);

    sim.net().set_link_up(sim.host(master), Path::A, false);
    assert!(sim.run_until(SETTLE, |sim| {
        sim.status(b.device).master && follows(&sim.status(c.device))
    }));
    sim.run_for(Duration::from_secs(5));

    c.assert_hears(&b, HOST_LATENCY, first);
    b.assert_hears(&c, HOST_LATENCY, first);
}

/// 05 section 5.4, [TIME-50], CT-ROUTE-09: the master is lost with no
/// backup while two other devices exchange audio. BMCA elects one of them,
/// it rebuilds, and any interruption of the audio between the two is
/// under the dropout bound of 1 s. Between interruptions the audio is the
/// right pattern at the declared latency.
#[test]
fn master_loss_without_a_backup_interrupts_audio_under_one_second() {
    let (mut sim, master, b, c, client, _) = live_trio(108);
    drop(client);

    sim.net().set_link_up(sim.host(master), Path::A, false);
    assert!(sim.run_until(SETTLE, |sim| {
        let (b, c) = (sim.status(b.device), sim.status(c.device));
        (b.master && follows(&c)) || (c.master && follows(&b))
    }));
    sim.run_for(Duration::from_secs(5));

    let mut longest = 0;
    for (sink, sender) in [(&c, &b), (&b, &c)] {
        let log = sink.log.lock().unwrap();
        for channel in 0..2 {
            let heard = log.heard(usize::from(channel));
            let expected = sender.pattern(channel, HOST_LATENCY, MediaTime(0)).signal;
            for (index, run) in heard.iter().enumerate() {
                if run.signal == Signal::Silence {
                    longest = longest.max(log.length(&heard, index));
                } else {
                    assert_eq!(run.signal, expected, "{heard:?}");
                }
            }
            assert_ne!(heard.last().map(|run| run.signal), Some(Signal::Silence));
        }
    }
    assert!(longest < DROPOUT_BOUND, "a gap of {longest} samples");
    println!(
        "scale master loss, no backup: longest gap {longest} samples ({:?})",
        samples_to_duration(u32::try_from(longest).unwrap())
    );
}
