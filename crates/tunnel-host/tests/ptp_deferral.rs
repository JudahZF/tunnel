//! NAPI deferral on a follower (W16 reproduction B): datagrams reach the
//! host only at NAPI poll instants, master → follower only, against
//! Tunnel's real PTP driver and servo on `SimNet`. PTP assumes symmetric
//! paths, so the hold biases the follower behind the master. With kernel
//! receive stamps for PTP and the send stamp read before `send` (the
//! Linux reader and `UdpNet`), a short `gro_flush_timeout` keeps the
//! follower locked and inside the media early slack. The host-class servo
//! (smallest-delay Sync of 12, integral-term projection, 2 s loop, rate
//! step cap) keeps the hold out of the clock rate.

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

/// A follower's NAPI and its PTP driver's preemption.
#[derive(Clone, Copy, Debug)]
struct Follower {
    /// NAPI poll period and extra jitter in µs: 0 is per-IRQ NAPI.
    poll_us: u64,
    jitter_us: u64,
    /// The chance in % and the size in µs of a preemption between the
    /// send stamp and the datagram leaving (`Delay_Req` t3 read before
    /// `send`).
    preempt_pct: u64,
    preempt_us: u64,
}

/// 60 s of 100 ms samples after 30 s of lock-in.
struct Run {
    /// The follower's true PTP time − the master's, in ns.
    offsets: Vec<i128>,
    /// The follower's frequency adjustment, in ppt.
    rates: Vec<i64>,
    locked: usize,
}

impl Run {
    /// The share in ppm of N12 datagrams sent at instant(t0) by the master
    /// that the follower marks early with kernel stamps at the NAPI poll.
    fn early_ppm(&self, follower: Follower) -> usize {
        let period = i128::from(follower.poll_us.max(1) * 1_000);
        let waits = (0..200).map(|i| period * (2 * i + 1) / 400);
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
        early * 1_000_000 / (self.offsets.len() * 200)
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

fn run(follower: Follower) -> Run {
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
        if follower.poll_us == 0 {
            return Verdict::Deliver;
        }
        // Held in the RX ring until the next poll.
        let arrival = packet.sent.as_nanos() + LINK_NS;
        while next_poll < arrival {
            next_poll += (follower.poll_us + noise.below(follower.jitter_us)) * 1_000;
        }
        Verdict::Delay(Duration::from_nanos(next_poll - arrival))
    })));
    let master = Device::add(&mut scheduler, 1, host_clock(5_000, 50_000), None);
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
    for _ in 0..600 {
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
/// `gro_flush_timeout` 100 µs and 200 µs (`deploy/observer-rt.sh`) keep the
/// follower Locked on at least 99 % of the samples, with a median
/// |offset| of at most 40 µs, no or almost no early datagrams, and a
/// locked rate that moves by at most 50 ppm per Sync. B0's 500 µs (poll
/// 640 ± 60 µs) still shows early datagrams: deferral stays the cause.
#[test]
fn short_napi_deferral_keeps_ptp_locked_inside_the_early_slack() {
    // (poll, jitter, preempt %, preempt µs), least locked samples of 600,
    // largest median |offset| in µs, most early in ppm.
    let rows = [
        ((0, 0, 50, 70), 600, 1, 0),
        ((240, 40, 30, 100), 594, 40, 100),
        ((340, 40, 30, 120), 594, 40, 100),
    ];
    for ((poll_us, jitter_us, preempt_pct, preempt_us), locked, median_us, early) in rows {
        let follower = Follower {
            poll_us,
            jitter_us,
            preempt_pct,
            preempt_us,
        };
        let run = run(follower);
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
    let b0 = Follower {
        poll_us: 640,
        jitter_us: 60,
        preempt_pct: 30,
        preempt_us: 200,
    };
    let run = run(b0);
    assert!(run.early_ppm(b0) > 0, "B0 deferral must show early drops");
}
