//! The media driver on the simulated network: the host cycle of 09 section
//! 4.6 end to end, and the real-time rules that it must keep.

mod common;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::task::Waker;
use std::time::Duration;

use common::{Device, clock_config, device_id, host_clock, stored};
use tunnel_host::audio::AudioApp;
use tunnel_host::audio::apps::{RecordedBlock, Recorder, Recording, TestPattern};
use tunnel_host::config::Ports;
use tunnel_host::driver::{Driver, DriverClass};
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::types::{MediaConfig, MediaError};
use tunnel_host::net::Interfaces;
use tunnel_host::net::sim::{HostClock, HostId, HostSpec, Impairment, SimHost, SimNet};
use tunnel_host::ptp::messages::PtpCommand;
use tunnel_host::ptp_clock::PtpClockWriter;
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_media::test_pattern;
use tunnel_types::{
    ChannelRef, ClockRole, Destination, DeviceCounters, DeviceTable, EndpointDecl, EndpointId,
    EndpointKind, FlowId, FlowRx, FlowTx, Generation, Instant, Interface, MediaTime, PacketTime,
    Path, PtpTimestamp, RoutePolicy, RxMap, SampleRate, SystemConfig, TableVersion,
};

const RATE: SampleRate = SampleRate::Hz48000;
/// The host-class declared latency at 48 kHz: 1.5 ms ([ROUTE-40]).
const LATENCY: u32 = 72;
const SOURCE: EndpointId = EndpointId([0x50; 16]);
const SINK: EndpointId = EndpointId([0x51; 16]);
const CHANNELS: u16 = 4;
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 0, 1);

fn endpoint(id: EndpointId, kind: EndpointKind) -> EndpointDecl {
    EndpointDecl {
        id,
        kind,
        channel_count: CHANNELS,
        label: String::from("test"),
        channel_labels: None,
    }
}

fn channel(endpoint: EndpointId, channel: u16) -> ChannelRef {
    ChannelRef { endpoint, channel }
}

fn table(tx: Vec<FlowTx>, rx: Vec<FlowRx>) -> DeviceTable {
    DeviceTable {
        version: TableVersion::default(),
        tx,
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

/// Two flows from the source's channels to the sink's: flow 1 unicast
/// (channels 0 and 1), flow 2 multicast (channels 2 and 3).
fn flows(receiver: Ipv4Addr) -> (DeviceTable, DeviceTable) {
    let media = Ports::default().media;
    let tx = |id: u32, first: u16, to: Ipv4Addr| FlowTx {
        id: FlowId::new(id).unwrap(),
        generation: Generation(0),
        packet_time: PacketTime::N12,
        channels: vec![channel(SOURCE, first), channel(SOURCE, first + 1)],
        destinations: vec![Destination {
            a: SocketAddrV4::new(to, media),
            b: None,
        }],
        ab: false,
        protected: false,
    };
    let rx = |id: u32, first: u16, group: Option<Ipv4Addr>| FlowRx {
        id: FlowId::new(id).unwrap(),
        generation: Generation(0),
        packet_time: PacketTime::N12,
        channel_count: 2,
        map: (0..2)
            .map(|position| RxMap {
                position,
                sink: channel(SINK, first + position),
            })
            .collect(),
        declared_latency: LATENCY,
        sender: device_id(1),
        group_a: group,
        group_b: None,
        protect: None,
    };
    (
        table(vec![tx(1, 0, receiver), tx(2, 2, GROUP)], Vec::new()),
        table(Vec::new(), vec![rx(1, 0, None), rx(2, 2, Some(GROUP))]),
    )
}

/// What the sink presents at each media time, per channel, from `blocks`.
fn presented(blocks: &[RecordedBlock]) -> impl Iterator<Item = (u64, u16, i32)> + '_ {
    blocks.iter().flat_map(|block| {
        let frames = block.samples.len() / usize::from(CHANNELS);
        block
            .samples
            .chunks(frames)
            .zip(0..)
            .flat_map(move |(samples, channel)| {
                (block.time.0..)
                    .zip(samples)
                    .map(move |(time, &sample)| (time, channel, sample))
            })
    })
}

/// [PROF-38], [TIME-38] to [TIME-40], [WIRE-21]: a test-pattern source on
/// one host reaches the sink of another, which locks to it by PTP through a
/// jittery LAN, bit-exact and exactly L samples later: sample t of source
/// channel k is presented at t + L on sink channel k, over a unicast flow
/// and a multicast flow. Nothing is late or lost, and telemetry reports it.
#[test]
fn test_pattern_arrives_bit_exact_with_the_declared_latency() {
    let mut scheduler = Scheduler::new(21);
    scheduler.net().set_default(Impairment {
        latency: Duration::from_micros(40),
        jitter: Duration::from_micros(30),
        ..Impairment::LAN
    });
    let (recorder, mut recording) = Recorder::new(0, CHANNELS, 4_000);
    let mut sender = Device::add(
        &mut scheduler,
        1,
        host_clock(3_000, 60_000),
        Some((
            vec![endpoint(SOURCE, EndpointKind::Source)],
            Box::new(TestPattern::new(0, None)),
        )),
    );
    let mut receiver = Device::add(
        &mut scheduler,
        2,
        host_clock(8_000, -90_000),
        Some((vec![endpoint(SINK, EndpointKind::Sink)], Box::new(recorder))),
    );
    sender.command(PtpCommand::CreateSystem {
        config: clock_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    receiver.command(PtpCommand::Start {
        config: clock_config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    let sender_media = sender.media.as_mut().unwrap();
    sender_media.start(RATE).unwrap();
    let receiver_media = receiver.media.as_mut().unwrap();
    receiver_media.start(RATE).unwrap();
    scheduler.run_for(Duration::from_secs(15));
    assert!(receiver.clock.mapping().valid);

    // Commit both tables for T, half a second ahead, as a master would.
    let now = sender
        .clock
        .mapping()
        .media(scheduler.net().clock(sender.host).now(), RATE)
        .unwrap();
    let at = MediaTime(now.0 + 24_000).commit_ceil().unwrap();
    let (sender_table, receiver_table) = flows(common::address(2));
    let receiver_media = receiver.media.as_mut().unwrap();
    receiver_media.join(Path::A, GROUP).unwrap();
    receiver_media.commit(&receiver_table, at).unwrap();
    sender
        .media
        .as_mut()
        .unwrap()
        .commit(&sender_table, at)
        .unwrap();

    let mut blocks = Vec::new();
    let mut stats = None;
    for _ in 0..30 {
        scheduler.run_for(Duration::from_millis(100));
        blocks.extend(recording.take());
        // As the Status timer of the control driver does.
        stats = receiver.media.as_mut().unwrap().stats().or(stats);
    }
    let first = at.0 + u64::from(LATENCY);
    let mut checked = 0;
    for (time, channel, sample) in presented(&blocks) {
        let expected = if time < first {
            0
        } else {
            test_pattern(channel, MediaTime(time - u64::from(LATENCY))).get()
        };
        assert_eq!(sample, expected, "channel {channel} at {time}");
        checked += u64::from(time >= first);
    }
    // About 2.5 s of four channels at 48 kHz.
    assert!(checked > 4 * 48_000 * 2, "{checked} samples checked");

    let stats = stats.expect("a report");
    assert_eq!(stats.rx.len(), 2);
    for flow in &stats.rx {
        assert!(flow.received > 9_000, "{flow:?}");
        assert_eq!(
            (flow.late, flow.lost, flow.duplicate),
            (0, 0, 0),
            "{flow:?}"
        );
        assert!(
            flow.margin_us.is_some_and(|margin| margin > 1_000),
            "{flow:?}"
        );
    }
    assert_eq!(stats.cycle, Some(PacketTime::N12));
    assert_eq!(stats.counters, DeviceCounters::default());
}

/// A media driver on a simulated host with an ideal PTP clock that the
/// test sets by hand.
struct Bench {
    view: SimHost,
    driver: MediaDriver,
    handle: MediaHandle,
    writer: PtpClockWriter,
    recording: Recording,
}

impl Bench {
    fn new() -> Self {
        let net = SimNet::new(3);
        let host = net.add_host(HostSpec {
            name: String::from("bench"),
            interfaces: Interfaces {
                a: Interface {
                    address: Ipv4Addr::new(10, 0, 0, 1),
                    prefix: 24,
                },
                b: None,
            },
            clock: HostClock::default(),
        });
        let mut view = net.view(host, Waker::noop().clone());
        let writer = PtpClockWriter::new();
        let (recorder, recording) = Recorder::new(0, CHANNELS, 8_000);
        let (driver, handle) = MediaDriver::new(
            &mut view,
            Waker::noop().clone(),
            MediaConfig {
                port: Ports::default().media,
                endpoints: vec![endpoint(SINK, EndpointKind::Sink)],
                max_tx_flows: 4,
                max_rx_flows: 4,
                cut_waker: None,
            },
            writer.reader(),
            Box::new(recorder),
        )
        .unwrap();
        Self {
            view,
            driver,
            handle,
            writer,
            recording,
        }
    }

    fn poll(&mut self, now: Instant) -> Option<Instant> {
        self.driver.poll(now, &mut self.view)
    }
}

/// [PROF-38] step 6 and [PROF-39]: a cycle that starts late records its
/// lateness, the largest lateness of each second goes into the next
/// report, and a report comes about once per second of media time.
#[test]
fn cycle_lateness_reaches_telemetry() {
    let mut bench = Bench::new();
    bench
        .writer
        .set_time(Instant::ZERO, PtpTimestamp::new(1_790_000_000, 0).unwrap());
    bench.writer.set_valid(true);
    bench.handle.start(RATE).unwrap();
    let mut now = Instant::ZERO;
    let mut late = false;
    while now < Instant::from_nanos(2_100_000_000) {
        let deadline = bench.poll(now).unwrap();
        assert!(deadline > now, "every due cycle ran");
        // One cycle, in the second second, starts 300 µs late.
        let delay = if !late && deadline > Instant::from_nanos(1_500_000_000) {
            late = true;
            Duration::from_micros(300)
        } else {
            Duration::ZERO
        };
        now = deadline.saturating_add(delay);
    }
    let first = bench.handle.stats().expect("a report");
    assert_eq!(first.max_lateness, Duration::from_micros(300));
    assert_eq!(first.cycle, Some(PacketTime::N12));
    assert!(bench.handle.stats().is_none(), "one report per second");
    // The app ran once per cycle: 4 000 cycles per second at B = 12.
    let cycles = bench.recording.take().len();
    assert!((8_000..8_500).contains(&cycles), "{cycles} cycles");
}

/// [PROF-36]: the handle never waits. When the network thread stops taking
/// changes, the ring fills and the handle reports `Busy` at once; the
/// changes still come in order once the thread runs again. Group joins do
/// not need the network thread: they run on the handle's thread, so a
/// table's worth of them goes through while the network thread is stalled.
#[test]
fn a_stalled_network_thread_makes_the_handle_busy() {
    let mut bench = Bench::new();
    assert_eq!(
        bench.handle.join(Path::A, GROUP),
        Err(MediaError::NotStarted)
    );
    bench.handle.start(RATE).unwrap();
    let empty = table(Vec::new(), Vec::new());
    let mut accepted = 0;
    let busy = loop {
        match bench.handle.commit(&empty, MediaTime(0)) {
            Ok(()) => accepted += 1,
            Err(error) => break error,
        }
    };
    assert_eq!(busy, MediaError::Busy);
    assert!(accepted > 0);
    // Room for one group per RX flow of the receiver (2 × 4).
    for n in 1..=8 {
        bench
            .handle
            .join(Path::A, Ipv4Addr::new(239, 69, 1, n))
            .unwrap();
    }
    assert_eq!(bench.handle.joined().count(), 8);
    bench.poll(Instant::ZERO);
    assert_eq!(bench.handle.commit(&empty, MediaTime(0)), Ok(()));
}

/// [PROF-38] step 2: a network thread that wakes 3 ms late runs the missed
/// cycles in turn, and each takes only the datagrams that arrived by its
/// start. So the receive ring (L + 2N samples) never overwrites samples
/// that a missed cycle has not presented yet: every sample is presented,
/// and nothing counts late or lost.
#[test]
fn a_late_network_thread_catches_up_without_losing_samples() {
    let mut scheduler = Scheduler::new(23);
    let (sender, mut sender_clock, mut sender_media) = ideal_host(
        &mut scheduler,
        1,
        endpoint(SOURCE, EndpointKind::Source),
        Box::new(TestPattern::new(0, None)),
    );
    // The test polls the receiver's media driver, so it picks when it runs.
    let receiver = scheduler.net().add_host(HostSpec {
        name: String::from("late"),
        interfaces: Interfaces {
            a: Interface {
                address: common::address(2),
                prefix: 24,
            },
            b: None,
        },
        clock: HostClock::default(),
    });
    let mut view = scheduler.net().view(receiver, Waker::noop().clone());
    let mut receiver_clock = PtpClockWriter::new();
    let (recorder, mut recording) = Recorder::new(0, CHANNELS, 16_000);
    let (mut driver, mut receiver_media) = MediaDriver::new(
        &mut view,
        Waker::noop().clone(),
        MediaConfig {
            port: Ports::default().media,
            endpoints: vec![endpoint(SINK, EndpointKind::Sink)],
            max_tx_flows: 4,
            max_rx_flows: 4,
            cut_waker: None,
        },
        receiver_clock.reader(),
        Box::new(recorder),
    )
    .unwrap();
    receiver_media.start(RATE).unwrap();
    let (sender_table, receiver_table) = flows(common::address(2));
    receiver_media.join(Path::A, GROUP).unwrap();
    receiver_media
        .commit(&receiver_table, MediaTime(0))
        .unwrap();
    sender_media.commit(&sender_table, MediaTime(0)).unwrap();
    let base = PtpTimestamp::new(1_790_000_000, 0).unwrap();
    for (clock, host) in [(&mut sender_clock, sender), (&mut receiver_clock, receiver)] {
        clock.set_time(scheduler.net().clock(host).now(), base);
        clock.set_valid(true);
    }

    let start = scheduler.now();
    let stall = start.saturating_add(Duration::from_secs(1));
    let end = start.saturating_add(Duration::from_millis(2_500));
    let (mut now, mut stalled) = (start, false);
    while now < end {
        let mut next = driver.poll(now, &mut view).unwrap();
        if !stalled && next >= stall {
            next = next.saturating_add(Duration::from_millis(3));
            stalled = true;
        }
        scheduler.run_until(next);
        now = next;
    }

    let exact = |(time, channel, sample): &(u64, u16, i32)| {
        *sample == test_pattern(*channel, MediaTime(time - u64::from(LATENCY))).get()
    };
    let samples: Vec<_> = presented(&recording.take()).collect();
    let first = samples.iter().position(exact).expect("the pattern comes");
    assert!(samples[first..].iter().all(exact));
    let stats = receiver_media.stats().expect("a report");
    assert!(stats.max_lateness >= Duration::from_millis(3));
    for flow in &stats.rx {
        assert_eq!((flow.late, flow.lost), (0, 0), "{flow:?}");
    }
}

/// One media driver on a simulated host, on a PTP clock that the test sets
/// by hand.
fn ideal_host(
    scheduler: &mut Scheduler,
    n: u8,
    endpoint: EndpointDecl,
    app: Box<dyn AudioApp>,
) -> (HostId, PtpClockWriter, MediaHandle) {
    let host = scheduler.net().add_host(HostSpec {
        name: format!("ideal {n}"),
        interfaces: Interfaces {
            a: Interface {
                address: common::address(n),
                prefix: 24,
            },
            b: None,
        },
        clock: HostClock::default(),
    });
    let writer = PtpClockWriter::new();
    let mut runtime = scheduler.host(host);
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "tunnel-media",
            class: DriverClass::Realtime,
        })
        .unwrap();
    let (driver, mut handle) = MediaDriver::new(
        &mut worker.net,
        worker.waker.clone(),
        MediaConfig {
            port: Ports::default().media,
            endpoints: vec![endpoint],
            max_tx_flows: 4,
            max_rx_flows: 4,
            cut_waker: None,
        },
        writer.reader(),
        app,
    )
    .unwrap();
    runtime.start(worker, Box::new(driver)).unwrap();
    handle.start(RATE).unwrap();
    (host, writer, handle)
}

/// [TIME-37]: while the clock is not valid nothing is sent and the sinks get
/// zeros. [TIME-36]: a receiver that steps its clock drops what it
/// buffered, presents zeros until packets of its new timeline come, never
/// presents a sample at a wrong time, and does not count the slots of its
/// own step as lost. A sender that steps restarts its flows on its new
/// timeline.
#[test]
fn clock_validity_and_steps_gate_media() {
    let mut scheduler = Scheduler::new(22);
    let (recorder, mut recording) = Recorder::new(0, CHANNELS, 16_000);
    let source = endpoint(SOURCE, EndpointKind::Source);
    let (sender, mut sender_clock, mut sender_media) = ideal_host(
        &mut scheduler,
        1,
        source,
        Box::new(TestPattern::new(0, None)),
    );
    let sink = endpoint(SINK, EndpointKind::Sink);
    let (receiver, mut receiver_clock, mut receiver_media) =
        ideal_host(&mut scheduler, 2, sink, Box::new(recorder));
    let (sender_table, receiver_table) = flows(common::address(2));
    receiver_media.join(Path::A, GROUP).unwrap();
    receiver_media
        .commit(&receiver_table, MediaTime(0))
        .unwrap();
    sender_media.commit(&sender_table, MediaTime(0)).unwrap();
    let local = |scheduler: &Scheduler, host| scheduler.net().clock(host).now();
    let step = 10_000_000; // 10 ms: 480 samples.
    let exact = |(time, channel, sample): &(u64, u16, i32)| {
        *sample == test_pattern(*channel, MediaTime(time - u64::from(LATENCY))).get()
    };
    // Zeros until the pattern starts, then only the pattern.
    let zeros_then_exact = |scheduler: &mut Scheduler, recording: &mut Recording| {
        recording.take();
        scheduler.run_for(Duration::from_millis(1_200));
        let samples: Vec<_> = presented(&recording.take()).collect();
        let first = samples.iter().position(exact).expect("the pattern comes");
        assert!(samples[..first].iter().all(|&(_, _, sample)| sample == 0));
        assert!(samples[first..].iter().all(exact));
    };

    // Not valid: nothing goes out.
    scheduler.net().set_capture(true);
    scheduler.run_for(Duration::from_millis(200));
    let media_port = Ports::default().media;
    assert!(
        scheduler
            .net()
            .take_capture()
            .iter()
            .all(|packet| packet.from.port() != media_port)
    );

    // Valid on one timescale: the pattern flows.
    let base = PtpTimestamp::new(1_790_000_000, 0).unwrap();
    sender_clock.set_time(local(&scheduler, sender), base);
    receiver_clock.set_time(local(&scheduler, receiver), base);
    sender_clock.set_valid(true);
    receiver_clock.set_valid(true);
    zeros_then_exact(&mut scheduler, &mut recording);

    // The receiver steps 10 ms ahead: every packet is late there now. The
    // slots that its step skipped are not lost.
    receiver_clock.step(local(&scheduler, receiver), step);
    let mut reports = Vec::new();
    for _ in 0..2 {
        recording.take();
        scheduler.run_for(Duration::from_millis(1_200));
        assert!(presented(&recording.take()).all(|(_, _, sample)| sample == 0));
        reports.push(receiver_media.stats().expect("a report"));
    }
    for (first, second) in reports[0].rx.iter().zip(&reports[1].rx) {
        assert_eq!(second.received, first.received, "{second:?}");
        assert!(second.late > first.late);
        assert_eq!((first.lost, second.lost), (0, 0), "{second:?}");
    }

    // Back onto the sender's timeline: zeros, then the pattern again.
    receiver_clock.step(local(&scheduler, receiver), -step);
    zeros_then_exact(&mut scheduler, &mut recording);

    // The sender steps forward and back: its flows restart on each new
    // timeline, and the receiver follows.
    for delta in [step, -step] {
        sender_clock.step(local(&scheduler, sender), delta);
        scheduler.run_for(Duration::from_millis(200));
    }
    zeros_then_exact(&mut scheduler, &mut recording);
}
