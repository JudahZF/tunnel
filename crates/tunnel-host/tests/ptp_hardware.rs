//! The PTP driver on the hardware time base ([TIME-31]) in the simulator.
//!
//! Each device has a model of the PL MAC at its network boundary: when an
//! event message leaves or arrives, the model makes the MAC's timestamp
//! record from its fabric clock and runs it through the real matchers
//! (`tunnel_host::mac::matcher`) into the real table
//! (`tunnel_host::mac::timestamps`), as the bridge does on the board. The
//! fabric clock runs on its own oscillator, apart from the host clock, and
//! only the PTP driver's clock actions steer it.

mod common;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use common::{address, clock_config, host_clock, stored};
use tunnel_host::clock::Clock;
use tunnel_host::config::Ports;
use tunnel_host::driver::{Driver, DriverClass};
use tunnel_host::mac::frame::EventKey;
use tunnel_host::mac::matcher::{RxMatcher, TxMatcher};
use tunnel_host::mac::record::TimestampRecord;
use tunnel_host::mac::timestamps::{HardwareTimestamps, TableCounts};
use tunnel_host::net::sim::{HostClock, HostSpec, Impairment};
use tunnel_host::net::{
    BindSpec, Interfaces, Memberships, Net, NetError, Received, ReaderStats, SocketId,
};
use tunnel_host::ptp::driver::{PtpDriver, PtpSetup};
use tunnel_host::ptp::hardware::{FabricAction, FabricClock, FabricClockError, HardwareTime, TimeBase};
use tunnel_host::ptp::messages::{self, PtpCommand, PtpControlEnds, PtpEvent};
use tunnel_host::ptp_clock::{PtpClock, PtpClockWriter};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_host::store::MemoryStore;
use tunnel_ptp::ClockConfig;
use tunnel_types::{ClockRole, ClockState, Dscp, Instant, Interface, LatencyClass, Path, PtpTimestamp};

/// Hardware-class bound A with transparent clocks or direct cables
/// ([TIME-32], 02 section 8).
const BOUND_NS: i128 = 500;

/// The fabric clock: `tunnel_disciplined_clock` as a linear model of host
/// time with its own oscillator error.
struct Fabric {
    host: Arc<dyn Clock>,
    /// The PL oscillator against the host oscillator, in ppb.
    oscillator_ppb: i64,
    anchor: Instant,
    anchor_ns: i128,
    adjust_ppt: i64,
    timeline: u64,
    seeded: bool,
    valid: bool,
    steps: u32,
}

impl Fabric {
    fn at(&self, mono: Instant) -> i128 {
        let elapsed = i128::from(mono.as_nanos()) - i128::from(self.anchor.as_nanos());
        let rate = 1_000_000_000_000 + i128::from(self.oscillator_ppb) * 1000 + i128::from(self.adjust_ppt);
        self.anchor_ns + elapsed * rate / 1_000_000_000_000
    }

    fn now_ns(&self) -> i128 {
        self.at(self.host.now())
    }

    fn reanchor(&mut self, ns: i128) {
        self.anchor = self.host.now();
        self.anchor_ns = ns;
    }
}

#[derive(Clone)]
struct SharedFabric(Arc<Mutex<Fabric>>);

impl SharedFabric {
    fn lock(&self) -> std::sync::MutexGuard<'_, Fabric> {
        self.0.lock().unwrap()
    }
}

impl FabricClock for SharedFabric {
    fn apply(&mut self, action: FabricAction) -> Result<u64, FabricClockError> {
        let mut fabric = self.lock();
        match action {
            FabricAction::Seed(time) => {
                fabric.reanchor(i128::try_from(time.as_nanos()).unwrap());
                fabric.seeded = true;
                fabric.timeline += 1;
            }
            FabricAction::Step(delta) => {
                if !fabric.seeded {
                    return Err(FabricClockError::Refused(4));
                }
                let now = fabric.now_ns();
                fabric.reanchor(now + delta);
                fabric.timeline += 1;
                fabric.steps += 1;
            }
            FabricAction::Frequency(adjust) => {
                let now = fabric.now_ns();
                fabric.reanchor(now);
                fabric.adjust_ppt = adjust.0;
            }
        }
        Ok(fabric.timeline)
    }

    fn set_state(&mut self, state: ClockState, valid: bool) -> Result<u64, FabricClockError> {
        let mut fabric = self.lock();
        let needs_valid = matches!(
            state,
            ClockState::Locked | ClockState::Holdover | ClockState::Claiming | ClockState::Master
        );
        if needs_valid && !valid {
            return Err(FabricClockError::Refused(7));
        }
        fabric.valid = valid;
        Ok(fabric.timeline)
    }

    fn now(&mut self) -> Option<PtpTimestamp> {
        let fabric = self.lock();
        fabric
            .seeded
            .then(|| PtpTimestamp::from_nanos(u128::try_from(fabric.now_ns()).unwrap()).unwrap())
    }
}

/// The PL MAC at the device's network boundary.
struct Mac {
    fabric: SharedFabric,
    timestamps: HardwareTimestamps,
    rx: RxMatcher,
    tx: TxMatcher,
    rx_index: u32,
    tx_index: u32,
    /// Event sockets (port 319) and their path.
    event_sockets: Vec<(SocketId, Path)>,
    /// Lose every RX record, as a full queue would.
    lose_rx_records: bool,
}

/// An Ethernet/IPv4/UDP frame to port 319 around `message`.
fn frame(message: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x01, 0x00, 0x5e, 0x00, 0x01, 0x81, 0x02, 0, 0, 0, 0, 1, 0x08, 0x00];
    let total = u16::try_from(28 + message.len()).unwrap();
    frame.extend_from_slice(&[0x45, 0xb8]);
    frame.extend_from_slice(&total.to_be_bytes());
    frame.extend_from_slice(&[0, 0, 0x40, 0, 1, 17, 0, 0, 192, 168, 1, 1, 224, 0, 1, 129]);
    frame.extend_from_slice(&[0x01, 0x3f, 0x01, 0x3f]);
    frame.extend_from_slice(&u16::try_from(8 + message.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(message);
    frame
}

impl Mac {
    fn path(&self, socket: SocketId) -> Option<Path> {
        self.event_sockets
            .iter()
            .find(|(id, _)| *id == socket)
            .map(|(_, path)| *path)
    }

    /// The record the MAC makes for an event message at host time `mono`.
    fn record(&self, mono: Instant, path: Path, key: EventKey, index: u32) -> TimestampRecord {
        let fabric = self.fabric.lock();
        let ns = fabric.at(mono);
        TimestampRecord {
            seconds: u64::try_from(ns / 1_000_000_000).unwrap(),
            nanoseconds: u32::try_from(ns % 1_000_000_000).unwrap(),
            fraction: 0,
            valid: fabric.valid,
            index,
            media: false,
            sequence_id: key.sequence_id,
            message_type: key.message_type,
            path,
            source: key.source,
            epoch: 0,
            timeline: fabric.timeline,
        }
    }

    fn sent(&mut self, socket: SocketId, message: &[u8], at: Instant) {
        let (Some(path), Some(key)) = (self.path(socket), EventKey::of_message(message)) else {
            return;
        };
        let index = self.tx_index;
        self.tx_index += 1;
        self.tx.frame(index, &frame(message));
        let record = self.record(at, path, key, index);
        if let Some(matched) = self.tx.record(&record) {
            self.timestamps.publish_tx(matched);
        }
    }

    fn received(&mut self, socket: SocketId, message: &[u8], at: Instant) {
        let (Some(path), Some(key)) = (self.path(socket), EventKey::of_message(message)) else {
            return;
        };
        let index = self.rx_index;
        self.rx_index += 1;
        if !self.lose_rx_records {
            self.rx.record(self.record(at, path, key, index));
        }
        if let Some(matched) = self.rx.frame(index, &frame(message)) {
            self.timestamps.publish_rx(matched);
        }
    }
}

/// The host's net with the MAC model in between.
struct MacNet<'a> {
    net: &'a mut dyn Net,
    mac: &'a Mutex<Mac>,
}

impl Net for MacNet<'_> {
    fn interfaces(&self) -> Interfaces {
        self.net.interfaces()
    }
    fn link_up(&self, path: Path) -> bool {
        self.net.link_up(path)
    }
    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError> {
        let socket = self.net.bind(spec)?;
        if let (319, tunnel_host::net::BindAt::Path(path)) = (spec.port, spec.at) {
            self.mac.lock().unwrap().event_sockets.push((socket, path));
        }
        Ok(socket)
    }
    fn bind_with_mapping(&mut self, spec: &BindSpec, clock: &PtpClock) -> Result<SocketId, NetError> {
        self.net.bind_with_mapping(spec, clock)
    }
    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError> {
        self.net.local_addr(socket)
    }
    fn close(&mut self, socket: SocketId) {
        self.net.close(socket);
    }
    fn send(&mut self, socket: SocketId, to: SocketAddrV4, datagram: &[u8]) -> Result<Instant, NetError> {
        let sent = self.net.send(socket, to, datagram)?;
        self.mac.lock().unwrap().sent(socket, datagram, sent);
        Ok(sent)
    }
    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        let received = self.net.recv_until(socket, buf, until)?;
        if let Some(received) = &received {
            self.mac
                .lock()
                .unwrap()
                .received(socket, &buf[..received.len], received.at);
        }
        Ok(received)
    }
    fn drained_until(&self, socket: SocketId) -> Option<Instant> {
        self.net.drained_until(socket)
    }
    fn reader_stats(&self, socket: SocketId) -> Option<ReaderStats> {
        self.net.reader_stats(socket)
    }
    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.net.join(socket, group)
    }
    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.net.leave(socket, group)
    }
    fn memberships(&mut self, socket: SocketId, groups: usize) -> Result<Box<dyn Memberships>, NetError> {
        self.net.memberships(socket, groups)
    }
    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError> {
        self.net.set_dscp(socket, dscp)
    }
    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError> {
        self.net.set_multicast_ttl(socket, ttl)
    }
}

/// The PTP driver with the MAC model on its net.
struct WithMac {
    driver: PtpDriver,
    mac: Arc<Mutex<Mac>>,
}

impl Driver for WithMac {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        self.driver.poll(now, &mut MacNet { net, mac: &self.mac })
    }
}

struct Device {
    fabric: SharedFabric,
    timestamps: HardwareTimestamps,
    software: PtpClock,
    ptp: PtpControlEnds,
}

impl Device {
    fn add(scheduler: &mut Scheduler, n: u8, clock: HostClock, oscillator_ppb: i64, lose_rx: bool) -> Self {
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
        let fabric = SharedFabric(Arc::new(Mutex::new(Fabric {
            host: runtime.clock(),
            oscillator_ppb,
            anchor: Instant::from_nanos(0),
            anchor_ns: 0,
            adjust_ppt: 0,
            timeline: 0,
            seeded: false,
            valid: false,
            steps: 0,
        })));
        let timestamps = HardwareTimestamps::new();
        let mac = Arc::new(Mutex::new(Mac {
            fabric: fabric.clone(),
            timestamps: timestamps.clone(),
            rx: RxMatcher::new(Path::A),
            tx: TxMatcher::new(Path::A),
            rx_index: 0,
            tx_index: 0,
            event_sockets: Vec::new(),
            lose_rx_records: lose_rx,
        }));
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
                clock: Box::new(fabric.clone()),
            }),
        };
        let driver = PtpDriver::new(&mut MacNet { net: &mut worker.net, mac: &mac }, setup).unwrap();
        runtime.start(worker, Box::new(WithMac { driver, mac })).unwrap();
        Self {
            fabric,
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
fn worst_offset(scheduler: &mut Scheduler, master: &Device, device: &Device, span: Duration) -> i128 {
    let mut worst = 0;
    for _ in 0..span.as_millis() / 100 {
        scheduler.run_for(Duration::from_millis(100));
        let offset = device.fabric.lock().now_ns() - master.fabric.lock().now_ns();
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
    let mut follower = Device::add(&mut scheduler, 2, host_clock(77_000, -100_000), -20_000, false);

    master.command(PtpCommand::CreateSystem {
        config: hardware_config(1),
        priority2: ClockRole::PRIORITY2_DEFAULT,
    });
    follower.command(PtpCommand::Start {
        config: hardware_config(2),
        stored: stored(ClockRole::PRIORITY1_MASTER_CAPABLE),
    });
    scheduler.run_for(Duration::from_secs(30));
    assert!(follower.events().contains(&PtpEvent::State(ClockState::Locked)));
    assert!(follower.fabric.lock().valid, "the fabric clock got STATE valid");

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
    assert!(sent.abs_diff(synced) <= 1, "{sent} Sync sent, {synced} received");
    for counts in [master_counts, follower_counts] {
        assert_eq!(
            (counts.rx_missing, counts.tx_missing, counts.clock_errors, counts.rx_evicted, counts.tx_evicted),
            (0, 0, 0, 0, 0),
            "{counts:?}"
        );
    }
    // The software mirror is not the time base: it is far off by now.
    let host_ns = |device: &Device| {
        let mono = device.fabric.lock().host.now();
        i128::try_from(device.software.mapping().ptp(mono).unwrap().as_nanos()).unwrap()
    };
    let mirror = (host_ns(&follower) - master.fabric.lock().now_ns()).abs();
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
    assert_eq!(follower.fabric.lock().steps, 0);
    let counts = follower.counts();
    assert_eq!(counts.rx_taken, 0);
    assert!(counts.rx_missing >= 70, "{counts:?}");
}
