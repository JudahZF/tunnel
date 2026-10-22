//! The PTP driver on the simulated network: host-class devices with
//! drifting oscillators lock to the master through a jittery network, and
//! a master change keeps the timescale (02 section 11).

mod common;

use std::time::Duration;

use common::{Device, clock_config, host_clock, stored, tunnel_profile};
use tunnel_host::net::sim::Impairment;
use tunnel_host::ptp::messages::{PtpCommand, PtpEvent};
use tunnel_host::records::{self, AcceptedEpoch};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_ptp::{Authority, ClockConfig};
use tunnel_types::{ClockRole, ClockState, Epoch, Path};

/// Host-class bound A ([TIME-32]).
const BOUND_NS: i128 = 100_000;

/// A LAN with 50 µs latency and up to 30 µs of jitter per datagram.
const JITTERY: Impairment = Impairment {
    latency: Duration::from_micros(50),
    jitter: Duration::from_micros(30),
    ..Impairment::LAN
};

/// The largest |PTP time of `device` − PTP time of `master`| over `span`,
/// sampled every 100 ms.
fn worst_offset(
    scheduler: &mut Scheduler,
    master: &Device,
    device: &Device,
    span: Duration,
) -> i128 {
    let mut worst = 0;
    for _ in 0..span.as_millis() / 100 {
        scheduler.run_for(Duration::from_millis(100));
        let offset = device.ptp_nanos(scheduler) - master.ptp_nanos(scheduler);
        worst = worst.max(offset.abs());
    }
    worst
}

/// [TIME-32], [TIME-37], [PROF-14]: a follower whose oscillator is 150 ppm
/// off the master's locks through 30 µs of jitter, and then stays within
/// the host-class bound. Its clock becomes valid, and the master stored
/// `E_acc` before it reported authority ([ROUTE-11]).
#[test]
fn follower_locks_within_the_host_bound() {
    let mut scheduler = Scheduler::new(11);
    scheduler.net().set_default(JITTERY);
    let mut master = Device::add(&mut scheduler, 1, host_clock(5_000, 50_000), None);
    let mut follower = Device::add(&mut scheduler, 2, host_clock(77_000, -100_000), None);

    master.command(PtpCommand::CreateSystem {
        config: clock_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    follower.command(PtpCommand::Start {
        config: clock_config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    scheduler.run_for(Duration::from_secs(1));
    assert!(master.clock.mapping().valid);
    assert!(
        master
            .events()
            .contains(&PtpEvent::Authority(Authority::Start { epoch: Epoch(1) }))
    );
    assert_eq!(
        records::load::<AcceptedEpoch>(&master.store).unwrap(),
        Some(AcceptedEpoch(Epoch(1)))
    );

    scheduler.run_for(Duration::from_secs(20));
    assert!(
        follower
            .events()
            .contains(&PtpEvent::State(ClockState::Locked))
    );
    assert!(follower.clock.mapping().valid);
    let worst = worst_offset(&mut scheduler, &master, &follower, Duration::from_secs(10));
    assert!(worst < BOUND_NS, "offset {worst} ns");

    follower.command(PtpCommand::TakeStatus);
    scheduler.run_for(Duration::from_millis(1));
    let status = follower.events().into_iter().find_map(|event| match event {
        PtpEvent::Status(status) => status,
        _ => None,
    });
    let status = status.expect("a status");
    assert_eq!(status.state, ClockState::Locked);
    assert_eq!(status.parent_path, Some(Path::A));
}

/// 02 section 11, "Loss, with backup", and [TIME-50]: the master's link
/// goes down; the backup takes authority with a new epoch, and the
/// follower moves to it. Neither steps its clock: the timescale goes on,
/// and the follower stays within the bound of the new master.
#[test]
fn master_change_keeps_the_timescale() {
    let mut scheduler = Scheduler::new(12);
    scheduler.net().set_default(JITTERY);
    let master = Device::add(&mut scheduler, 1, host_clock(5_000, 20_000), None);
    let mut backup = Device::add(&mut scheduler, 2, host_clock(9_000, -40_000), None);
    let follower = Device::add(&mut scheduler, 3, host_clock(1_000, 70_000), None);

    master.command(PtpCommand::CreateSystem {
        config: clock_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    backup.command(PtpCommand::Start {
        config: clock_config(2),
        stored: stored(ClockRole::PRIORITY1_BACKUP),
    });
    let not_capable = ClockConfig {
        profile: tunnel_profile(3, false),
        ..clock_config(3)
    };
    follower.command(PtpCommand::Start {
        config: not_capable,
        stored: stored(ClockRole::PRIORITY1_NOT_MASTER_CAPABLE),
    });
    scheduler.run_for(Duration::from_secs(20));
    assert!(worst_offset(&mut scheduler, &master, &follower, Duration::from_secs(2)) < BOUND_NS);
    let steps = (backup.clock.mapping().steps, follower.clock.mapping().steps);
    backup.events();

    scheduler.net().set_link_up(master.host, Path::A, false);
    scheduler.run_for(Duration::from_secs(5));
    assert!(
        backup
            .events()
            .contains(&PtpEvent::Authority(Authority::Start { epoch: Epoch(2) }))
    );
    scheduler.run_for(Duration::from_secs(15));
    let worst = worst_offset(&mut scheduler, &backup, &follower, Duration::from_secs(5));
    assert!(worst < BOUND_NS, "offset {worst} ns");
    assert_eq!(
        (backup.clock.mapping().steps, follower.clock.mapping().steps),
        steps,
        "a clock stepped"
    );
    assert!(follower.clock.mapping().valid);
}
