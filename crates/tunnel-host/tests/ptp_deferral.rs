//! NAPI deferral on a follower (W16 reproduction B, W32, W35): datagrams
//! reach the host only at NAPI poll instants, master → follower only,
//! against Tunnel's real PTP driver and servo on `SimNet`. PTP assumes
//! symmetric paths, so the hold biases the follower behind the master.
//! With kernel receive stamps for PTP and the send stamp read before
//! `send` (the Linux reader and `UdpNet`), a short `gro_flush_timeout`
//! keeps the follower locked and inside the media early slack. The
//! host-class servo (smallest-delay Sync of 12, integral-term projection,
//! 2 s loop, rate step cap) keeps the hold out of the clock rate. It also
//! weighs the Sync and the `Delay_Req` direction by their spread, so that a
//! hold on one direction does not bias the offset (W35). The master's Sync
//! dither ([TIME-53]) keeps the holds of consecutive Syncs independent when
//! the poll grid keeps its phase against the Sync grid for seconds.

mod common;

use std::time::Duration;

use common::{Device, address, clock_config, host_clock, stored};
use tunnel_host::net::sim::{Impairment, Verdict};
use tunnel_host::ptp::messages::{PtpCommand, PtpEvent};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_ptp::{ClockConfig, MessageType};
use tunnel_types::{ClockRole, ClockState};

/// The early slack of an N12 flow at 96 kHz ([TIME-45]).
const N_NS: i128 = 125_000;
/// Bound A of a host-class device.
const BOUND_A_NS: i128 = 100_000;
/// The master's oscillator error, in ppb.
const MASTER_PPB: i32 = 50_000;
/// Lock-in before the samples. A host-class follower locks only on a
/// settled delay floor ([TIME-54]): 25 to 36 s after the start in these
/// models.
const LOCK_IN: Duration = Duration::from_secs(45);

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

/// Returns a fixed pseudo-random value for `n` (splitmix64 finish).
fn hash(n: u64) -> u64 {
    let mut x = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 31;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^ (x >> 29)
}

/// The NAPI polls of the deferred side. Periods and jitter are in µs.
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

    /// Returns the first poll at or after `arrival` (ns). `next_poll` is the
    /// walk's state, `salt` varies the grid jitter per seed.
    fn at_or_after(self, arrival: u64, next_poll: &mut u64, noise: &mut Noise, salt: u64) -> u64 {
        match self {
            Self::Off => arrival,
            Self::Walk { period, jitter } => {
                while *next_poll < arrival {
                    *next_poll += (period + noise.below(jitter)) * 1_000;
                }
                *next_poll
            }
            Self::Grid {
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
                        let jitter =
                            hash(u64::try_from(n).unwrap() ^ salt) % (jitter * 1_000).max(1);
                        n * num / den + i128::from(jitter)
                    })
                    .find(|&poll| poll >= arrival)
                    .unwrap();
                u64::try_from(poll).unwrap()
            }
        }
    }
}

/// Rare stretches in which every Sync waits longer: one starts at a
/// uniformly random time in each `gap_s` × 2 s, lasts `ms`, and adds
/// U(`low_us`, `high_us`) to each Sync.
#[derive(Clone, Copy, Debug)]
struct Episodes {
    gap_s: u64,
    ms: u64,
    low_us: u64,
    high_us: u64,
}

/// A follower's NAPI, the master's send jitter and the follower's PTP
/// driver preemption.
#[derive(Clone, Copy, Debug)]
struct Follower {
    poll: Poll,
    /// The master's send jitter after its send stamp (wake-up, USB NIC),
    /// on every master datagram: the sum of U(0, x) for each x, in µs.
    tx_us: [u64; 2],
    /// The chance in % and the size in µs of a preemption between the
    /// send stamp and the datagram leaving (`Delay_Req` t3 read before
    /// `send`).
    preempt_pct: u64,
    preempt_us: u64,
    /// The one-way delay of the link, in µs.
    link_us: u64,
    episodes: Option<Episodes>,
    /// The NAPI hold, the send jitter and the episodes are on the
    /// follower-to-master direction instead, and the preemption on the
    /// master: the follower is the clean side (a publisher that follows
    /// the board).
    swapped: bool,
    fault: Option<Fault>,
}

/// A change of the network from true time 200 s (R4).
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Only the `Delay_Resp` messages whose sequenceId is a multiple of
    /// `n` arrive, until `until_s`.
    SparseResponses { n: u16, until_s: u64 },
    /// Every datagram waits 10 µs more every 10 s, up to 300 µs.
    DelayRamp,
}

impl Fault {
    /// Returns the extra delay of a datagram sent at `sent` ns, or `None`
    /// when it is lost.
    fn extra_ns(self, sent: u64, bytes: &[u8]) -> Option<u64> {
        let Some(after) = sent.checked_sub(200_000_000_000) else {
            return Some(0);
        };
        match self {
            Self::DelayRamp => Some(10_000 * (after / 10_000_000_000).min(30)),
            Self::SparseResponses { n, until_s } => {
                let response = bytes
                    .first()
                    .map(|byte| MessageType::from_code(byte & 0x0f))
                    == Some(Some(MessageType::DelayResp));
                let sequence_id = u16::from_be_bytes([bytes[30], bytes[31]]);
                let lost =
                    response && sent < until_s * 1_000_000_000 && !sequence_id.is_multiple_of(n);
                (!lost).then_some(0)
            }
        }
    }
}

impl Follower {
    /// The W23 and W32 follower: a 50 µs link, no send jitter.
    const W32: Self = Self {
        poll: Poll::Off,
        tx_us: [0, 0],
        preempt_pct: 30,
        preempt_us: 100,
        link_us: 50,
        episodes: None,
        swapped: false,
        fault: None,
    };

    /// The board of B4b (W35), gro 200 µs: the W32 poll grid, a master send
    /// jitter of U(0, 40 µs) + U(0, 150 µs) (publisher wake-up and USB NIC),
    /// a Sync-only episode every 90 s on average, and a 24 µs link. With
    /// the previous servo (the Sync direction alone) this model gives the
    /// board's B4b numbers: |`offset_f`| per second p50 / p95 / p99 34 / 88 /
    /// 115 µs (board 28 / 84 / 113), rate standard deviation 30 ppm (26),
    /// earliest arrival per second p10 / p50 / p90 −87 / −41 / −3 µs (−87 /
    /// −39 / +5), about 20 early datagrams per 180 s (29). Several
    /// independent delays on the Sync path put its lucky Sync 60–90 µs
    /// above the delay floor; that is the board's standing early bias.
    const B4B: Self = Self {
        poll: Poll::Grid {
            period: 250,
            jitter: 90,
            beat_s: -32,
        },
        tx_us: [40, 150],
        preempt_pct: 30,
        preempt_us: 100,
        link_us: 24,
        episodes: Some(Episodes {
            gap_s: 90,
            ms: 3_000,
            low_us: 40,
            high_us: 120,
        }),
        swapped: false,
        fault: None,
    };

    /// B4b with `gro_flush_timeout` 100 µs or 300 µs: W32's poll grid for
    /// each.
    const fn b4b_gro(gro_us: u64) -> Self {
        let poll = match gro_us {
            100 => Poll::Grid {
                period: 125,
                jitter: 45,
                beat_s: -20,
            },
            300 => Poll::Grid {
                period: 375,
                jitter: 135,
                beat_s: -22,
            },
            _ => Self::B4B.poll,
        };
        Self { poll, ..Self::B4B }
    }
}

/// 100 ms samples after [`LOCK_IN`].
struct Run {
    /// The follower's true PTP time − the master's, in ns.
    offsets: Vec<i128>,
    /// The follower's frequency adjustment, in ppt.
    rates: Vec<i64>,
    locked: usize,
    /// Per sample: Locked.
    locks: Vec<bool>,
}

impl Run {
    /// The samples Locked with an offset beyond bound A.
    fn false_lock(&self) -> usize {
        self.offsets
            .iter()
            .zip(&self.locks)
            .filter(|(offset, locked)| **locked && offset.abs() > BOUND_A_NS)
            .count()
    }

    /// The samples from `start` on.
    fn from(&self, start: usize) -> Self {
        Self {
            offsets: self.offsets[start..].to_vec(),
            rates: self.rates[start..].to_vec(),
            locked: self.locks[start..].iter().filter(|locked| **locked).count(),
            locks: self.locks[start..].to_vec(),
        }
    }

    /// The share in ppm, rounded up, of N12 datagrams that the follower
    /// marks early with kernel stamps at the NAPI poll. The master sends
    /// them at instant(t0) + its send jitter; the poll holds them
    /// U(0, period).
    fn early_ppm(&self, follower: Follower) -> usize {
        let period = i128::from(follower.poll.period_ns());
        let mut waits: Vec<i128> = (0..200).map(|i| period * (2 * i + 1) / 400).collect();
        for tx in follower.tx_us.into_iter().filter(|&tx| tx > 0) {
            let tx = i128::from(tx * 1_000);
            waits = waits
                .iter()
                .flat_map(|wait| (0..20).map(move |j| wait + tx * (2 * j + 1) / 40))
                .collect();
        }
        waits.sort_unstable();
        let link = i128::from(follower.link_us * 1_000);
        let early: usize = self
            .offsets
            .iter()
            .map(|offset| waits.partition_point(|wait| link + wait + offset < -N_NS))
            .sum();
        (early * 1_000_000).div_ceil(self.offsets.len() * waits.len())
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

    /// The mean offset, signed: the bias.
    fn mean_us(&self) -> i128 {
        let count = i128::try_from(self.offsets.len()).unwrap();
        self.offsets.iter().sum::<i128>() / count / 1_000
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

/// Runs a master and `follower` for [`LOCK_IN`] and `secs` measured. Seed
/// 21 is the fixed seed of the short tests.
fn run(follower: Follower, seed: u64, secs: usize) -> Run {
    let mut scheduler = Scheduler::new(seed);
    scheduler.net().set_default(Impairment {
        latency: Duration::from_micros(follower.link_us),
        ..Impairment::LAN
    });
    let follower_ip = address(2);
    let salt = hash(seed);
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15 ^ salt);
    let mut next_poll = 0;
    let mut episode = (0, 0);
    scheduler.net().set_filter(Some(Box::new(move |packet| {
        let sent = packet.sent.as_nanos();
        let Some(fault) = follower
            .fault
            .map_or(Some(0), |fault| fault.extra_ns(sent, &packet.bytes))
        else {
            return Verdict::Drop;
        };
        if (*packet.from.ip() == follower_ip) != follower.swapped {
            let hit = noise.below(100) < follower.preempt_pct;
            let preempted = if hit {
                noise.below(follower.preempt_us * 1_000)
            } else {
                0
            };
            return Verdict::Delay(Duration::from_nanos(preempted + fault));
        }
        let mut tx: u64 = follower
            .tx_us
            .iter()
            .map(|tx| noise.below(tx * 1_000))
            .sum();
        if let Some(Episodes {
            gap_s,
            ms,
            low_us,
            high_us,
        }) = follower.episodes
        {
            // The next episode starts in the gap after the last one.
            while sent >= episode.1 {
                let start = episode.1 + noise.below(2 * gap_s * 1_000_000_000);
                episode = (start, start + ms * 1_000_000);
            }
            let sync = packet
                .bytes
                .first()
                .map(|byte| MessageType::from_code(byte & 0x0f))
                == Some(Some(MessageType::Sync));
            if sync && sent >= episode.0 {
                tx += low_us * 1_000 + noise.below((high_us - low_us) * 1_000);
            }
        }
        // Held in the RX ring until the next poll.
        let arrival = sent + tx + follower.link_us * 1_000;
        let poll = follower
            .poll
            .at_or_after(arrival, &mut next_poll, &mut noise, salt);
        Verdict::Delay(Duration::from_nanos(tx + poll - arrival + fault))
    })));
    let config = |n| ClockConfig {
        seed: hash(salt ^ u64::from(n)),
        ..clock_config(n)
    };
    let master = Device::add(&mut scheduler, 1, host_clock(5_000, MASTER_PPB), None);
    let mut device = Device::add(&mut scheduler, 2, host_clock(77_000, -100_000), None);
    master.command(PtpCommand::CreateSystem {
        config: config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    device.command(PtpCommand::Start {
        config: config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    scheduler.run_for(LOCK_IN);
    device.events();
    let mut run = Run {
        offsets: Vec::new(),
        rates: Vec::new(),
        locked: 0,
        locks: Vec::new(),
    };
    for _ in 0..secs * 10 {
        scheduler.run_for(Duration::from_millis(100));
        run.offsets
            .push(device.ptp_nanos(&scheduler) - master.ptp_nanos(&scheduler));
        run.rates.push(device.clock.mapping().rate_ppt);
        device.command(PtpCommand::TakeStatus);
        scheduler.run_for(Duration::from_millis(1));
        let locked = device.events().into_iter().any(|event| {
            matches!(event, PtpEvent::Status(Some(status)) if status.state == ClockState::Locked)
        });
        run.locked += usize::from(locked);
        run.locks.push(locked);
    }
    run
}

/// W16 table rows "fix a+b" with the host servo: deferral off and
/// `gro_flush_timeout` 100 µs and 200 µs (`deploy/observer-rt.sh`) with a
/// random-walk poll grid keep the follower Locked on at least 99 % of the
/// samples, with a median |offset| of at most 5 µs, no or almost no early
/// datagrams, and a locked rate that moves by at most 50 ppm per Sync.
/// With the Sync direction alone (W23) the medians were 9 and 15 µs.
#[test]
fn short_napi_deferral_keeps_ptp_locked_inside_the_early_slack() {
    // Poll, preempt % and µs, least locked samples of 600, most early in
    // ppm.
    let rows = [
        (Poll::Off, (50, 70), 600, 0),
        (
            Poll::Walk {
                period: 240,
                jitter: 40,
            },
            (30, 100),
            594,
            100,
        ),
        (
            Poll::Walk {
                period: 340,
                jitter: 40,
            },
            (30, 120),
            594,
            100,
        ),
    ];
    for (poll, (preempt_pct, preempt_us), locked, early) in rows {
        let follower = Follower {
            poll,
            preempt_pct,
            preempt_us,
            ..Follower::W32
        };
        let run = run(follower, 21, 60);
        let seen = run.early_ppm(follower);
        assert!(
            run.locked >= locked && run.median_us() <= 5 && seen <= early,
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
/// slips once per 20–40 s. With the Sync dither, `gro_flush_timeout` 100,
/// 200 and 300 µs give no early datagram in 180 s. So does a static gro
/// 500 grid (poll 625 µs, W16's B0) since W35: the clean `Delay_Req`
/// direction carries the offset (it gave about 300 ppm with the Sync
/// direction alone). The dither is still needed: without it the static
/// grid holds every Sync for the same time, so the Sync direction shows no
/// spread, takes the weight, and the follower sits 290 µs behind (15 %
/// early). A follower 200 µs behind the master shows that the early count
/// sees such drops.
#[test]
fn sync_dither_keeps_a_phase_locked_napi_grid_inside_the_early_slack() {
    let grid = |period, jitter, beat_s| Poll::Grid {
        period,
        jitter,
        beat_s,
    };
    for poll in [
        grid(125, 45, -20),
        grid(250, 90, -32),
        grid(375, 135, -22),
        grid(625, 15, 0),
    ] {
        let follower = Follower {
            poll,
            tx_us: [40, 0],
            ..Follower::W32
        };
        let run = run(follower, 21, 180);
        let seen = run.early_ppm(follower);
        assert!(
            run.locked >= 1_782 && seen == 0 && run.worst_us() <= 50,
            "{follower:?}: locked {}/1800, median |offset| {} µs, worst {} µs, early {seen} ppm",
            run.locked,
            run.median_us(),
            run.worst_us(),
        );
        let behind = Run {
            offsets: vec![-200_000; 10],
            rates: Vec::new(),
            locked: 0,
            locks: Vec::new(),
        };
        assert!(
            behind.early_ppm(follower) > 0,
            "{follower:?}: no early count"
        );
    }
}

/// The W35 gates on the B4b model ([`Follower::B4B`]) at `gro_flush_timeout`
/// 100, 200 and 300 µs, and with the hold on the master instead (the
/// publisher following the board): no early datagram, Locked on at least
/// 99.9 % of the samples, a mean offset under 15 µs and no offset beyond
/// 80 µs. `seeds` × `secs` per row; the path delay window fills in about
/// 3 minutes, so short runs see a larger bias.
fn b4b_gates(seeds: u64, secs: usize, bias_us: i128) {
    for follower in [
        Follower::b4b_gro(100),
        Follower::B4B,
        Follower::b4b_gro(300),
        Follower {
            swapped: true,
            ..Follower::B4B
        },
    ] {
        let (mut locked, mut samples, mut early, mut worst) = (0, 0, 0, 0);
        let mut means = Vec::new();
        for seed in 1..=seeds {
            let run = run(follower, seed, secs);
            // The early count assumes that the follower's receive side has
            // the hold.
            let seen = if follower.swapped {
                0
            } else {
                run.early_ppm(follower)
            };
            assert!(
                run.locked * 1_000 >= run.offsets.len() * 999
                    && seen == 0
                    && run.mean_us().abs() < bias_us
                    && run.worst_us() <= 80,
                "{follower:?} seed {seed}: locked {}/{}, mean offset {} µs, median |offset| {} µs, \
                 worst {} µs, early {seen} ppm",
                run.locked,
                run.offsets.len(),
                run.mean_us(),
                run.median_us(),
                run.worst_us(),
            );
            locked += run.locked;
            samples += run.offsets.len();
            early += seen;
            worst = worst.max(run.worst_us());
            means.push(run.mean_us());
        }
        println!(
            "{:?} swapped {}: locked {locked}/{samples}, mean offset per seed {means:?} µs, \
             worst {worst} µs, early {early} ppm",
            follower.poll, follower.swapped,
        );
    }
}

/// [`b4b_gates`] for one seed and 300 s. The previous servo held this
/// follower 57 µs behind the master, swung to 190 µs, and dropped early
/// datagrams.
#[test]
fn b4b_follower_has_no_offset_bias_or_excursion() {
    b4b_gates(1, 300, 20);
}

/// [`b4b_gates`] as W35 ran them: 10 seeds × 1800 s per row. Run with
/// `cargo test --release -p tunnel-host --test ptp_deferral -- --ignored`.
#[test]
#[ignore = "W35 gate run: 4 rows × 10 seeds × 1800 s"]
fn b4b_gates_over_ten_seeds() {
    b4b_gates(10, 1_800, 15);
}

/// R4-3: the B4b model, seed 1, keeps only one `Delay_Resp` in 3 or in 20
/// from 200 s to 500 s. The `Delay_Req` window then goes stale or holds
/// fewer than 8 exchanges, and `offset_f` is the lucky Sync of 12 alone,
/// 60–90 µs above the floor here. Before, the follower stayed Locked on
/// that estimate with up to 192 µs offset (about 1000 samples beyond bound
/// A). It now leaves Locked, and once all responses arrive again it locks
/// within 40 s, with no early datagram and no offset beyond 80 µs.
#[test]
fn b4b_follower_is_not_locked_on_the_sync_estimate_alone() {
    for n in [3, 20] {
        let follower = Follower {
            fault: Some(Fault::SparseResponses { n, until_s: 500 }),
            ..Follower::B4B
        };
        let run = run(follower, 1, 700);
        // Sample k is at 45.1 s + k × 100 ms: 540 s is sample 4949.
        let back = run.from(4_949);
        let seen = back.early_ppm(follower);
        assert!(
            run.false_lock() == 0
                && back.locked == back.offsets.len()
                && seen == 0
                && back.worst_us() <= 80,
            "one in {n}: {} samples Locked beyond bound A, worst offset {} µs; from 540 s locked \
             {}/{}, worst {} µs, early {seen} ppm",
            run.false_lock(),
            run.worst_us(),
            back.locked,
            back.offsets.len(),
            back.worst_us(),
        );
    }
}

/// R5-1: the B4b model, seed 90, loses every `Delay_Resp` from 200 s to
/// 500 s. The 200 s age empties the delay window, and the first
/// measurements after the loss build a new floor. Before, that floor was
/// current at once, and the follower locked again at 501 s while the floor
/// and the frequency estimate still moved: 37 samples Locked beyond bound
/// A, up to 158 µs off. It now locks only once the new floor settles.
#[test]
fn b4b_follower_relocks_on_a_settled_floor_after_a_long_loss() {
    let follower = Follower {
        fault: Some(Fault::SparseResponses {
            n: u16::MAX,
            until_s: 500,
        }),
        ..Follower::B4B
    };
    let run = run(follower, 90, 570);
    // Sample k is at 45.1 s + k × 100 ms: 560 s is sample 5149.
    let back = run.from(5_149);
    assert!(
        run.false_lock() == 0 && back.locked == back.offsets.len(),
        "{} samples Locked beyond bound A, worst offset {} µs; from 560 s locked {}/{}",
        run.false_lock(),
        run.worst_us(),
        back.locked,
        back.offsets.len(),
    );
}

/// R4-1: the B4b model, seed 1, with a path delay that rises by 10 µs in
/// both directions every 10 s from 200 s to 500 s, in both orientations.
/// Before, the floor check followed the rise, and the follower stayed
/// Locked up to 178 µs off (about 2500 samples beyond bound A). It now
/// restarts the delay window when no measurement confirms the old floor
/// for 30 s or 48 in a row are 100 µs above it, and acquires again until
/// 128 measurements set the new floor.
#[test]
fn b4b_follower_is_not_locked_on_a_rising_path_delay() {
    for swapped in [false, true] {
        let follower = Follower {
            swapped,
            fault: Some(Fault::DelayRamp),
            ..Follower::B4B
        };
        let run = run(follower, 1, 700);
        assert!(
            run.false_lock() == 0 && run.locked * 10 >= run.offsets.len() * 9,
            "swapped {swapped}: {} samples Locked beyond bound A, locked {}/{}, worst offset {} µs",
            run.false_lock(),
            run.locked,
            run.offsets.len(),
            run.worst_us(),
        );
    }
}
