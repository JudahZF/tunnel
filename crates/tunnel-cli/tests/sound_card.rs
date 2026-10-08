//! The Linux sound card end to end (09 section 5.5, CT-PROF-07).
//!
//! Two `tunnel run` processes and a private PipeWire daemon run in a private
//! user and network namespace, as in `production.rs`. Device `b` is the
//! sound card (`--app pipewire`); device `a` loops its sink back to its
//! source. `pw-play` plays a signal into b's playback node: it goes over the
//! network to `a`, back to `b`, and `pw-record` records it from b's capture
//! node. Every frame must come back bit-exact and in order.
//!
//! By default the private daemon has no session manager and the test links
//! the nodes with `pw-link`. `TUNNEL_TEST_WIREPLUMBER` enables policy
//! auto-linking. Ignored by default: it
//! needs unprivileged user namespaces and the PipeWire tools (`pipewire`,
//! `pw-play`, `pw-record`, `pw-link`). It passes reliably only with
//! real-time priority ([PROF-35]): a network cycle more than B samples late
//! leaves a capture block incomplete when the card's cycle starts. The test
//! prints the largest lateness of each device.

#![cfg(all(feature = "pipewire", target_os = "linux"))]

use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// Set in the namespace run of the test.
const INSIDE: &str = "TUNNEL_SOUND_CARD_NAMESPACE";

struct Case {
    rate: u32,
    channels: usize,
    frames: usize,
    wireplumber: bool,
    soak_seconds: Option<u64>,
    keep_artifacts: bool,
}

static CASE: LazyLock<Case> = LazyLock::new(|| {
    let rate = env::var("TUNNEL_TEST_RATE").map_or(96_000, |value| {
        value.parse().expect("TUNNEL_TEST_RATE is an integer")
    });
    assert!(matches!(rate, 48_000 | 96_000), "rate is 48000 or 96000");
    let channels = env::var("TUNNEL_TEST_CHANNELS").map_or(2, |value| {
        value.parse().expect("TUNNEL_TEST_CHANNELS is an integer")
    });
    assert!((1..=128).contains(&channels), "channels are in 1..=128");
    let seconds = env::var("TUNNEL_TEST_SECONDS").map_or(2, |value| {
        value
            .parse::<usize>()
            .expect("TUNNEL_TEST_SECONDS is an integer")
    });
    assert!(seconds > 0, "signal duration is positive");
    let soak_seconds = env::var("TUNNEL_TEST_SOAK_SECONDS").ok().map(|value| {
        let seconds = value
            .parse::<u64>()
            .expect("TUNNEL_TEST_SOAK_SECONDS is an integer");
        assert!(seconds > 0, "soak duration is positive");
        seconds
    });
    Case {
        rate,
        channels,
        frames: seconds
            .checked_mul(usize::try_from(rate).unwrap())
            .expect("signal length fits"),
        wireplumber: env::var_os("TUNNEL_TEST_WIREPLUMBER").is_some(),
        soak_seconds,
        keep_artifacts: env::var_os("TUNNEL_TEST_KEEP_ARTIFACTS").is_some(),
    }
});

fn positions() -> Vec<String> {
    match CASE.channels {
        1 => vec![String::from("MONO")],
        2 => vec![String::from("FL"), String::from("FR")],
        count => (0..count).map(|channel| format!("AUX{channel}")).collect(),
    }
}

const SOURCE_A: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0101";
const SINK_A: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0102";
const SOURCE_B: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0103";
const SINK_B: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0104";

/// The daemon: the modules that streams and links need, and no devices.
const DAEMON_CONFIG: &str = "
context.properties = { core.daemon = true core.name = pipewire-0 default.clock.allowed-rates = [ 48000 96000 ] }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-rt args = { rt.prio = 60 } flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
]
";

/// The clients: with no session manager, each stream makes its own ports.
const CLIENT_CONFIG: &str = "
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-rt args = { rt.prio = 60 } flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
]
stream.properties = { adapter.auto-port-config = { mode = dsp monitor = false control = false position = preserve } }
";

/// A child process, stopped when dropped.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Private state and logs, retained on failure or when requested.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        if CASE.keep_artifacts || thread::panicking() {
            println!("test artifacts: {}", self.0.display());
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

impl Dir {
    /// A command with the private PipeWire daemon's environment.
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env("XDG_RUNTIME_DIR", self.0.join("run"))
            .env("PIPEWIRE_RUNTIME_DIR", self.0.join("run"))
            .env("PIPEWIRE_CONFIG_DIR", self.0.join("config"))
            .env_remove("PIPEWIRE_REMOTE");
        if !CASE.wireplumber {
            command.env_remove("DBUS_SESSION_BUS_ADDRESS");
        }
        command
    }

    fn spawn(&self, program: &str, args: &[&str], log: &str) -> Process {
        let log = File::create(self.0.join(log)).unwrap();
        Process(
            self.command(program)
                .args(args)
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap_or_else(|error| panic!("{program} starts: {error}")),
        )
    }

    fn run(&self, program: &str, args: &[&str]) -> String {
        let output = self.command(program).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// The JSON lines of a `tunnel --json run` log.
    fn events(&self, log: &str) -> Vec<Value> {
        fs::read_to_string(self.0.join(log))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

fn wait_for(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(100));
    }
}

/// The requested channel count of pseudo-random 24-bit samples.
fn signal() -> Vec<Vec<i32>> {
    let mut state: u32 = 12_345;
    let mut next = move || {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7FFF_FFFF;
        i32::try_from(state >> 7).unwrap() - (1 << 23)
    };
    (0..CASE.frames)
        .map(|_| (0..CASE.channels).map(|_| next()).collect())
        .collect()
}

/// A WAV file of 32-bit frames that hold the 24-bit samples in
/// their high bits.
fn write_wav(path: &Path, frames: &[Vec<i32>]) {
    let stride = CASE.channels * 4;
    // Link every channel during two seconds of silence, before the pattern.
    let prelude = 2 * usize::try_from(CASE.rate).unwrap() * stride;
    let data = u32::try_from(prelude + frames.len() * stride).unwrap();
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&u16::try_from(CASE.channels).unwrap().to_le_bytes());
    bytes.extend_from_slice(&CASE.rate.to_le_bytes());
    bytes.extend_from_slice(&(CASE.rate * u32::try_from(stride).unwrap()).to_le_bytes());
    bytes.extend_from_slice(&u16::try_from(stride).unwrap().to_le_bytes());
    bytes.extend_from_slice(&32_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    bytes.resize(bytes.len() + prelude, 0);
    for sample in frames.iter().flatten() {
        bytes.extend_from_slice(&(sample << 8).to_le_bytes());
    }
    fs::write(path, bytes).unwrap();
}

/// The 24-bit frames of the `data` chunk of a 32-bit WAV file.
fn read_wav(path: &Path) -> Vec<Vec<i32>> {
    let bytes = fs::read(path).unwrap();
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if &bytes[at..at + 4] == b"data" {
            return body
                .chunks_exact(CASE.channels * 4)
                .map(|frame| {
                    frame
                        .chunks_exact(4)
                        .map(|word| i32::from_le_bytes(word.try_into().unwrap()) >> 8)
                        .collect()
                })
                .collect();
        }
        at += 8 + size + (size & 1);
    }
    panic!("no data chunk in {}", path.display());
}

/// Runs the test again in a private user and network namespace with two
/// addresses of 198.18.0.0/24 on its loopback interface.
fn in_namespace(test: &str) {
    let output = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--"])
        .arg(env::current_exe().unwrap())
        .args([test, "--exact", "--include-ignored", "--nocapture"])
        .env(INSIDE, "1")
        .output()
        .expect("unshare runs: the test needs unprivileged user namespaces");
    let stdout = String::from_utf8_lossy(&output.stdout);
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "the test failed in the namespace");
    assert!(stdout.contains("1 passed"), "the test did not run");
}

/// Brings up the namespace's loopback interface with the two addresses,
/// and starts the private PipeWire daemon.
fn private_daemon() -> (Dir, Process) {
    for args in [
        "link set lo up",
        "addr add 198.18.0.1/24 dev lo",
        "addr add 198.18.0.2/24 dev lo",
    ] {
        let status = Command::new("ip").args(args.split(' ')).status().unwrap();
        assert!(status.success(), "ip {args}");
    }
    let dir = Dir(env::temp_dir().join(format!(
        "tunnel-sound-card-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    )));
    fs::create_dir_all(dir.0.join("run")).unwrap();
    fs::create_dir_all(dir.0.join("config")).unwrap();
    fs::write(dir.0.join("config/pipewire.conf"), DAEMON_CONFIG).unwrap();
    fs::write(dir.0.join("config/client.conf"), CLIENT_CONFIG).unwrap();
    let daemon = dir.spawn("pipewire", &[], "pipewire.log");
    wait_for(Duration::from_secs(5), "the daemon listens", || {
        dir.0.join("run/pipewire-0").exists()
    });
    (dir, daemon)
}

/// `tunnel --json run` of one device, with its state and log in `dir`.
fn device(
    dir: &Dir,
    name: &str,
    address: &str,
    control: &str,
    endpoints: [&str; 2],
    app: &[&str],
) -> Process {
    let state = dir.0.join(name);
    let mut args = vec![
        "--json",
        "run",
        "--name",
        name,
        "--interface",
        address,
        "--state-dir",
        state.to_str().unwrap(),
        "--control-port",
        control,
        "--media-port",
        "15140",
        "--product-port",
        "15142",
        "--ptp-event-port",
        "15319",
        "--ptp-general-port",
        "15320",
        "--source",
        endpoints[0],
        "--sink",
        endpoints[1],
    ];
    args.extend_from_slice(app);
    dir.spawn(env!("CARGO_BIN_EXE_tunnel"), &args, &format!("{name}.log"))
}

/// Starts the loopback device `a` and the sound card `b`, makes a system on
/// `a`, adopts `b`, waits until the card drives its graph, and routes each
/// source to the other device's sink.
fn form_system(dir: &Dir) -> [Process; 2] {
    let a = device(
        dir,
        "a",
        "198.18.0.1/24",
        "15141",
        [
            &format!("back:{}:{SOURCE_A}", CASE.channels),
            &format!("loop:{}:{SINK_A}", CASE.channels),
        ],
        &["--app", "loopback"],
    );
    let b = device(
        dir,
        "b",
        "198.18.0.2/24",
        "15143",
        [
            &format!("pc:{}:{SOURCE_B}", CASE.channels),
            &format!("net:{}:{SINK_B}", CASE.channels),
        ],
        &["--app", "pipewire", "--quantum", "128", "--safety", "64"],
    );
    wait_for(Duration::from_secs(5), "both devices start", || {
        !dir.events("a.log").is_empty() && !dir.events("b.log").is_empty()
    });
    let tunnel = env!("CARGO_BIN_EXE_tunnel");
    let state = dir.0.join("a");
    let master = [
        "--state-dir",
        state.to_str().unwrap(),
        "--interface",
        "198.18.0.1/24",
        "--master",
        "198.18.0.1:15141",
    ];
    dir.run(
        tunnel,
        &[
            "--json",
            "create-system",
            "--port",
            "15141",
            "--rate",
            &CASE.rate.to_string(),
        ],
    );
    let id = dir.events("b.log")[0]["device"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_for(Duration::from_secs(10), "b is adopted", || {
        let mut args = vec!["--json", "adopt", &id, "198.18.0.2:15143"];
        args.extend_from_slice(&master);
        dir.command(tunnel)
            .args(&args)
            .output()
            .unwrap()
            .status
            .success()
    });
    wait_for(Duration::from_secs(10), "b registers its endpoints", || {
        last_event(dir, "b.log", "status").is_some_and(|status| status["registered"] == true)
    });
    if !CASE.wireplumber {
        wait_for(Duration::from_secs(30), "the card drives its graph", || {
            last_card(dir).is_some_and(|card| card["driving"] == true)
        });
    }
    wait_for_endpoints(dir, tunnel, &master);
    for [source, sink] in [[SOURCE_A, SINK_B], [SOURCE_B, SINK_A]] {
        let count = CASE.channels.to_string();
        let mut args = vec!["--json", "route", "add", source, "0", sink, "0", &count];
        args.extend_from_slice(&master);
        dir.run(tunnel, &args);
    }
    // A route starts at its commit time, after `route add` returns.
    wait_for(Duration::from_secs(10), "both flows arrive", || {
        ["a.log", "b.log"].iter().all(|log| {
            last_event(dir, log, "status")
                .is_some_and(|status| status["media"]["rx"][0]["received"].as_u64() > Some(0))
        })
    });
    [a, b]
}

/// Registration and endpoint publication are separate asynchronous events.
fn wait_for_endpoints(dir: &Dir, tunnel: &str, master: &[&str]) {
    wait_for(
        Duration::from_secs(15),
        "the master knows all active endpoints",
        || {
            let mut args = vec!["--json", "list", "endpoints"];
            args.extend_from_slice(master);
            let output = dir.command(tunnel).args(args).output().unwrap();
            fs::write(dir.0.join("registered-endpoints.json"), &output.stdout).unwrap();
            output.status.success()
                && serde_json::from_slice::<Value>(&output.stdout)
                    .ok()
                    .and_then(|value| value.as_array().cloned())
                    .is_some_and(|records| {
                        records.len() == 4
                            && records
                                .iter()
                                .all(|record| !record["active_host"].is_null())
                    })
        },
    );
}

/// The last event of kind `kind` in a device's log.
fn last_event(dir: &Dir, log: &str, kind: &str) -> Option<Value> {
    dir.events(log)
        .into_iter()
        .rev()
        .find(|event| event["event"] == kind)
}

/// The card's last state in b's log.
fn last_card(dir: &Dir) -> Option<Value> {
    last_event(dir, "b.log", "sound_card")
}

/// Plays `signal` into the card's playback node with `pw-play` while
/// `pw-record` records its capture node. Returns the recorded frames.
fn play_and_record(dir: &Dir, signal: &[Vec<i32>]) -> Vec<Vec<i32>> {
    let wav_out = dir.0.join("play.wav");
    let wav_in = dir.0.join("rec.wav");
    write_wav(&wav_out, signal);
    let mut recording = dir.spawn(
        "pw-record",
        &[
            "--rate",
            &CASE.rate.to_string(),
            "--channels",
            &CASE.channels.to_string(),
            "--channel-map",
            &positions().join(","),
            "--format",
            "s32",
            "--target",
            "tunnel.b.capture",
            "-P",
            r#"{ "node.name": "rec" }"#,
            wav_in.to_str().unwrap(),
        ],
        "pw-record.log",
    );
    let link = |output: &str, input: &str| {
        if CASE.wireplumber {
            return;
        }
        wait_for(Duration::from_secs(5), "pw-link", || {
            dir.command("pw-link")
                .args([output, input])
                .output()
                .unwrap()
                .status
                .success()
        });
    };
    for position in positions() {
        link(
            &format!("tunnel.b.capture:capture_{position}"),
            &format!("rec:input_{position}"),
        );
    }
    wait_for(
        Duration::from_secs(10),
        "the recording activates the graph",
        || last_card(dir).is_some_and(|card| card["driving"] == true),
    );
    let mut playing = dir.spawn(
        "pw-play",
        &[
            "--channel-map",
            &positions().join(","),
            "--target",
            "tunnel.b.playback",
            "-P",
            r#"{ "node.name": "play" }"#,
            wav_out.to_str().unwrap(),
        ],
        "pw-play.log",
    );
    for position in positions() {
        link(
            &format!("play:output_{position}"),
            &format!("tunnel.b.playback:playback_{position}"),
        );
    }
    wait_for(
        Duration::from_secs(
            u64::try_from(CASE.frames / usize::try_from(CASE.rate).unwrap()).unwrap() + 15,
        ),
        "pw-play ends",
        || playing.0.try_wait().unwrap().is_some(),
    );
    thread::sleep(Duration::from_secs(1));
    // pw-record writes the WAV header when it stops on SIGINT.
    dir.run("kill", &["-INT", &recording.0.id().to_string()]);
    recording.0.wait().unwrap();
    read_wav(&wav_in)
}

#[test]
#[ignore = "needs user namespaces and the PipeWire tools"]
fn a_signal_loops_through_pipewire_bit_exact() {
    if env::var_os(INSIDE).is_none() {
        in_namespace("a_signal_loops_through_pipewire_bit_exact");
        return;
    }
    LazyLock::force(&CASE);
    let (dir, _daemon) = private_daemon();
    let mut session_manager = CASE
        .wireplumber
        .then(|| dir.spawn("wireplumber", &["--profile", "policy"], "wireplumber.log"));
    let _devices = form_system(&dir);
    if let Some(manager) = session_manager.as_mut() {
        assert!(
            manager.0.try_wait().unwrap().is_none(),
            "WirePlumber stays running"
        );
        let graph = dir.run("pw-dump", &[]);
        fs::write(dir.0.join("graph-with-policy.json"), &graph).unwrap();
        let objects: Vec<Value> = serde_json::from_str(&graph).unwrap();
        assert!(
            objects.iter().any(|object| {
                object["info"]["props"]["application.process.binary"].as_str()
                    == Some("wireplumber")
            }),
            "WirePlumber is connected to the private daemon"
        );
    }
    if let Some(seconds) = CASE.soak_seconds {
        let output = dir
            .command("python3")
            .args([
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/pipewire_soak.py"),
                &CASE.channels.to_string(),
                &CASE.rate.to_string(),
                &seconds.to_string(),
            ])
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "the streaming soak passes");
        let card = last_card(&dir).unwrap();
        println!("sound card: {card}");
        assert_eq!(
            card["capture_missing"], 0,
            "capture frames are complete throughout the soak"
        );
        return;
    }
    let sent = signal();
    let frames = play_and_record(&dir, &sent);

    let card = last_card(&dir).unwrap();
    println!("sound card: {card}");
    // Without real-time priority a late network cycle can leave a capture
    // block incomplete when the card's cycle starts ([PROF-35]).
    for log in ["a.log", "b.log"] {
        let late = dir
            .events(log)
            .iter()
            .filter(|event| event["event"] == "status")
            .filter_map(|status| status["media"]["max_lateness_us"].as_u64())
            .max();
        println!("{log}: largest network cycle lateness {late:?} µs");
    }
    assert_eq!(
        card["capture_missing"], 0,
        "every capture frame was in the ring"
    );
    let start = frames
        .iter()
        .position(|frame| frame[0] == sent[0][0])
        .expect("the signal is in the recording");
    let back = &frames[start..];
    assert!(back.len() >= sent.len(), "the whole signal came back");
    let wrong = back
        .iter()
        .zip(&sent)
        .filter(|(got, put)| got != put)
        .count();
    assert_eq!(wrong, 0, "frames that did not come back bit-exact");
}
