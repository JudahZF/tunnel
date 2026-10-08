//! The production path end to end: two host devices on real UDP sockets,
//! reader threads and driver threads in this process (`Device::start`:
//! `ThreadRuntime`, `UdpNet`, `FileStore`, mDNS), set up by the `tunnel`
//! binary as an operator would.
//!
//! A device drops every control datagram from 127.0.0.0/8 except
//! `CreateSystem` ([CTL-01]), so two devices on 127.0.0.x addresses cannot
//! adopt each other. Each test therefore runs again in a private user and
//! network namespace (`unshare`) with two addresses of 198.18.0.0/24 (the
//! RFC 2544 test range) on the namespace's own loopback interface: real
//! sockets on loopback, private ports, and no change to the host's network.
//! `TUNNEL_E2E_ADDRESSES=a/prefix,b/prefix` runs them on two addresses of
//! one subnet that the caller provides instead.

use std::env;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tunnel_core::media::test_pattern;
use tunnel_device::{Adoption, Device, DeviceConfig, DeviceStatus};
use tunnel_host::audio::AudioApp;
use tunnel_host::audio::apps::{RecordedBlock, Recorder, Recording, TestPattern};
use tunnel_host::config::Ports;
use tunnel_host::net::Interfaces;
use tunnel_types::{
    ClockState, EndpointDecl, EndpointId, EndpointKind, Interface, LatencyClass, MediaTime,
    SampleRate, SystemConfig,
};

/// The two path A interfaces, as `a/prefix,b/prefix`.
const ADDRESSES: &str = "TUNNEL_E2E_ADDRESSES";

/// The addresses in the private namespace.
const NAMESPACE_ADDRESSES: &str = "198.18.0.1/24,198.18.0.2/24";

/// Brings up the namespace's loopback interface with both addresses, then
/// runs its arguments.
const NAMESPACE_SETUP: &str = "ip link set lo up \
    && ip addr add 198.18.0.1/24 dev lo \
    && ip addr add 198.18.0.2/24 dev lo \
    && exec \"$@\"";

const RATE: SampleRate = SampleRate::Hz96000;
static CHANNELS: LazyLock<u16> = LazyLock::new(|| {
    let channels = env::var("TUNNEL_TEST_CHANNELS").map_or(8, |value| {
        value.parse().expect("TUNNEL_TEST_CHANNELS is an integer")
    });
    assert!((1..=128).contains(&channels), "channels are in 1..=128");
    channels
});

/// The host-class one-way latency target (README).
const HOST_TARGET: Duration = Duration::from_millis(2);

/// Ports above 1024. Each device binds its control port on 127.0.0.1 too
/// ([CTL-01]), so the two control ports differ.
const CONTROL_A: u16 = 15_141;
const CONTROL_B: u16 = 15_143;

/// How long the sink records the routed pattern.
const RECORD: Duration = Duration::from_secs(4);

fn ports(control: u16) -> Ports {
    Ports {
        control,
        media: 15_140,
        product: 15_142,
        ptp_event: 15_319,
        ptp_general: 15_320,
    }
}

fn endpoint(id: &str, kind: EndpointKind, label: &str) -> EndpointDecl {
    EndpointDecl {
        id: EndpointId(uuid::Uuid::parse_str(id).unwrap().into_bytes()),
        kind,
        channel_count: *CHANNELS,
        label: label.into(),
        channel_labels: None,
    }
}

/// The state directories of one run, removed at the end.
struct StateDirs(PathBuf);

impl Drop for StateDirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One device of the test.
struct Node {
    device: Device,
    dir: PathBuf,
    interface: Interface,
    control: u16,
}

impl Node {
    fn start(
        dirs: &StateDirs,
        name: &str,
        interface: Interface,
        control: u16,
        endpoint: EndpointDecl,
        app: Box<dyn AudioApp>,
    ) -> Self {
        let mut config = DeviceConfig::host(
            name,
            Interfaces {
                a: interface,
                b: None,
            },
        );
        config.ports = ports(control);
        config.endpoints = vec![endpoint];
        let dir = dirs.0.join(name);
        let device = Device::start(config, &dir, app).expect("the device starts");
        Self {
            device,
            dir,
            interface,
            control,
        }
    }

    fn control(&self) -> String {
        SocketAddrV4::new(self.interface.address, self.control).to_string()
    }

    fn status(&self) -> DeviceStatus {
        self.device.status()
    }
}

/// Runs `tunnel --json <args>` and returns its output.
fn tunnel(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_tunnel"))
        .arg("--json")
        .args(args)
        .output()
        .expect("the tunnel binary runs");
    assert!(
        output.status.success(),
        "tunnel {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

/// Waits up to `limit` for `done`.
fn wait_for(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(100));
    }
}

/// The two interfaces of the run. Without them, runs `test` again in a
/// private user and network namespace that has them, passes its output
/// on, and returns `None`.
fn interfaces_or_namespace(test: &str) -> Option<[Interface; 2]> {
    let Ok(addresses) = env::var(ADDRESSES) else {
        let output = Command::new("unshare")
            .args(["--user", "--map-root-user", "--net", "--"])
            .args(["sh", "-c", NAMESPACE_SETUP, "sh"])
            .arg(env::current_exe().unwrap())
            .args([test, "--exact", "--include-ignored", "--nocapture"])
            .env(ADDRESSES, NAMESPACE_ADDRESSES)
            .output()
            .expect(
                "unshare runs: the test needs unprivileged user namespaces, \
                 or TUNNEL_E2E_ADDRESSES with two non-loopback addresses",
            );
        let stdout = String::from_utf8_lossy(&output.stdout);
        print!("{stdout}");
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "the test failed in the namespace");
        assert!(stdout.contains("1 passed"), "the test did not run");
        return None;
    };
    let interfaces: Vec<Interface> = addresses
        .split(',')
        .map(|text| {
            let (address, prefix) = text.split_once('/').expect("address/prefix");
            Interface {
                address: address.parse().unwrap(),
                prefix: prefix.parse().unwrap(),
            }
        })
        .collect();
    Some(interfaces.try_into().expect("two interfaces"))
}

/// One media report: the smallest arrival margin of the sink's flow and the
/// largest cycle lateness of each device ([TIME-44], [PROF-39]).
struct Report {
    margin_us: Option<i32>,
    source_lateness: Duration,
    sink_lateness: Duration,
}

/// What the sink presented after the route, and what the tools reported.
struct Routed {
    blocks: Vec<RecordedBlock>,
    /// The media time of the first presented pattern sample: T + L.
    first: u64,
    /// The flow's declared latency L in samples.
    latency: u64,
    /// All sink RX flows in `tunnel telemetry`.
    rx: Vec<Value>,
    reports: Vec<Report>,
    flow_count: usize,
}

/// The test-pattern source device `a` and the recording sink device `b`,
/// and the `tunnel` arguments that reach the master on `a`.
struct Pair {
    a: Node,
    b: Node,
    master: [String; 6],
    /// Declared last: the devices stop before their state goes.
    _dirs: StateDirs,
}

impl Pair {
    /// `tunnel --json <args>` with the master arguments.
    fn tunnel(&self, args: &[&str]) -> Value {
        let mut all = args.to_vec();
        all.extend(self.master.iter().map(String::as_str));
        tunnel(&all)
    }

    /// Creates a system on `a` ([DISC-09], [DISC-10]) and adopts `b`
    /// ([DISC-18] to [DISC-29]), which locks to `a` and registers. Waits
    /// until the master has made both endpoints active ([ROUTE-56]).
    fn form_system(&self) {
        let created = tunnel(&[
            "create-system",
            "--port",
            &CONTROL_A.to_string(),
            "--rate",
            &RATE.hz().to_string(),
        ]);
        let Adoption::Adopted { system, .. } = self.a.status().adoption else {
            panic!("a is not adopted after create-system");
        };
        assert_eq!(created["system"], system.to_string());
        wait_for(Duration::from_secs(5), "a becomes master", || {
            self.a.status().master
        });

        let b_id = self.b.device.id().to_string();
        let adopted = self.tunnel(&["adopt", &b_id, &self.b.control()]);
        assert_eq!(adopted["adopted"], b_id);
        wait_for(Duration::from_secs(20), "b locks and registers", || {
            let status = self.b.status();
            status.registered && status.clock == Some(ClockState::Locked)
        });
        wait_for(Duration::from_secs(10), "both endpoints are active", || {
            let endpoints = self.tunnel(&["list", "endpoints"]);
            let endpoints = endpoints.as_array().unwrap();
            endpoints.len() == 2 && endpoints.iter().all(|e| !e["active_host"].is_null())
        });
    }

    /// Takes what `recording` holds for [`RECORD`], and one media report of
    /// each device per second.
    fn record(&self, recording: &mut Recording) -> (Vec<RecordedBlock>, Vec<Report>) {
        let mut blocks = Vec::new();
        let mut reports = Vec::new();
        let end = Instant::now() + RECORD;
        let mut next_report = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            thread::sleep(Duration::from_millis(50));
            blocks.extend(recording.take());
            if Instant::now() >= next_report {
                next_report += Duration::from_secs(1);
                let media = |node: &Node| node.status().media.expect("media telemetry");
                let (source, sink) = (media(&self.a), media(&self.b));
                reports.push(Report {
                    margin_us: sink.rx.iter().filter_map(|rx| rx.margin_us).min(),
                    source_lateness: source.max_lateness,
                    sink_lateness: sink.max_lateness,
                });
            }
        }
        (blocks, reports)
    }
}

/// Starts a test-pattern source device and a recording sink device, forms
/// a system of them with the `tunnel` binary, and routes every source
/// channel to the sink ([ROUTE-35]). Checks that the flow is host class
/// with L within the host-class target, then records for [`RECORD`].
fn route_the_pattern([interface_a, interface_b]: [Interface; 2]) -> Routed {
    let dirs = StateDirs(env::temp_dir().join(format!("tunnel-e2e-{}", std::process::id())));
    let source = endpoint(
        "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f6071",
        EndpointKind::Source,
        "pattern",
    );
    let sink = endpoint(
        "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f6072",
        EndpointKind::Sink,
        "sink",
    );
    let (recorder, mut recording) = Recorder::new(0, *CHANNELS, 8_000);
    let a = Node::start(
        &dirs,
        "a",
        interface_a,
        CONTROL_A,
        source.clone(),
        Box::new(TestPattern::new(0, None)),
    );
    let b = Node::start(
        &dirs,
        "b",
        interface_b,
        CONTROL_B,
        sink.clone(),
        Box::new(recorder),
    );
    let master = [
        "--state-dir".to_owned(),
        a.dir.to_str().unwrap().to_owned(),
        "--interface".to_owned(),
        format!("{}/{}", interface_a.address, interface_a.prefix),
        "--master".to_owned(),
        a.control(),
    ];
    let pair = Pair {
        a,
        b,
        master,
        _dirs: dirs,
    };
    pair.form_system();

    recording.take();
    let reply = pair.tunnel(&[
        "route",
        "add",
        &source.id.to_string(),
        "0",
        &sink.id.to_string(),
        "0",
        &CHANNELS.to_string(),
    ]);
    let at = reply["at"].as_u64().expect("a commit time");
    let flows = pair.tunnel(&["list", "flows"]);
    let flows = flows.as_array().unwrap();
    assert!(!flows.is_empty(), "the route creates flows");
    let latency = u64::from(SystemConfig::defaults(RATE).latency(LatencyClass::Host));
    let mut routed_channels = 0;
    for flow in flows {
        assert_eq!(flow["latency_class"], "host");
        assert_eq!(flow["declared_latency"].as_u64(), Some(latency));
        routed_channels += flow["tx"]["channels"].as_array().unwrap().len();
    }
    assert_eq!(routed_channels, usize::from(*CHANNELS));
    let latency_time = Duration::from_secs(latency) / RATE.hz();
    assert!(latency_time <= HOST_TARGET, "L = {latency_time:?}");

    let (blocks, reports) = pair.record(&mut recording);
    let b_id = pair.b.device.id().to_string();
    let telemetry = pair.tunnel(&["telemetry", "--device", &b_id]);
    Routed {
        blocks,
        first: at + latency,
        latency,
        rx: telemetry[0]["status"]["rx"].as_array().unwrap().clone(),
        reports,
        flow_count: flows.len(),
    }
}

/// How the presented samples compare with the pattern.
struct Presented {
    /// Samples at or after T + L that equal the pattern at t − L.
    exact: u64,
    /// Samples at or after T + L that are zero instead: dropouts.
    dropouts: u64,
}

/// Checks every presented sample: zero before T + L ([TIME-48]); after it,
/// the pattern of source channel k at t − L on sink channel k ([TIME-38]
/// to [TIME-40]), or zero where a sample is missing. Any other value fails:
/// a changed sample or a wrong latency.
fn compare(run: &Routed) -> Presented {
    let mut presented = Presented {
        exact: 0,
        dropouts: 0,
    };
    for block in &run.blocks {
        let frames = block.samples.len() / usize::from(*CHANNELS);
        for (samples, channel) in block.samples.chunks(frames).zip(0..) {
            for (time, &sample) in (block.time.0..).zip(samples) {
                if time < run.first {
                    assert_eq!(sample, 0, "channel {channel} at {time}, before T + L");
                } else if sample == test_pattern(channel, MediaTime(time - run.latency)).get() {
                    presented.exact += 1;
                } else {
                    assert_eq!(sample, 0, "channel {channel} at {time}");
                    presented.dropouts += 1;
                }
            }
        }
    }
    presented
}

/// Prints the measurements of a run.
fn print_measurements(run: &Routed, presented: &Presented) {
    eprintln!(
        "measured: L = {} samples ({} µs); {} samples exact, {} dropped",
        run.latency,
        (Duration::from_secs(run.latency) / RATE.hz()).as_micros(),
        presented.exact,
        presented.dropouts,
    );
    eprintln!(
        "  sink RX in tunnel telemetry: {}",
        serde_json::to_string(&run.rx).unwrap()
    );
    for (second, report) in (1..).zip(&run.reports) {
        eprintln!(
            "  report {second}: arrival margin min {} µs; cycle lateness max: source {} µs, sink {} µs",
            report
                .margin_us
                .map_or_else(|| "-".to_owned(), |margin| margin.to_string()),
            report.source_lateness.as_micros(),
            report.sink_lateness.as_micros(),
        );
    }
}

/// [PROF-38], [TIME-38] to [TIME-40], [DISC-09] to [DISC-29], [ROUTE-35]:
/// on the production runtime, `tunnel create-system`, `tunnel adopt` and
/// `tunnel route add` connect one device's test pattern to another
/// device's sink. Each sample arrives unchanged and is presented exactly
/// the flow's declared latency L (within the host-class target) after its
/// timestamp, for seconds of samples. `tunnel telemetry` reports the flow.
/// The margins and the cycle lateness go to the test output.
#[test]
fn the_production_path_carries_the_test_pattern() {
    let Some(interfaces) = interfaces_or_namespace("the_production_path_carries_the_test_pattern")
    else {
        return;
    };
    let run = route_the_pattern(interfaces);
    let presented = compare(&run);
    print_measurements(&run, &presented);
    assert!(
        presented.exact > 2 * u64::from(RATE.hz()) * u64::from(*CHANNELS),
        "{} exact",
        presented.exact
    );
    assert_eq!(run.rx.len(), run.flow_count);
    for rx in &run.rx {
        assert!(rx["received"].as_u64().unwrap() > 0, "{rx}");
        assert!(rx["margin_us"].is_i64(), "{rx}");
    }
}

/// [TIME-44] to [TIME-47], [PROF-38]: no sample of the routed pattern is
/// missing, no slot is late or lost, and the margin is positive: the
/// host-class latency holds for every packet.
#[test]
#[ignore = "needs real-time priority (PROF-35): without it (RLIMIT_RTPRIO 0) the \
            normal-priority media threads stall 0.25 to 3 ms, and a sender stall \
            longer than L (1.5 ms) sends packets late; they count late and the \
            sink presents zeros for them"]
fn every_sample_arrives_within_the_declared_latency() {
    let Some(interfaces) =
        interfaces_or_namespace("every_sample_arrives_within_the_declared_latency")
    else {
        return;
    };
    let run = route_the_pattern(interfaces);
    let presented = compare(&run);
    print_measurements(&run, &presented);
    assert_eq!(presented.dropouts, 0, "dropped samples");
    assert!(
        presented.exact > 2 * u64::from(RATE.hz()) * u64::from(*CHANNELS),
        "{} exact",
        presented.exact
    );
    assert_eq!(run.rx.len(), run.flow_count);
    for rx in &run.rx {
        assert_eq!(
            (rx["late"].as_u64(), rx["lost"].as_u64()),
            (Some(0), Some(0)),
            "{rx}"
        );
        assert!(rx["margin_us"].as_i64().unwrap() > 0, "{rx}");
    }
}
