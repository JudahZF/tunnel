//! Co-simulation: the board fabric clock driver
//! (`tunnel_host::ptp::fabric::BridgeClock`) against the Verilated RTL of
//! the PS clock bridge, `tunnel_disciplined_clock` and `tunnel_clock_pps`
//! at 125 MHz.
//!
//! Ignored by default: `fpga/clock/tests/cosim/run.py` builds the model and
//! runs these tests with `TUNNEL_CLOCK_COSIM` set to its binary. Every AXI
//! access must get OKAY: on the board UIO cannot report an SLVERR.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use tunnel_host::mac::registers::Registers;
use tunnel_host::ptp::fabric::{BridgeClock, PpsEdge};
use tunnel_host::ptp::hardware::{FabricAction, FabricClock, FabricClockError};
use tunnel_ptp::FrequencyAdjust;
use tunnel_types::{ClockState, PtpTimestamp, SampleRate};

const REF_HZ: u128 = 125_000_000;
const Q32: u128 = 1 << 32;
const NS_PER_S: u128 = 1_000_000_000;

struct Cosim {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Cosim {
    fn ask(&mut self, line: &str) -> String {
        writeln!(self.input, "{line}").unwrap();
        self.input.flush().unwrap();
        let mut reply = String::new();
        self.output.read_line(&mut reply).unwrap();
        let reply = reply.trim_end().to_owned();
        assert!(
            !reply.starts_with("ERR") && !reply.is_empty(),
            "{line}: {reply}"
        );
        reply
    }
}

impl Drop for Cosim {
    fn drop(&mut self) {
        let _ = writeln!(self.input, "QUIT");
        let _ = self.input.flush();
        let _ = self.child.wait();
    }
}

/// The co-simulation as the driver's register bus. Every access must get
/// OKAY.
#[derive(Clone)]
struct Bus(Arc<Mutex<Cosim>>);

impl Bus {
    fn start() -> Self {
        let binary = std::env::var_os("TUNNEL_CLOCK_COSIM").expect(
            "TUNNEL_CLOCK_COSIM: run fpga/clock/tests/cosim/run.py, which builds the model",
        );
        let mut child = Command::new(binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the co-simulation");
        let input = BufWriter::new(child.stdin.take().unwrap());
        let output = BufReader::new(child.stdout.take().unwrap());
        Self(Arc::new(Mutex::new(Cosim {
            child,
            input,
            output,
        })))
    }

    fn ask(&self, line: &str) -> String {
        self.0.lock().unwrap().ask(line)
    }

    fn run(&self, cycles: u64) {
        self.ask(&format!("RUN {cycles}"));
    }

    fn cycle(&self) -> u128 {
        self.ask("CYCLE").parse().unwrap()
    }

    /// The live reading in 2^-32 ns, and `time_valid`.
    fn time(&self) -> (u128, bool) {
        let reply = self.ask("TIME");
        let fields: Vec<u128> = reply.split(' ').map(|f| f.parse().unwrap()).collect();
        (
            ((fields[0] * NS_PER_S + fields[1]) << 32) | fields[2],
            fields[3] == 1,
        )
    }

    /// The next PPS pulse: the reading at its rising edge in 2^-32 ns, and
    /// its high cycles.
    fn pulse(&self) -> Option<(u128, u128)> {
        let reply = self.ask("PPS");
        if reply == "none" {
            return None;
        }
        let fields: Vec<u128> = reply.split(' ').map(|f| f.parse().unwrap()).collect();
        Some((
            ((fields[0] * NS_PER_S + fields[1]) << 32) | fields[2],
            fields[3],
        ))
    }

    fn stats(&self) -> String {
        self.ask("STATS")
    }
}

impl Registers for Bus {
    fn read(&mut self, offset: u32) -> u32 {
        let reply = self.ask(&format!("R {offset:x}"));
        let (data, resp) = reply.split_once(' ').unwrap();
        assert_eq!(resp, "0", "read {offset:#x}: SLVERR");
        u32::from_str_radix(data, 16).unwrap()
    }

    fn write(&mut self, offset: u32, value: u32) {
        let resp = self.ask(&format!("W {offset:x} {value:x}"));
        assert_eq!(resp, "0", "write {offset:#x} = {value:#x}: SLVERR");
    }
}

/// The increment per reference cycle in 2^-32 ns at `ppt`
/// (`fpga/clock/README.md`, "Exact time").
fn increment(ppt: i64) -> u128 {
    let scale = u128::try_from(1_000_000_000_000_i128 + i128::from(ppt)).unwrap();
    let numerator = NS_PER_S * Q32 * scale;
    let denominator = REF_HZ * 1_000_000_000_000;
    (numerator + denominator / 2) / denominator
}

fn q32(time: PtpTimestamp) -> u128 {
    time.as_nanos() << 32
}

fn open(bus: &Bus) -> BridgeClock<Bus> {
    let clock = BridgeClock::open(bus.clone(), SampleRate::Hz96000).unwrap();
    assert_eq!(clock.reference_hz(), 125_000_000);
    clock
}

/// Steps the clock so that it reads about `target` ns: a little later,
/// by the cycles that the step takes.
fn step_to(clock: &mut BridgeClock<Bus>, target: u128) {
    let now = clock.snapshot().unwrap().time().unwrap().as_nanos();
    let delta = i128::try_from(target).unwrap() - i128::try_from(now).unwrap();
    clock.apply(FabricAction::Step(delta)).unwrap();
}

/// SEED, FREQUENCY, STEP and STATE from the driver reach the RTL with the
/// exact contract: time runs at the exact increment of the applied
/// frequency, a snapshot lies between two live readings, a step moves the
/// time by exactly its delta, and each refusal returns its response code.
#[test]
#[ignore = "needs the Verilated model: fpga/clock/tests/cosim/run.py"]
fn commands_follow_the_contract() {
    let bus = Bus::start();
    let mut clock = open(&bus);
    let mut refused = 0;
    let mut expect_refused = |result: Result<u64, FabricClockError>, code| {
        assert_eq!(result, Err(FabricClockError::Refused(code)));
        refused += 1;
    };
    assert_eq!(clock.now(), None);
    expect_refused(clock.set_state(ClockState::Locked, true), 4);
    expect_refused(clock.apply(FabricAction::Step(1)), 4);

    let seed = PtpTimestamp::new(1_790_000_037, 250_000_000).unwrap();
    assert_eq!(clock.apply(FabricAction::Seed(seed)), Ok(1));
    let (start, _) = bus.time();
    assert!(start >= q32(seed) && start < q32(seed) + (1_000_000 << 32));
    let (t0, c0) = (bus.time().0, bus.cycle());
    bus.run(125_000);
    let (t1, c1) = (bus.time().0, bus.cycle());
    assert_eq!(t1 - t0, (c1 - c0) * increment(0), "nominal increment");

    let before = bus.time().0;
    let reading = q32(clock.now().unwrap());
    let after = bus.time().0;
    assert!(
        before >> 32 <= reading >> 32 && reading <= after,
        "snapshot outside the live readings"
    );

    clock
        .apply(FabricAction::Frequency(FrequencyAdjust(200_000_000)))
        .unwrap();
    let (t0, c0) = (bus.time().0, bus.cycle());
    bus.run(125_000);
    let (t1, c1) = (bus.time().0, bus.cycle());
    assert_eq!(
        t1 - t0,
        (c1 - c0) * increment(200_000_000),
        "+200 ppm increment"
    );

    let delta: i128 = -1_000_000_123;
    let (t0, c0) = (bus.time().0, bus.cycle());
    assert_eq!(clock.apply(FabricAction::Step(delta)), Ok(2));
    let (t1, c1) = (bus.time().0, bus.cycle());
    let moved = i128::try_from(t1).unwrap() - i128::try_from(t0).unwrap();
    let ticks = i128::try_from((c1 - c0) * increment(200_000_000)).unwrap();
    // The accept edge loads the predicted pre-tick reading + delta: that
    // edge has no increment of its own (`fpga/clock/README.md`).
    let inc = i128::try_from(increment(200_000_000)).unwrap();
    assert_eq!(
        moved,
        ticks - inc + (delta << 32),
        "step over {} cycles",
        c1 - c0
    );

    assert_eq!(clock.set_state(ClockState::Acquiring, false), Ok(2));
    assert!(!bus.time().1);
    assert_eq!(clock.set_state(ClockState::Locked, true), Ok(2));
    assert!(bus.time().1);
    let snapshot = clock.snapshot().unwrap();
    assert_eq!(
        (snapshot.state, snapshot.time_valid, snapshot.timeline),
        (2, true, 2)
    );
    assert_eq!(snapshot.frequency_ppt, 200_000_000);
    let media = u128::from(snapshot.media);
    let expected_media = u128::from(snapshot.seconds) * 96_000
        + u128::from(snapshot.nanoseconds) * 96_000 / NS_PER_S;
    assert!(
        media.abs_diff(expected_media) <= 1,
        "media {media} for {snapshot:?}"
    );

    expect_refused(
        clock.apply(FabricAction::Frequency(FrequencyAdjust(600_000_000))),
        5,
    );
    assert_eq!(clock.set_state(ClockState::Master, true), Ok(2));
    expect_refused(clock.apply(FabricAction::Seed(seed)), 2);
    expect_refused(clock.apply(FabricAction::Step(1)), 2);
    assert_eq!(clock.snapshot().unwrap().timeline, 2);
    println!("{} commands_refused={refused}", bus.stats());
}

/// The PPS pin rises 1 to 2 increments after each PTP second, also with a
/// fractional increment; the edge record that the driver reads is the
/// reading at the pin's rising edge; the pulse falls 1 to 2 increments
/// after second + width. A step across a second, a disabled PPS and
/// invalid time give no pulse.
#[test]
#[ignore = "needs the Verilated model: fpga/clock/tests/cosim/run.py"]
fn pps_marks_each_second() {
    const WIDTH_NS: u128 = 2_000;
    const RUN: u64 = 5_000;
    let bus = Bus::start();
    let mut clock = open(&bus);
    clock
        .apply(FabricAction::Seed(
            PtpTimestamp::new(100, 999_980_000).unwrap(),
        ))
        .unwrap();
    clock.set_state(ClockState::Locked, true).unwrap();
    clock
        .set_pps(true, u32::try_from(WIDTH_NS).unwrap())
        .unwrap();
    assert_eq!(clock.pps_edge(), Ok(None));

    let mut count = 0;
    let mut expect_pulse = |clock: &mut BridgeClock<Bus>, second: u128, ppt: i64| {
        bus.run(RUN);
        let (rise, high) = bus.pulse().expect("a PPS pulse");
        let inc = increment(ppt);
        let lag = rise - ((second * NS_PER_S) << 32);
        assert!(
            (inc..2 * inc).contains(&lag),
            "rise {lag} after the second, increment {inc}"
        );
        let fall = rise + high * inc;
        let fall_lag = fall - (((second * NS_PER_S) + WIDTH_NS) << 32);
        assert!(
            (inc..2 * inc).contains(&fall_lag),
            "fall {fall_lag} after second + width"
        );
        count += 1;
        let edge = clock.pps_edge().unwrap().unwrap();
        let recorded = q32(edge.time) | u128::from(edge.fraction);
        assert_eq!(
            (edge.count, recorded),
            (count, rise),
            "edge record {edge:?}"
        );
    };
    expect_pulse(&mut clock, 101, 0);

    // A fractional increment: +123.456789 ppm.
    let ppt = 123_456_789;
    clock
        .apply(FabricAction::Frequency(FrequencyAdjust(ppt)))
        .unwrap();
    step_to(&mut clock, 102 * NS_PER_S - 20_000);
    expect_pulse(&mut clock, 102, ppt);

    let quiet = |clock: &mut BridgeClock<Bus>, why: &str| {
        bus.run(RUN);
        assert_eq!(bus.pulse(), None, "a pulse with {why}");
        assert!(matches!(
            clock.pps_edge(),
            Ok(Some(PpsEdge { count: 2, .. }))
        ));
    };
    step_to(&mut clock, 103 * NS_PER_S + 30_000);
    quiet(&mut clock, "a step across the second");
    step_to(&mut clock, 104 * NS_PER_S - 20_000);
    clock
        .set_pps(false, u32::try_from(WIDTH_NS).unwrap())
        .unwrap();
    quiet(&mut clock, "the PPS off");
    clock
        .set_pps(true, u32::try_from(WIDTH_NS).unwrap())
        .unwrap();
    clock.set_state(ClockState::Acquiring, false).unwrap();
    step_to(&mut clock, 105 * NS_PER_S - 20_000);
    quiet(&mut clock, "time not valid");

    clock.set_state(ClockState::Locked, true).unwrap();
    step_to(&mut clock, 106 * NS_PER_S - 20_000);
    expect_pulse(&mut clock, 106, ppt);
    println!("{} commands_refused=0", bus.stats());
}
