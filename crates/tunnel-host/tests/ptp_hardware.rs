//! The PTP driver on the hardware time base ([TIME-31]) in the simulator.
//!
//! Each device has the models of its PL: the fabric clock behind its
//! register bridge (`tunnel_host::ptp::fabric::model`), steered through
//! the board driver (`BridgeClock`), and the PL MAC at its network boundary
//! (`tunnel_host::mac::model`), whose records go through the real matchers
//! into the real table. The fabric clock runs on its own oscillator, apart
//! from the host clock, and only the PTP driver's clock actions steer it.

mod common;

use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use common::{address, clock_config, host_clock, stored};
use tunnel_host::clock::Clock;
use tunnel_host::config::Ports;
use tunnel_host::driver::DriverClass;
use tunnel_host::mac::model::{MacNet, SharedMac, WithMac};
use tunnel_host::mac::timestamps::{HardwareTimestamps, TableCounts};
use tunnel_host::net::Interfaces;
use tunnel_host::net::sim::{HostClock, HostSpec, Impairment};
use tunnel_host::ptp::driver::{PtpDriver, PtpSetup};
use tunnel_host::ptp::fabric::BridgeClock;
use tunnel_host::ptp::fabric::model::SharedBridge;
use tunnel_host::ptp::hardware::{HardwareTime, TimeBase};
use tunnel_host::ptp::messages::{self, PtpCommand, PtpControlEnds, PtpEvent};
use tunnel_host::ptp_clock::{PtpClock, PtpClockWriter};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_host::store::MemoryStore;
use tunnel_ptp::ClockConfig;
use tunnel_types::{ClockRole, ClockState, Interface, LatencyClass, SampleRate};

/// Hardware-class bound A with transparent clocks or direct cables
/// ([TIME-32], 02 section 8).
const BOUND_NS: i128 = 500;

struct Device {
    fabric: SharedBridge,
    host: Arc<dyn Clock>,
    timestamps: HardwareTimestamps,
    software: PtpClock,
    ptp: PtpControlEnds,
}

impl Device {
    fn add(
        scheduler: &mut Scheduler,
        n: u8,
        clock: HostClock,
        oscillator_ppb: i64,
        lose_rx: bool,
    ) -> Self {
        let host = scheduler.net().add_host(HostSpec {
            name: format!("qubit {n}"),
            interfaces: Interfaces {
                a: Interface {
                    address: address(n),
                    prefix: 24,
                },
                b: None,
            },
            clock,
        });
        let mut runtime = scheduler.host(host);
        let mut worker = runtime
            .worker(WorkerSpec {
                name: "tunnel-ptp",
                class: DriverClass::Normal,
            })
            .unwrap();
        let (ptp, ends) = messages::wire(worker.waker.clone(), Waker::noop().clone());
        let host = runtime.clock();
        let fabric = SharedBridge::new(Arc::clone(&host), oscillator_ppb);
        let timestamps = HardwareTimestamps::new();
        let mac = SharedMac::new(fabric.clone(), timestamps.clone(), lose_rx);
        let writer = PtpClockWriter::new();
        let software = writer.reader();
        let setup = PtpSetup {
            ports: Ports::default(),
            ends,
            clock: writer,
            host_clock: runtime.clock(),
            store: Arc::new(MemoryStore::new()),
            time: TimeBase::Hardware(HardwareTime {
                timestamps: timestamps.clone(),
                clock: Box::new(BridgeClock::open(fabric.clone(), SampleRate::Hz96000).unwrap()),
            }),
        };
        let driver = PtpDriver::new(&mut MacNet::new(&mut worker.net, &mac), setup).unwrap();
        runtime
            .start(worker, Box::new(WithMac::new(driver, mac)))
            .unwrap();
        Self {
            fabric,
            host,
            timestamps,
            software,
            ptp,
        }
    }

    fn command(&self, command: PtpCommand) {
        assert!(self.ptp.commands.send(command));
    }

    fn events(&mut self) -> Vec<PtpEvent> {
        std::iter::from_fn(|| self.ptp.events.try_recv()).collect()
    }

    fn counts(&self) -> TableCounts {
        self.timestamps.counts()
    }
}

fn hardware_config(n: u8) -> ClockConfig {
    ClockConfig {
        latency_class: LatencyClass::Hardware,
        ..clock_config(n)
    }
}

/// The largest |fabric time of `device` − fabric time of `master`| over
/// `span`, sampled every 100 ms at the same virtual time.
fn worst_offset(
    scheduler: &mut Scheduler,
    master: &Device,
    device: &Device,
    span: Duration,
) -> i128 {
    let mut worst = 0;
    for _ in 0..span.as_millis() / 100 {
        scheduler.run_for(Duration::from_millis(100));
        let offset = device.fabric.now_ns().unwrap() - master.fabric.now_ns().unwrap();
        worst = worst.max(offset.abs());
    }
    worst
}

/// [TIME-31], [TIME-32]: a hardware-class follower locks its fabric clock
/// to the master's within bound A through MAC timestamps alone. The PL
/// oscillators are 40 ppm apart and the host oscillators 150 ppm, so the
/// software mirror, which runs on the host oscillator, drifts away: only
/// the fabric clock is disciplined by the timestamps it makes. Every event
/// message in steady state has its timestamp.
#[test]
fn hardware_follower_locks_its_fabric_clock() {
    let mut scheduler = Scheduler::new(31);
    scheduler.net().set_default(Impairment::LAN);
    let master = Device::add(&mut scheduler, 1, host_clock(5_000, 50_000), 20_000, false);
    let mut follower = Device::add(
        &mut scheduler,
        2,
        host_clock(77_000, -100_000),
        -20_000,
        false,
    );

    master.command(PtpCommand::CreateSystem {
        config: hardware_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    follower.command(PtpCommand::Start {
        config: hardware_config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    scheduler.run_for(Duration::from_secs(30));
    assert!(
        follower
            .events()
            .contains(&PtpEvent::State(ClockState::Locked))
    );
    assert!(
        follower.fabric.time_valid(),
        "the fabric clock got STATE valid"
    );

    let before = (master.counts(), follower.counts());
    let worst = worst_offset(&mut scheduler, &master, &follower, Duration::from_secs(10));
    assert!(worst < BOUND_NS, "fabric offset {worst} ns");
    eprintln!("worst fabric offset over 10 s: {worst} ns");
    let (master_counts, follower_counts) = (master.counts(), follower.counts());
    // 10 s of Sync (8/s) and Delay_Req (4..8/s): all timestamped.
    let synced = follower_counts.rx_taken - before.1.rx_taken;
    let requests = follower_counts.tx_taken - before.1.tx_taken;
    assert!(synced >= 79, "{synced} Sync timestamps");
    assert!(requests >= 39, "{requests} Delay_Req timestamps");
    // One TX timestamp per Sync sent; one Sync may be in flight at either end.
    let sent = master_counts.tx_taken - before.0.tx_taken;
    assert!(
        sent.abs_diff(synced) <= 1,
        "{sent} Sync sent, {synced} received"
    );
    for device in [&master, &follower] {
        assert_eq!(
            device.fabric.refused(),
            0,
            "an access that the bridge refuses"
        );
    }
    for counts in [master_counts, follower_counts] {
        assert_eq!(
            (
                counts.rx_missing,
                counts.tx_missing,
                counts.clock_errors,
                counts.rx_evicted,
                counts.tx_evicted
            ),
            (0, 0, 0, 0, 0),
            "{counts:?}"
        );
    }
    // The software mirror is not the time base: it is far off by now.
    let host_ns = |device: &Device| {
        let mono = device.host.now();
        i128::try_from(device.software.mapping().ptp(mono).unwrap().as_nanos()).unwrap()
    };
    let mirror = (host_ns(&follower) - master.fabric.now_ns().unwrap()).abs();
    assert!(mirror > 100 * BOUND_NS, "mirror offset {mirror} ns");
}

/// No fallback ([TIME-31]): when the MAC loses every RX record, the
/// follower gets no Sync timestamp, never steps or locks its fabric clock,
/// and each Sync is counted as missing.
#[test]
fn without_mac_timestamps_the_follower_does_not_lock() {
    let mut scheduler = Scheduler::new(32);
    scheduler.net().set_default(Impairment::LAN);
    let master = Device::add(&mut scheduler, 1, host_clock(5_000, 0), 0, false);
    let mut follower = Device::add(&mut scheduler, 2, host_clock(77_000, 0), 0, true);
    master.command(PtpCommand::CreateSystem {
        config: hardware_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    follower.command(PtpCommand::Start {
        config: hardware_config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    scheduler.run_for(Duration::from_secs(10));
    let events = follower.events();
    assert!(!events.contains(&PtpEvent::State(ClockState::Locked)));
    assert_eq!(follower.fabric.steps(), 0);
    let counts = follower.counts();
    assert_eq!(counts.rx_taken, 0);
    assert!(counts.rx_missing >= 70, "{counts:?}");
}
