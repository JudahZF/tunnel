//! Protected flows on the simulated network, in virtual time (03 section 9,
//! 05 section 8.8): two senders of one protected group and three
//! receivers, through the failures of the Lambda PC plan, phase P5.
//!
//! The main sender renders v(k, t) on its two channels, the backup v(k +
//! 128, t), so each sample that a receiver presents shows its side. Each
//! receiver's app checks every presented sample against both patterns.
//!
//! - A main sender that withholds (halted), loses its link or is killed
//!   gives 0 missing samples at every receiver.
//! - Packet loss at one receiver moves every receiver to the backup within
//!   100 ms.
//! - A blocked report raises the split-mix alarm within 1 s.
//! - A cycle change of the main sender causes no switch; a kill during the
//!   cycle change switches about 1 s after the commit.

use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tunnel_core::media::test_pattern;
use tunnel_device::{
    Client, ClientError, DeviceIndex, DeviceStatus, ProtectSwitch, SimDeviceSpec, SimSystem,
};
use tunnel_host::audio::{AudioApp, Block};
use tunnel_host::net::sim::Impairment;
use tunnel_routing::master::QueryValue;
use tunnel_types::{
    ClockState, EndpointDecl, EndpointId, EndpointKind, ErrorCode, GroupId, MediaTime, PacketTime,
    Path, ProtectGroup, ProtectGroups, QueryKind, RouteOp, RouteOpKind, RouteRange, SampleRate,
    Side, TxnReply,
};

const RATE: SampleRate = SampleRate::Hz48000;
/// One second in samples.
const SECOND: u64 = 48_000;
/// The host-class declared latency at 48 kHz ([ROUTE-40]).
const L: u64 = 72;
const REQUEST: Duration = Duration::from_secs(15);

/// Media times that the main engine does not render: `[from, until)`.
#[derive(Debug)]
struct Window {
    from: AtomicU64,
    until: AtomicU64,
}

impl Window {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            from: AtomicU64::new(u64::MAX),
            until: AtomicU64::new(u64::MAX),
        })
    }

    fn set(&self, from: u64, until: u64) {
        self.until.store(until, Ordering::Relaxed);
        self.from.store(from, Ordering::Relaxed);
    }

    fn covers(&self, time: u64) -> bool {
        (self.from.load(Ordering::Relaxed)..self.until.load(Ordering::Relaxed)).contains(&time)
    }
}

/// An engine: v(k + offset, t) on its first source endpoint, and nothing,
/// withheld, for the cycles in its window (03 AB-25).
struct Engine {
    offset: u16,
    window: Arc<Window>,
}

impl AudioApp for Engine {
    fn process(&mut self, block: &mut Block<'_>) {
        let c = block.time().0;
        if self.window.covers(c) {
            block.withhold();
            return;
        }
        for k in 0..2 {
            if let Some(samples) = block.source(0, k) {
                for (i, sample) in samples.iter_mut().enumerate() {
                    *sample = test_pattern(k + self.offset, MediaTime(c + i as u64)).get();
                }
            }
        }
    }
}

/// What a receiver presents at one sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Heard {
    Main,
    Backup,
    /// Zeros: a missing sample (TIME-48).
    Silence,
    /// Neither pattern: a mixed or broken sample.
    Other,
}

/// The changes of what a receiver presents, by presentation time.
#[derive(Debug, Default)]
struct Log {
    last: Option<Heard>,
    changes: Vec<(u64, Heard)>,
}

/// A receiver's app: classifies every presented sample of its sink
/// endpoint. The simulation runs on one thread, so the mutex never waits.
struct Probe {
    log: Arc<Mutex<Log>>,
}

impl AudioApp for Probe {
    fn process(&mut self, block: &mut Block<'_>) {
        let start = block.time().0;
        let (Some(left), Some(right)) = (block.sink(0, 0), block.sink(0, 1)) else {
            return;
        };
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        for (offset, (&first, &second)) in left.iter().zip(right).enumerate() {
            let presented = start + offset as u64;
            let Some(time) = presented.checked_sub(L) else {
                continue;
            };
            let from = |channel: u16| {
                first == test_pattern(channel, MediaTime(time)).get()
                    && second == test_pattern(channel + 1, MediaTime(time)).get()
            };
            let heard = if from(0) {
                Heard::Main
            } else if from(128) {
                Heard::Backup
            } else if first == 0 && second == 0 {
                Heard::Silence
            } else {
                Heard::Other
            };
            if log.last != Some(heard) {
                log.last = Some(heard);
                log.changes.push((presented, heard));
            }
        }
    }
}

/// A host device at 10.0.0.`n` with `endpoints` and `app`.
fn spec(n: u8, endpoints: Vec<EndpointDecl>, app: Box<dyn AudioApp>) -> SimDeviceSpec {
    let mut spec = SimDeviceSpec::host(&format!("device {n}"), [10, 0, 0, n]);
    spec.config.endpoints = endpoints;
    spec.app = app;
    spec
}

fn endpoint(n: u8, kind: EndpointKind) -> EndpointDecl {
    EndpointDecl {
        id: EndpointId([n; 16]),
        kind,
        channel_count: 2,
        label: format!("endpoint {n:#x}"),
        channel_labels: None,
    }
}

struct Rig {
    sim: SimSystem,
    master: DeviceIndex,
    main: DeviceIndex,
    backup: DeviceIndex,
    /// R1, R2 and the master, which receives too.
    receivers: [DeviceIndex; 3],
    /// A receiver of normal flows that takes packet time 6 only.
    narrow: DeviceIndex,
    logs: [Arc<Mutex<Log>>; 3],
    window: Arc<Window>,
    client: Client,
    group: GroupId,
}

const MAIN: u8 = 0x21;
const SPARE: u8 = 0x22;
const BACKUP: u8 = 0x31;

impl Rig {
    /// The system, the group and its protected routes to the three
    /// receivers, with every group armed and on the main.
    fn new() -> Self {
        let mut sim = SimSystem::new(77);
        let window = Window::new();
        let logs: [Arc<Mutex<Log>>; 3] = Default::default();
        let probe = |log: &Arc<Mutex<Log>>| -> Box<dyn AudioApp> {
            Box::new(Probe {
                log: Arc::clone(log),
            })
        };
        let master = spec(1, vec![endpoint(0x13, EndpointKind::Sink)], probe(&logs[2]));
        let master = sim.add_device(master).unwrap();
        let mut main = spec(
            2,
            vec![
                endpoint(MAIN, EndpointKind::Source),
                endpoint(SPARE, EndpointKind::Source),
            ],
            Box::new(Engine {
                offset: 0,
                window: Arc::clone(&window),
            }),
        );
        main.config = main.config.protected_sender();
        main.config.capabilities.packet_times =
            vec![PacketTime::N6, PacketTime::N12, PacketTime::N24];
        let main = sim.add_device(main).unwrap();
        let mut backup = spec(
            3,
            vec![endpoint(BACKUP, EndpointKind::Source)],
            Box::new(Engine {
                offset: 128,
                window: Window::new(),
            }),
        );
        backup.config = backup.config.protected_sender();
        let backup = sim.add_device(backup).unwrap();
        let r1 = spec(4, vec![endpoint(0x41, EndpointKind::Sink)], probe(&logs[0]));
        let r1 = sim.add_device(r1).unwrap();
        let r2 = spec(5, vec![endpoint(0x51, EndpointKind::Sink)], probe(&logs[1]));
        let r2 = sim.add_device(r2).unwrap();
        let mut narrow = spec(
            6,
            vec![endpoint(0x61, EndpointKind::Sink)],
            Box::new(tunnel_host::audio::apps::Silence),
        );
        narrow.config.capabilities.packet_times = vec![PacketTime::N6];
        let narrow = sim.add_device(narrow).unwrap();

        sim.create_system(master, RATE).unwrap();
        for device in [main, backup, r1, r2, narrow] {
            sim.adopt(master, device).unwrap();
        }
        let others = [main, backup, r1, r2, narrow];
        assert!(
            sim.run_until(Duration::from_secs(40), |sim| {
                sim.status(master).master && others.iter().all(|d| follows(&sim.status(*d)))
            }),
            "the system did not settle"
        );
        let client = sim.device_client(master).unwrap();
        let group = GroupId::new(1).unwrap();
        let mut rig = Self {
            sim,
            master,
            main,
            backup,
            receivers: [r1, r2, master],
            narrow,
            logs,
            window,
            client,
            group,
        };
        rig.wait_for_endpoints(7);
        let groups = ProtectGroups::new(vec![ProtectGroup {
            id: group,
            main: EndpointId([MAIN; 16]),
            backup: EndpointId([BACKUP; 16]),
        }])
        .unwrap();
        rig.txn(|client| client.set_protection(groups.clone()));
        let ops: Vec<RouteOp> = [0x41, 0x51, 0x13]
            .into_iter()
            .map(|sink| route_op(RouteOpKind::Add, MAIN, sink))
            .collect();
        rig.txn(|client| client.route(ops.clone()));
        rig.sim.run_for(Duration::from_secs(3));
        rig.assert_receivers(|state| state.side == Side::Main && state.armed);
        rig
    }

    fn wait_for_endpoints(&mut self, count: usize) {
        for _ in 0..40 {
            let pending = self.client.query(QueryKind::Endpoints, None);
            if let Ok(QueryValue::Endpoints(records)) = self.sim.wait(pending, REQUEST)
                && records.len() == count
                && records.iter().all(|r| r.active_host.is_some())
            {
                return;
            }
            self.sim.run_for(Duration::from_millis(500));
        }
        panic!("the endpoints did not become active");
    }

    /// A transaction, asked again while the master is busy ([ROUTE-24]).
    fn txn(&mut self, request: impl Fn(&Client) -> tunnel_device::Pending<TxnReply>) -> TxnReply {
        for _ in 0..20 {
            match self.sim.wait(request(&self.client), REQUEST) {
                Ok(reply) => return reply,
                Err(ClientError::Rejected(error)) if error.code.effective() == ErrorCode::Busy => {
                    self.sim.run_for(Duration::from_millis(500));
                }
                Err(error) => panic!("request failed: {error}"),
            }
        }
        panic!("the master stayed busy");
    }

    fn select(&mut self, side: Side) {
        let pending = self.client.protect_select(self.group, side);
        self.sim.wait(pending, REQUEST).unwrap();
    }

    /// The media time of the main sender now.
    fn media_now(&self) -> u64 {
        let nanos = self.sim.ptp_now_ns(self.master).unwrap();
        u64::try_from(nanos * i128::from(SECOND) / 1_000_000_000).unwrap()
    }

    /// The changes of what each receiver presents since `from`.
    fn changes(&self, from: u64) -> [Vec<(u64, Heard)>; 3] {
        self.logs.each_ref().map(|log| {
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .changes
                .iter()
                .copied()
                .filter(|(p, _)| *p >= from)
                .collect()
        })
    }

    /// Every receiver made exactly one change since `from`: a hard cut to
    /// `side` with no missing or mixed sample (03 AB-28). Returns the cut
    /// times.
    fn assert_one_cut(&self, from: u64, side: Heard) -> [u64; 3] {
        self.changes(from).map(|changes| match changes[..] {
            [(at, heard)] if heard == side => at,
            _ => panic!("not one cut to {side:?}: {changes:?}"),
        })
    }

    fn states(&self) -> Vec<tunnel_types::ProtectState> {
        self.receivers
            .iter()
            .flat_map(|r| self.sim.status(*r).protection)
            .collect()
    }

    fn assert_receivers(&self, check: impl Fn(&tunnel_types::ProtectState) -> bool) {
        let states = self.states();
        assert_eq!(states.len(), 3, "{states:?}");
        assert!(states.iter().all(check), "{states:?}");
    }

    /// Back to the main, by operator command, with no missing sample. The
    /// operator waits until the main has played for a moment: a command
    /// does not check the slot that it cuts at (03 AB-31).
    fn back_to_main(&mut self) {
        self.sim.run_for(Duration::from_millis(200));
        let from = self.media_now();
        self.select(Side::Main);
        self.sim.run_for(Duration::from_secs(2));
        self.assert_one_cut(from, Heard::Main);
        self.assert_receivers(|state| state.side == Side::Main && state.armed && !state.split);
    }
}

fn follows(status: &DeviceStatus) -> bool {
    status.registered && status.clock == Some(ClockState::Locked)
}

fn route_op(kind: RouteOpKind, source: u8, sink: u8) -> RouteOp {
    RouteOp {
        kind,
        range: RouteRange {
            source: EndpointId([source; 16]),
            source_first: 0,
            sink: EndpointId([sink; 16]),
            sink_first: 0,
            count: NonZeroU16::new(2).unwrap(),
        },
    }
}

fn lossy() -> Impairment {
    Impairment {
        loss_ppm: 1_000_000,
        ..Impairment::LAN
    }
}

/// P5: every way in which the main stops gives 0 missing samples; a loss at
/// one receiver moves all within 100 ms; a blocked report raises split mix;
/// a cycle change does not switch, and a kill during it does.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one system through every P5 case, in order"
)]
fn redundant_senders_through_every_failure() {
    let mut rig = Rig::new();
    let switches = rig.sim.take_protect_switches(rig.backup).unwrap();
    let group = rig.group;

    // Halted (DspHalted with the process alive): the main withholds.
    let from = rig.media_now();
    rig.window.set(from + SECOND / 10, u64::MAX);
    rig.sim.run_for(Duration::from_secs(2));
    let cuts = rig.assert_one_cut(from, Heard::Backup);
    rig.assert_receivers(|state| state.side == Side::Backup && !state.split);
    // AB-32: the backup engine learns that it took over.
    assert_eq!(
        switches.try_iter().collect::<Vec<_>>(),
        [ProtectSwitch {
            group,
            side: Side::Backup,
        }]
    );
    let spread = cuts.iter().max().unwrap() - cuts.iter().min().unwrap();
    println!("halted: cuts at {cuts:?}, spread {spread} samples");
    rig.window.set(u64::MAX, u64::MAX);
    rig.back_to_main();
    assert_eq!(switches.try_iter().last().map(|s| s.side), Some(Side::Main));

    // CT-AB-11 (b), CTL-49: a switch command while every receiver waits for
    // the T of a transaction (a priority2 change, COMMIT_WAIT) is accepted
    // and cuts at the next group slot, before T.
    let devices = rig.receivers.map(|r| (rig.sim.status(r).device, 120));
    let roles = tunnel_types::RoleChanges {
        master: None,
        backup: None,
        priority2: Some(devices.to_vec()),
    };
    let reply = rig.txn(|client| client.set_roles(roles.clone()));
    let from = rig.media_now();
    assert!(from < reply.at.0);
    rig.select(Side::Backup);
    rig.sim.run_for(Duration::from_millis(20));
    let cuts = rig.assert_one_cut(from, Heard::Backup);
    assert!(
        cuts.iter().all(|&at| at < reply.at.0),
        "{cuts:?} before {}",
        reply.at.0
    );
    rig.sim.run_for(Duration::from_secs(1));
    rig.back_to_main();

    // The main sender loses its link.
    let main_host = rig.sim.host(rig.main);
    let from = rig.media_now();
    rig.sim.net().set_link_up(main_host, Path::A, false);
    rig.sim.run_for(Duration::from_secs(1));
    rig.assert_one_cut(from, Heard::Backup);
    rig.sim.net().set_link_up(main_host, Path::A, true);
    rig.sim.run_for(Duration::from_secs(3));
    rig.back_to_main();

    // Packet loss at one receiver: every receiver is on the backup within
    // 100 ms of the first cut (ROUTE-90).
    let r1_host = rig.sim.host(rig.receivers[0]);
    let from = rig.media_now();
    rig.sim.net().set_link(main_host, r1_host, Path::A, lossy());
    rig.sim.run_for(Duration::from_secs(1));
    let cuts = rig.assert_one_cut(from, Heard::Backup);
    let spread = cuts.iter().max().unwrap() - cuts[0];
    assert!(
        cuts[0] == *cuts.iter().min().unwrap(),
        "R1 cut first: {cuts:?}"
    );
    assert!(spread <= SECOND / 10, "spread {spread} samples");
    println!("loss at one receiver: cuts at {cuts:?}, spread {spread} samples");
    rig.sim
        .net()
        .set_link(main_host, r1_host, Path::A, Impairment::LAN);
    rig.back_to_main();

    // A blocked report: R1 loses the main and cannot reach the master. It
    // cuts and raises split mix after 1 s; the others stay on the main.
    let master_host = rig.sim.host(rig.master);
    let from = rig.media_now();
    rig.sim.net().set_link(main_host, r1_host, Path::A, lossy());
    rig.sim
        .net()
        .set_link(r1_host, master_host, Path::A, lossy());
    rig.sim.run_for(Duration::from_millis(100));
    let r1 = rig.receivers[0];
    let cut = match rig.changes(from)[0][..] {
        [(at, Heard::Backup)] => at,
        ref other => panic!("R1 did not cut: {other:?}"),
    };
    // The alarm rises 1 s after the cut (AB-33), and the device shows it
    // at once.
    let split = |sim: &SimSystem| sim.status(r1).protection.first().is_some_and(|s| s.split);
    assert!(rig.sim.run_until(Duration::from_millis(2_100), split));
    let shown = rig.media_now() - cut;
    assert!(
        (SECOND..=SECOND + SECOND / 50).contains(&shown),
        "split mix shown {shown} samples after the cut"
    );
    let state = rig.sim.status(r1).protection[0];
    assert_eq!(state.side, Side::Backup);
    assert!(rig.changes(from)[1].is_empty() && rig.changes(from)[2].is_empty());
    println!("blocked report: split mix shown {shown} samples after R1's cut");
    // R1 reaches the master again: its Status moves the whole group to the
    // backup, the safe side (ROUTE-91).
    rig.sim
        .net()
        .set_link(main_host, r1_host, Path::A, Impairment::LAN);
    rig.sim
        .net()
        .set_link(r1_host, master_host, Path::A, Impairment::LAN);
    rig.sim.run_for(Duration::from_secs(3));
    rig.assert_receivers(|state| state.side == Side::Backup && !state.split);
    rig.back_to_main();

    // Killed: the main sender loses power.
    let from = rig.media_now();
    rig.sim.power_off(rig.main);
    rig.sim.run_for(Duration::from_secs(1));
    rig.assert_one_cut(from, Heard::Backup);
    let engine = Engine {
        offset: 0,
        window: Arc::clone(&rig.window),
    };
    rig.sim.power_on(rig.main, Box::new(engine)).unwrap();
    let main = rig.main;
    assert!(
        rig.sim
            .run_until(Duration::from_mins(1), |sim| follows(&sim.status(main)))
    );
    rig.sim.run_for(Duration::from_secs(2));
    rig.back_to_main();

    // A cycle change of the main sender: a normal flow with packet time 6
    // from its spare source. The transaction raises the arm count (ROUTE-89)
    // and the new session is silent for 0.5 s after T: no switch.
    let from = rig.media_now();
    let add = vec![route_op(RouteOpKind::Add, SPARE, 0x61)];
    let reply = rig.txn(|client| client.route(add.clone()));
    let t = reply.at.0;
    rig.window.set(t, t + SECOND / 2);
    rig.sim.run_for(Duration::from_secs(3));
    let changes = rig.changes(from);
    for receiver in &changes {
        assert!(
            receiver
                .iter()
                .all(|(_, heard)| matches!(heard, Heard::Main | Heard::Silence)),
            "a switch: {receiver:?}"
        );
    }
    rig.assert_receivers(|state| state.side == Side::Main && state.armed);
    rig.window.set(u64::MAX, u64::MAX);

    // A kill during the cycle change: the change back to 12 raises the arm
    // count again, the main dies at T, and every receiver switches about 1 s
    // after T (03 AB-30).
    let from = rig.media_now();
    let remove = vec![route_op(RouteOpKind::Remove, SPARE, 0x61)];
    let reply = rig.txn(|client| client.route(remove.clone()));
    let t = reply.at.0;
    rig.window.set(t, u64::MAX);
    rig.sim.run_for(Duration::from_secs(3));
    let after: Vec<u64> = rig
        .changes(from)
        .iter()
        .map(|changes| {
            let cut = changes
                .iter()
                .find(|(_, heard)| *heard == Heard::Backup)
                .unwrap_or_else(|| panic!("no switch: {changes:?}"))
                .0;
            assert!(changes.last().unwrap().1 == Heard::Backup, "{changes:?}");
            cut - t
        })
        .collect();
    println!("kill during a cycle change: switches {after:?} samples after T");
    assert!(
        after
            .iter()
            .all(|&d| (SECOND..=SECOND + SECOND / 10).contains(&d)),
        "{after:?}"
    );
    assert!(rig.sim.status(rig.narrow).registered);
}
