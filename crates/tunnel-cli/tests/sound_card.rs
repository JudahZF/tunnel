//! The Linux sound card end to end (09 section 5.5, CT-PROF-07).
//!
//! Two `tunnel run` processes and a private PipeWire daemon run in a private
//! user and network namespace, as in `production.rs`. Device `b` is the
//! sound card (`--app pipewire`); device `a` loops its sink back to its
//! source. `pw-play` plays a signal into b's playback node: it goes over the
//! network to `a`, back to `b`, and `pw-record` records it from b's capture
//! node. Every frame must come back bit-exact and in order.
//!
//! The daemon has no session manager, so it opens no device and links
//! nothing: the test links the nodes with `pw-link`. Ignored by default: it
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
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// Set in the namespace run of the test.
const INSIDE: &str = "TUNNEL_SOUND_CARD_NAMESPACE";

const RATE: u32 = 96_000;
const QUANTUM: usize = 128;

/// Two seconds of the signal.
const FRAMES: usize = 2 * RATE as usize;

const SOURCE_A: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0101";
const SINK_A: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0102";
const SOURCE_B: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0103";
const SINK_B: &str = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f0104";

/// The daemon: the modules that streams and links need, and no devices.
const DAEMON_CONFIG: &str = "
context.properties = { core.daemon = true core.name = pipewire-0 default.clock.allowed-rates = [ 48000 96000 ] }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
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

/// The test's directory, removed at the end.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("PIPEWIRE_REMOTE");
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

/// Two channels of pseudo-random 24-bit samples.
fn signal() -> Vec<[i32; 2]> {
    let mut state: u32 = 12_345;
    let mut next = move || {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7FFF_FFFF;
        i32::try_from(state >> 7).unwrap() - (1 << 23)
    };
    (0..FRAMES).map(|_| [next(), next()]).collect()
}

/// A WAV file of 32-bit stereo frames that hold the 24-bit samples in
/// their high bits.
fn write_wav(path: &Path, frames: &[[i32; 2]]) {
    let data = u32::try_from(frames.len() * 8).unwrap();
    let mut bytes = Vec::with_capacity(44 + frames.len() * 8);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 8).to_le_bytes());
    bytes.extend_from_slice(&8_u16.to_le_bytes());
    bytes.extend_from_slice(&32_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for sample in frames.iter().flatten() {
        bytes.extend_from_slice(&(sample << 8).to_le_bytes());
    }
    fs::write(path, bytes).unwrap();
}

/// The 24-bit stereo frames of the `data` chunk of a 32-bit WAV file.
fn read_wav(path: &Path) -> Vec<[i32; 2]> {
    let bytes = fs::read(path).unwrap();
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if &bytes[at..at + 4] == b"data" {
            return body
                .chunks_exact(8)
                .map(|frame| {
                    let word =
                        |i: usize| i32::from_le_bytes(frame[i..i + 4].try_into().unwrap()) >> 8;
                    [word(0), word(4)]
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
    let dir = Dir(env::temp_dir().join(format!("tunnel-sound-card-{}", std::process::id())));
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
        [&format!("back:2:{SOURCE_A}"), &format!("loop:2:{SINK_A}")],
        &["--app", "loopback"],
    );
    let b = device(
        dir,
        "b",
        "198.18.0.2/24",
        "15143",
        [&format!("pc:2:{SOURCE_B}"), &format!("net:2:{SINK_B}")],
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
            "96000",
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
    wait_for(Duration::from_secs(30), "the card drives its graph", || {
        last_card(dir).is_some_and(|card| card["driving"] == true)
    });
    for [source, sink] in [[SOURCE_A, SINK_B], [SOURCE_B, SINK_A]] {
        let mut args = vec!["--json", "route", "add", source, "0", sink, "0", "2"];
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
fn play_and_record(dir: &Dir, signal: &[[i32; 2]]) -> Vec<[i32; 2]> {
    let wav_out = dir.0.join("play.wav");
    let wav_in = dir.0.join("rec.wav");
    write_wav(&wav_out, signal);
    let mut recording = dir.spawn(
        "pw-record",
        &[
            "--rate",
            "96000",
            "--channels",
            "2",
            "--format",
            "s32",
            "-P",
            r#"{ "node.name": "rec" }"#,
            wav_in.to_str().unwrap(),
        ],
        "pw-record.log",
    );
    let link = |output: &str, input: &str| {
        wait_for(Duration::from_secs(5), "pw-link", || {
            dir.command("pw-link")
                .args([output, input])
                .output()
                .unwrap()
                .status
                .success()
        });
    };
    link("tunnel.b.capture:capture_FL", "rec:input_FL");
    link("tunnel.b.capture:capture_FR", "rec:input_FR");
    let mut playing = dir.spawn(
        "pw-play",
        &[
            "-P",
            r#"{ "node.name": "play" }"#,
            wav_out.to_str().unwrap(),
        ],
        "pw-play.log",
    );
    link("play:output_FL", "tunnel.b.playback:playback_FL");
    link("play:output_FR", "tunnel.b.playback:playback_FR");
    wait_for(Duration::from_secs(10), "pw-play ends", || {
        playing.0.try_wait().unwrap().is_some()
    });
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
    let (dir, _daemon) = private_daemon();
    let _devices = form_system(&dir);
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
    // The two pw-link calls of each node can land in different cycles: the
    // right channel may start one cycle late.
    let left = back
        .iter()
        .zip(&sent)
        .take(QUANTUM)
        .all(|(got, put)| got[0] == put[0]);
    assert!(left, "the first cycle's left channel came back");
    let wrong = back
        .iter()
        .zip(&sent)
        .skip(QUANTUM)
        .filter(|(got, put)| got != put)
        .count();
    assert_eq!(wrong, 0, "frames that did not come back bit-exact");
}
