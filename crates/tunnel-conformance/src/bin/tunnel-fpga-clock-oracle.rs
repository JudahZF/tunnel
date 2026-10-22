//! Real PTP clock actions and exact time seeds for the FPGA clock testbench.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

use serde_json::json;
use tunnel_ptp::{
    ClockAction, ClockConfig, ClockMachine, FrequencyAdjust, Output, Profile, Received,
    StoredClock, Transmit,
};
use tunnel_types::{
    ClockRole, ClockState, ControlAddresses, DeviceId, Epoch, Instant, LatencyClass, Path,
    PtpTimestamp, SampleRate, SystemId, SystemKey,
};

const SECOND: u64 = 1_000_000_000;
const PPT: i128 = 1_000_000_000_000;
const BASE: i128 = 1_790_000_000 * SECOND as i128;

fn config(id: u8, master_capable: bool) -> ClockConfig {
    ClockConfig {
        device_id: DeviceId([2, 0, 0, 255, 254, 0, 0, id]),
        profile: Profile::Tunnel {
            system_id: SystemId([0x3b; 16]),
            key: SystemKey::from_bytes([0x42; 32]),
            master_capable,
            control: ControlAddresses {
                a: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, id), 5141),
                b: None,
            },
        },
        domain: 84,
        latency_class: LatencyClass::Hardware,
        transparent_clocks: true,
        utc_offset: Some(37),
        seed: u64::from(id),
    }
}

fn state_code(state: ClockState) -> u8 {
    match state {
        ClockState::Listening => 0,
        ClockState::Acquiring => 1,
        ClockState::Locked => 2,
        ClockState::Holdover => 3,
        ClockState::Claiming => 4,
        ClockState::Master => 5,
    }
}

struct Local {
    at: u64,
    value: i128,
    drift: i128,
    frequency: i128,
}

impl Local {
    fn read(&self, now: u64) -> i128 {
        let elapsed = i128::from(now - self.at);
        self.value + elapsed + elapsed * (self.drift + self.frequency) / PPT
    }
    fn rebase(&mut self, now: u64) {
        self.value = self.read(now);
        self.at = now;
    }
}

fn timestamp(ns: i128) -> PtpTimestamp {
    PtpTimestamp::from_nanos(u128::try_from(ns).unwrap()).unwrap()
}

fn increment(frequency: FrequencyAdjust, reference_hz: u64) -> u64 {
    let denominator = u128::from(reference_hz) * u128::try_from(PPT).unwrap();
    let numerator =
        (u128::from(SECOND) << 32) * u128::try_from(PPT + i128::from(frequency.0)).unwrap();
    u64::try_from((numerator + denominator / 2) / denominator).unwrap()
}

// Keep the deterministic fixture scenario and its output counters together.
#[allow(clippy::too_many_lines)]
fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(
        args.next()
            .ok_or("usage: tunnel-fpga-clock-oracle OUTPUT [REF_HZ]")?,
    );
    let reference_hz: u64 = args
        .next()
        .map_or(Ok(125_000_000), |s| s.to_string_lossy().parse())?;
    if !(1_000_000..=1_000_000_000).contains(&reference_hz) || args.next().is_some() {
        return Err("REF_HZ must be 1 MHz through 1 GHz".into());
    }
    fs::create_dir_all(&output)?;
    let mut trace = String::new();
    let mut seeds = 0;
    let cases = [
        (0, 0),
        (0, 1),
        (0, 10_416),
        (0, 10_417),
        (0, 20_833),
        (0, 20_834),
        (4, 294_967_294), // low 32-bit integer ns word rolls on the next tick
        (1_790_000_000, 500_000_000),
        (1_790_000_000, 999_999_999),
        (18_446_744_074, 1), // beyond u64 integer nanoseconds
        ((1 << 48) - 1, 0),
        ((1 << 48) - 1, 999_999_990),
        (192_153_584_101_141, 162_656_249),
        (192_153_584_101_141, 162_656_250),
    ];
    for rate in SampleRate::ALL {
        for (seconds, ns) in cases {
            let ptp = PtpTimestamp::new(seconds, ns)?;
            let expected = ptp.to_media_time(rate);
            let exact = ptp.as_nanos() * u128::from(rate.hz()) / u128::from(SECOND);
            let (media, overflow) = if let Ok(media) = expected {
                assert_eq!(u128::from(media.0), exact);
                (media.0, false)
            } else {
                assert!(exact > u128::from(u64::MAX));
                (0, true)
            };
            writeln!(
                trace,
                "SEED {seconds} {ns} {} {media} {}",
                u8::from(rate == SampleRate::Hz96000),
                u8::from(overflow)
            )?;
            seeds += 1;
        }
    }

    // Drive actual ClockMachine instances through authenticated Announce,
    // two-step Sync and E2E Delay exchanges. This exercises the real servo
    // without treating this ideal timestamp fixture as PHY accuracy evidence.
    let mut rtc_actions = 0;
    let mut step_actions = 0;
    let mut frequency_actions = 0;
    let mut state_actions = 0;
    for drift in [-200_000_000, 200_000_000] {
        writeln!(trace, "LOCAL")?;
        let master = ClockMachine::create_system(config(1, true), 128, Instant::ZERO)?;
        let follower = ClockMachine::start(
            config(2, false),
            StoredClock {
                role: ClockRole {
                    priority1: 255,
                    priority2: 128,
                },
                epoch: Epoch(0),
            },
            Instant::ZERO,
        );
        let mut machines = [master, follower];
        let mut local = Local {
            at: 0,
            value: BASE + 30_000_000,
            drift,
            frequency: 0,
        };
        let mut packets: VecDeque<(usize, Transmit)> = VecDeque::new();
        for tick in 0..=240_u64 {
            let now = tick * 125_000_000;
            let instant = Instant::from_nanos(now);
            for (index, machine) in machines.iter_mut().enumerate() {
                let reading = if index == 0 {
                    BASE + i128::from(now)
                } else {
                    local.read(now)
                };
                machine.handle_timeout(instant, timestamp(reading));
            }
            // Stop exchanges for the final second to get real holdover output.
            loop {
                let mut outputs = 0;
                for (index, machine) in machines.iter_mut().enumerate() {
                    while let Some(output) = machine.poll_output() {
                        outputs += 1;
                        match output {
                            Output::Transmit(packet) => {
                                if let Some(key) = packet.timestamp {
                                    let ns = if index == 0 {
                                        BASE + i128::from(now)
                                    } else {
                                        local.read(now)
                                    };
                                    machine.handle_tx_timestamp(instant, key, timestamp(ns));
                                }
                                if tick < 232 {
                                    packets.push_back((index, packet));
                                }
                            }
                            Output::Clock(ClockAction::SetFromRealTimeClock) => {
                                assert_eq!(index, 0);
                                rtc_actions += 1;
                            }
                            Output::Clock(action) if index == 1 => {
                                local.rebase(now);
                                match action {
                                    ClockAction::Step { delta_ns } => {
                                        local.value += delta_ns;
                                        writeln!(trace, "STEP {delta_ns}")?;
                                        step_actions += 1;
                                        writeln!(
                                            trace,
                                            "STATE {} {}",
                                            state_code(machine.state()),
                                            u8::from(machine.time_valid())
                                        )?;
                                        state_actions += 1;
                                    }
                                    ClockAction::Frequency(frequency) => {
                                        assert!(frequency.0.abs() <= FrequencyAdjust::MAX.0);
                                        local.frequency = i128::from(frequency.0);
                                        writeln!(
                                            trace,
                                            "FREQUENCY {} {}",
                                            frequency.0,
                                            increment(frequency, reference_hz)
                                        )?;
                                        frequency_actions += 1;
                                    }
                                    ClockAction::SetFromRealTimeClock => unreachable!(),
                                }
                            }
                            Output::State(state) if index == 1 => {
                                writeln!(
                                    trace,
                                    "STATE {} {}",
                                    state_code(state),
                                    u8::from(machine.time_valid())
                                )?;
                                state_actions += 1;
                            }
                            _ => {}
                        }
                    }
                }
                if let Some((source, packet)) = packets.pop_front() {
                    let dest = 1 - source;
                    let ns = if dest == 0 {
                        BASE + i128::from(now)
                    } else {
                        local.read(now)
                    };
                    machines[dest].handle_message(
                        instant,
                        Received {
                            path: Path::A,
                            source: Ipv4Addr::new(192, 0, 2, u8::try_from(source + 1)?),
                            bytes: &packet.bytes,
                            timestamp: Some(timestamp(ns + 5_000)),
                        },
                    );
                } else if outputs == 0 {
                    break;
                }
            }
        }
    }
    assert!(rtc_actions > 0 && step_actions > 0 && frequency_actions > 0 && state_actions > 0);
    for frequency in [
        FrequencyAdjust(-500_000_000),
        FrequencyAdjust(-200_000_000),
        FrequencyAdjust::ZERO,
        FrequencyAdjust(200_000_000),
        FrequencyAdjust::MAX,
    ] {
        writeln!(
            trace,
            "FREQUENCY {} {}",
            frequency.0,
            increment(frequency, reference_hz)
        )?;
        frequency_actions += 1;
    }
    let manifest = json!({
        "reference_hz": reference_hz,
        "rust_seed_vectors": seeds,
        "rust_step_actions": step_actions,
        "rust_frequency_actions": frequency_actions,
        "rust_state_actions": state_actions,
        "rust_rtc_actions": rtc_actions,
        "source": "PtpTimestamp, MediaTime, ClockMachine, ClockAction, FrequencyAdjust",
        "ideal_ptp_timestamps": true,
        "phy_accuracy_qualified": false,
    });
    fs::write(output.join("fixtures.txt"), trace)?;
    fs::write(
        output.join("rust-manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    println!("{manifest}");
    Ok(())
}
