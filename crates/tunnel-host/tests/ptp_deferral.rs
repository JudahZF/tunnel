//! NAPI deferral on a follower (W16 reproduction B, W32): datagrams reach
//! the host only at NAPI poll instants, master → follower only, against
//! Tunnel's real PTP driver and servo on `SimNet`. PTP assumes symmetric
//! paths, so the hold biases the follower behind the master. With kernel
//! receive stamps for PTP and the send stamp read before `send` (the
//! Linux reader and `UdpNet`), a short `gro_flush_timeout` keeps the
//! follower locked and inside the media early slack. The host-class servo
//! (smallest-delay Sync of 12, integral-term projection, 2 s loop, rate
//! step cap) keeps the hold out of the clock rate, provided that the holds
//! of the 12 Syncs are independent. The master's Sync dither ([TIME-53])
//! makes them independent when the poll grid keeps its phase against the
//! Sync grid for seconds.

mod common;

use std::time::Duration;

use common::{Device, address, clock_config, host_clock, stored};
use tunnel_host::net::sim::{Impairment, Verdict};
use tunnel_host::ptp::messages::{PtpCommand, PtpEvent};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_types::{ClockRole, ClockState};

const LINK_NS: u64 = 50_000;
/// The early slack of an N12 flow at 96 kHz ([TIME-45]).
const N_NS: i128 = 125_000;
/// The master's oscillator error, in ppb.
const MASTER_PPB: i32 = 50_000;

/// A small deterministic generator (xorshift64).
struct Noise(u64);

impl Noise {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        if limit == 0 { 0 } else { self.0 % limit }
    }
}

/// Returns a fixed pseudo-random value for poll `n` (splitmix64 finish).
fn hash(n: u64) -> u64 {
    let mut x = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 31;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^ (x >> 29)
}

/// The follower's NAPI polls. Periods and jitter are in µs.
#[derive(Clone, Copy, Debug)]
enum Poll {
    /// Per-IRQ NAPI: no hold.
    Off,
    /// Each period is `period` + U(0, `jitter`): a random walk that
    /// changes the Sync phase in the poll interval within a few Syncs (W23).
    Walk { period: u64, jitter: u64 },
    /// A grid on the master's time scale that slips by one period every
    /// `beat_s` seconds, plus a U(0, `jitter`) per poll that does not add
    /// up (W32). Without a Sync dither, consecutive Syncs then wait about
    /// as long as each other for seconds. A negative beat slips the
    /// Sync phase so that the hold jumps up once per beat.
    Grid {
        period: u64,
        jitter: u64,
        beat_s: i64,
    },
}

impl Poll {
    fn period_ns(self) -> u64 {
        match self {
            Self::Off => 1,
            Self::Walk { period, .. } | Self::Grid { period, .. } => period * 1_000,
        }
    }
}

/// A follower's NAPI, the master's send jitter and the follower's PTP
/// driver preemption.
#[derive(Clone, Copy, Debug)]
struct Follower {
    poll: Poll,
    /// The master's send jitter in µs after its send stamp (wake-up, USB
    /// NIC), on every master datagram.
    tx_us: u64,
    /// The chance in % and the size in µs of a preemption between the
    /// send stamp and the datagram leaving (`Delay_Req` t3 read before
    /// `send`).
    preempt_pct: u64,
    preempt_us: u64,
}

/// 100 ms samples after 30 s of lock-in.
struct Run {
    /// The follower's true PTP time − the master's, in ns.
    offsets: Vec<i128>,
    /// The follower's frequency adjustment, in ppt.
    rates: Vec<i64>,
    locked: usize,
}

impl Run {
    /// The share in ppm, rounded up, of N12 datagrams that the follower
    /// marks early with kernel stamps at the NAPI poll. The master sends
    /// them at instant(t0) + U(0, tx); the poll holds them U(0, period).
    fn early_ppm(&self, follower: Follower) -> usize {
        let period = i128::from(follower.poll.period_ns());
        let tx = i128::from(follower.tx_us * 1_000);
        let (polls, sends) = (200, if tx == 0 { 1 } else { 20 });
        let waits = (0..polls).flat_map(|i| {
            (0..sends)
                .map(move |j| period * (2 * i + 1) / (2 * polls) + tx * (2 * j + 1) / (2 * sends))
        });
        let early = self
            .offsets
            .iter()
            .flat_map(|offset| {
                waits
                    .clone()
                    .map(move |wait| i128::from(LINK_NS) + wait + offset)
            })
            .filter(|arrival| *arrival < -N_NS)
            .count();
        let total = self.offsets.len() * usize::try_from(polls * sends).unwrap();
        (early * 1_000_000).div_ceil(total)
    }

    fn worst_us(&self) -> i128 {
        self.offsets
            .iter()
            .map(|offset| offset.abs())
            .max()
            .unwrap_or(0)
            / 1_000
    }

    fn median_us(&self) -> i128 {
        let mut magnitudes: Vec<i128> = self.offsets.iter().map(|offset| offset.abs()).collect();
        magnitudes.sort_unstable();
        magnitudes[magnitudes.len() / 2] / 1_000
    }

    /// The largest change of the rate between two samples, in ppm. A
    /// sample interval holds at most one Sync.
    fn rate_step_ppm(&self) -> i64 {
        self.rates
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .max()
            .unwrap_or(0)
            / 1_000_000
    }
}

/// Runs a master and `follower` for 30 s of lock-in and `secs` measured.
fn run(follower: Follower, secs: usize) -> Run {
    let mut scheduler = Scheduler::new(21);
    scheduler.net().set_default(Impairment {
        latency: Duration::from_nanos(LINK_NS),
        ..Impairment::LAN
    });
    let follower_ip = address(2);
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
    let mut next_poll = 0;
    scheduler.net().set_filter(Some(Box::new(move |packet| {
        if *packet.from.ip() == follower_ip {
            let hit = noise.below(100) < follower.preempt_pct;
            let preempted = if hit {
                noise.below(follower.preempt_us * 1_000)
            } else {
                0
            };
            return Verdict::Delay(Duration::from_nanos(preempted));
        }
        let tx = noise.below(follower.tx_us * 1_000);
        // Held in the RX ring until the next poll.
        let arrival = packet.sent.as_nanos() + tx + LINK_NS;
        let poll = match follower.poll {
            Poll::Off => arrival,
            Poll::Walk { period, jitter } => {
                while next_poll < arrival {
                    next_poll += (period + noise.below(jitter)) * 1_000;
                }
                next_poll
            }
            Poll::Grid {
                period,
                jitter,
                beat_s,
            } => {
                // Poll n is at n × num / den ns plus its jitter: the period
                // on the master's time scale, longer by one period per beat.
                let period = i128::from(period * 1_000);
                let master = 1_000_000_000 + i128::from(MASTER_PPB);
                let (num, den) = match i128::from(beat_s) * 1_000_000_000 {
                    0 => (period * 1_000_000_000, master),
                    beat => (period * (beat + period) * 1_000_000_000, beat * master),
                };
                let (num, den) = if den < 0 { (-num, -den) } else { (num, den) };
                // The jitter is below the period, so poll n − 1 is before the
                // arrival and poll n + 1 is after it.
                let arrival = i128::from(arrival);
                let n = arrival * den / num;
                let poll = (n..=n + 1)
                    .map(|n| {
                        n * num / den
                            + i128::from(hash(u64::try_from(n).unwrap()) % (jitter * 1_000).max(1))
                    })
                    .find(|&poll| poll >= arrival)
                    .unwrap();
                u64::try_from(poll).unwrap()
            }
        };
        Verdict::Delay(Duration::from_nanos(tx + poll - arrival))
    })));
    let master = Device::add(&mut scheduler, 1, host_clock(5_000, MASTER_PPB), None);
    let mut device = Device::add(&mut scheduler, 2, host_clock(77_000, -100_000), None);
    master.command(PtpCommand::CreateSystem {
        config: clock_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    device.command(PtpCommand::Start {
        config: clock_config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    scheduler.run_for(Duration::from_secs(30));
    device.events();
    let mut run = Run {
        offsets: Vec::new(),
        rates: Vec::new(),
        locked: 0,
    };
    for _ in 0..secs * 10 {
        scheduler.run_for(Duration::from_millis(100));
        run.offsets
            .push(device.ptp_nanos(&scheduler) - master.ptp_nanos(&scheduler));
        run.rates.push(device.clock.mapping().rate_ppt);
        device.command(PtpCommand::TakeStatus);
        scheduler.run_for(Duration::from_millis(1));
        run.locked += device
            .events()
            .into_iter()
            .filter(|event| {
                matches!(event, PtpEvent::Status(Some(status)) if status.state == ClockState::Locked)
            })
            .count();
    }
    run
}

/// W16 table rows "fix a+b" with the W23 host servo: deferral off and
/// `gro_flush_timeout` 100 µs and 200 µs (`deploy/observer-rt.sh`) with a
/// random-walk poll grid keep the follower Locked on at least 99 % of the
/// samples, with a median |offset| of at most 40 µs, no or almost no
/// early datagrams, and a locked rate that moves by at most 50 ppm per
/// Sync.
#[test]
fn short_napi_deferral_keeps_ptp_locked_inside_the_early_slack() {
    // Poll, preempt % and µs, least locked samples of 600, largest median
    // |offset| in µs, most early in ppm.
    let rows = [
        (Poll::Off, (50, 70), 600, 1, 0),
        (
            Poll::Walk {
                period: 240,
                jitter: 40,
            },
            (30, 100),
            594,
            40,
            100,
        ),
        (
            Poll::Walk {
                period: 340,
                jitter: 40,
            },
            (30, 120),
            594,
            40,
            100,
        ),
    ];
    for (poll, (preempt_pct, preempt_us), locked, median_us, early) in rows {
        let follower = Follower {
            poll,
            tx_us: 0,
            preempt_pct,
            preempt_us,
        };
        let run = run(follower, 60);
        let seen = run.early_ppm(follower);
        assert!(
            run.locked >= locked && run.median_us() <= median_us && seen <= early,
            "{follower:?}: locked {}/600, median |offset| {} µs, worst {} µs, early {seen} ppm",
            run.locked,
            run.median_us(),
            run.worst_us(),
        );
        // Locked at every sample: the clock never left Locked, so every
        // slew was capped.
        if run.locked == 600 {
            assert!(
                run.rate_step_ppm() <= 50,
                "{follower:?}: rate step {} ppm",
                run.rate_step_ppm()
            );
        }
    }
}

/// W32: the board's poll grid holds its phase against the Sync grid and
/// slips once per 20–40 s. Without the Sync dither the gro 200 row shows
/// an early burst once per beat (about 4,000 per 180 s, 1,300 ppm); with
/// it, `gro_flush_timeout` 100, 200 and 300 µs give no early datagram in
/// 180 s. A static gro 500 grid (poll 625 µs, W16's B0) gives 15 % early
/// datagrams without the dither and still about 300 ppm with it: 12 Syncs
/// are too few to find an unheld one.
#[test]
fn sync_dither_keeps_a_phase_locked_napi_grid_inside_the_early_slack() {
    let grid = |period, jitter, beat_s| Poll::Grid {
        period,
        jitter,
        beat_s,
    };
    // Poll, no early datagram.
    let rows = [
        (grid(125, 45, -20), true),
        (grid(250, 90, -32), true),
        (grid(375, 135, -22), true),
        (grid(625, 15, 0), false),
    ];
    for (poll, inside) in rows {
        let follower = Follower {
            poll,
            tx_us: 40,
            preempt_pct: 30,
            preempt_us: 100,
        };
        let run = run(follower, 180);
        let seen = run.early_ppm(follower);
        let summary = format!(
            "{follower:?}: locked {}/1800, median |offset| {} µs, worst {} µs, early {seen} ppm",
            run.locked,
            run.median_us(),
            run.worst_us(),
        );
        if inside {
            assert!(run.locked >= 1_782 && seen == 0, "{summary}");
        } else {
            assert!(seen > 0, "{summary}: gro 500 must show early drops");
        }
    }
}
