//! Multi-device behaviour on the simulated network: system creation and
//! adoption, the staged commit, restore after a power cycle, handover,
//! master loss with and without a backup, a stray master, release,
//! preflight and the route policy.

use std::num::NonZeroU16;
use std::time::Duration;

use tunnel_control::{Membership, Message, open};
use tunnel_device::{
    Adoption, Client, ClientError, DeviceIndex, DeviceStatus, SimDeviceSpec, SimSystem,
};
use tunnel_host::audio::apps::Silence;
use tunnel_host::records;
use tunnel_host::store::MemoryStore;
use tunnel_routing::master::QueryValue;
use tunnel_types::constants::CONTROL_PORT;
use tunnel_types::{
    BackupChange, ClockState, DeviceId, DeviceTable, EndpointDecl, EndpointId, EndpointKind, Epoch,
    ErrorCode, PolicyRules, PreflightState, PreflightVerdict, QueryKind, RoleChanges, Route,
    RouteOp, RouteOpKind, RoutePolicy, RouteRange, SampleRate, SinkGrant, SystemKey, TableVersion,
    TxnReply,
};

/// Long enough for any single request, including adoption.
const REQUEST: Duration = Duration::from_secs(15);

/// Long enough for PTP to lock and every device to register.
const SETTLE: Duration = Duration::from_secs(30);

fn endpoint(n: u8, kind: EndpointKind) -> EndpointDecl {
    EndpointDecl {
        id: EndpointId([n; 16]),
        kind,
        channel_count: 2,
        label: format!("endpoint {n}"),
        channel_labels: None,
    }
}

/// A host device at 10.0.0.`n` with `endpoints`.
fn device(sim: &mut SimSystem, n: u8, endpoints: Vec<EndpointDecl>) -> DeviceIndex {
    let mut spec = SimDeviceSpec::host(&format!("device {n}"), [10, 0, 0, n]);
    spec.config.endpoints = endpoints;
    sim.add_device(spec).unwrap()
}

fn id(sim: &SimSystem, device: DeviceIndex) -> DeviceId {
    sim.status(device).device
}

/// True when `status` follows an accepted master and is registered with
/// it.
fn follows(status: &DeviceStatus) -> bool {
    status.registered && status.clock == Some(ClockState::Locked)
}

/// Runs until `master` is master and every other device is locked and
/// registered.
fn settle(sim: &mut SimSystem, master: DeviceIndex, others: &[DeviceIndex]) {
    let settled = sim.run_until(SETTLE, |sim| {
        sim.status(master).master && others.iter().all(|d| follows(&sim.status(*d)))
    });
    assert!(settled, "the system did not settle");
}

/// A system created on the first device, with every other device
/// adopted.
fn system(sim: &mut SimSystem, devices: &[DeviceIndex]) {
    let (&master, others) = devices.split_first().unwrap();
    sim.create_system(master, SampleRate::Hz48000).unwrap();
    for &other in others {
        sim.adopt(master, other).unwrap();
    }
    settle(sim, master, others);
}

fn query(sim: &mut SimSystem, client: &Client, kind: QueryKind) -> QueryValue {
    let pending = client.query(kind, None);
    sim.wait(pending, REQUEST).unwrap()
}

/// Runs until the master has made every declared endpoint active
/// ([ROUTE-56]).
fn wait_for_endpoints(sim: &mut SimSystem, client: &Client, count: usize) {
    for _ in 0..40 {
        if let QueryValue::Endpoints(records) = query(sim, client, QueryKind::Endpoints)
            && records.len() == count
            && records.iter().all(|r| r.active_host.is_some())
        {
            return;
        }
        sim.run_for(Duration::from_millis(500));
    }
    panic!("the endpoints did not become active");
}

/// One route operation: `source` channels 0 and 1 to `sink` channels 0 and
/// 1.
fn add_routes(source: &EndpointDecl, sink: &EndpointDecl) -> Vec<RouteOp> {
    vec![RouteOp {
        kind: RouteOpKind::Add,
        range: RouteRange {
            source: source.id,
            source_first: 0,
            sink: sink.id,
            sink_first: 0,
            count: NonZeroU16::new(2).unwrap(),
        },
    }]
}

/// Routes `source` to `sink`, and retries while the master is busy with
/// its rebuild or maintenance ([ROUTE-24]).
fn route(sim: &mut SimSystem, client: &Client, ops: &[RouteOp]) -> TxnReply {
    for _ in 0..20 {
        let pending = client.route(ops.to_vec());
        match sim.wait(pending, REQUEST) {
            Ok(reply) => return reply,
            Err(ClientError::Rejected(error)) if error.code.effective() == ErrorCode::Busy => {
                sim.run_for(Duration::from_millis(500));
            }
            Err(error) => panic!("route failed: {error}"),
        }
    }
    panic!("the master stayed busy");
}

/// Runs until the transaction of `reply` has swapped on every device in
/// `devices`, and returns that table version ([ROUTE-53]).
fn committed(
    sim: &mut SimSystem,
    devices: &[DeviceIndex],
    master: DeviceIndex,
    reply: TxnReply,
) -> TableVersion {
    let version = TableVersion {
        epoch: sim.status(master).accepted_epoch,
        txn: reply.txn,
    };
    let swapped = sim.run_until(Duration::from_secs(2), |sim| {
        devices
            .iter()
            .all(|d| sim.status(*d).table_version == version)
    });
    assert!(swapped, "the transaction did not swap everywhere");
    version
}

fn table(store: &MemoryStore) -> DeviceTable {
    records::load::<DeviceTable>(store).unwrap().unwrap()
}

fn key(store: &MemoryStore) -> SystemKey {
    records::load::<SystemKey>(store).unwrap().unwrap()
}

fn routes(sim: &mut SimSystem, client: &Client) -> Vec<Route> {
    match query(sim, client, QueryKind::Routes) {
        QueryValue::Routes(routes) => routes,
        other => panic!("not routes: {other:?}"),
    }
}

/// [DISC-10], [DISC-18] to [DISC-25], [DISC-29], [ROUTE-61]: a system
/// starts on one device, a second device is adopted into it, accepts the
/// master with epoch 1, registers and reports Status.
#[test]
fn create_system_and_adopt_a_device() {
    let mut sim = SimSystem::new(1);
    let a = device(&mut sim, 1, Vec::new());
    let b = device(&mut sim, 2, Vec::new());
    let system = sim.create_system(a, SampleRate::Hz48000).unwrap();
    assert!(sim.run_until(Duration::from_secs(1), |sim| sim.status(a).master));
    sim.adopt(a, b).unwrap();
    settle(&mut sim, a, &[b]);

    let adopted = Adoption::Adopted {
        system,
        sample_rate: SampleRate::Hz48000,
        ptp_domain: 84,
    };
    let (master, device) = (sim.status(a), sim.status(b));
    assert_eq!((master.adoption, device.adoption), (adopted, adopted));
    assert_eq!(device.accepted_epoch, Epoch(1));
    assert_eq!(device.grandmaster.map(|g| g.device), Some(master.device));
    // TIME-30: the follower publishes the offset of its last PTP Status.
    assert!(sim.run_until(Duration::from_secs(10), |sim| {
        sim.status(b).clock_offset_ns.is_some()
    }));
    // DISC-23: the system key is the same on both devices.
    assert_eq!(key(sim.store(a)).as_bytes(), key(sim.store(b)).as_bytes());

    let client = sim.device_client(a).unwrap();
    let QueryValue::Devices(records) = query(&mut sim, &client, QueryKind::Devices) else {
        panic!("not devices");
    };
    let registered: Vec<DeviceId> = records.iter().map(|r| r.device).collect();
    let mut expected = vec![master.device, device.device];
    expected.sort();
    assert_eq!(registered, expected);
}

/// A system of a source device (the master) and a sink device with both
/// endpoints active, and the client of the master.
fn routed_pair(seed: u64) -> (SimSystem, DeviceIndex, DeviceIndex, Client, TxnReply) {
    let source = endpoint(1, EndpointKind::Source);
    let sink = endpoint(2, EndpointKind::Sink);
    let mut sim = SimSystem::new(seed);
    let a = device(&mut sim, 1, vec![source.clone()]);
    let b = device(&mut sim, 2, vec![sink.clone()]);
    system(&mut sim, &[a, b]);
    let client = sim.device_client(a).unwrap();
    wait_for_endpoints(&mut sim, &client, 2);
    let reply = route(&mut sim, &client, &add_routes(&source, &sink));
    committed(&mut sim, &[a, b], a, reply);
    (sim, a, b, client, reply)
}

/// [ROUTE-35], [ROUTE-48] to [ROUTE-53], [CTL-37]: a route request becomes
/// one transaction; the master commits its own half locally and sends the
/// other device a Commit with the same T, and both devices swap to the same
/// table version and store their halves ([ROUTE-30]).
#[test]
fn route_request_commits_on_both_devices_at_one_time() {
    let source = endpoint(1, EndpointKind::Source);
    let sink = endpoint(2, EndpointKind::Sink);
    let mut sim = SimSystem::new(2);
    let a = device(&mut sim, 1, vec![source.clone()]);
    let b = device(&mut sim, 2, vec![sink.clone()]);
    system(&mut sim, &[a, b]);
    let client = sim.device_client(a).unwrap();
    wait_for_endpoints(&mut sim, &client, 2);

    sim.net().set_capture(true);
    let reply = route(&mut sim, &client, &add_routes(&source, &sink));
    assert_ne!(reply.txn, TxnReply::NO_CHANGE.txn);
    assert!(reply.at.is_commit_aligned());
    let version = committed(&mut sim, &[a, b], a, reply);

    // The Commit to the sink device carries the T of the TxnReply.
    let b_id = id(&sim, b);
    let b_key = key(sim.store(b));
    let system = records::load::<records::Membership>(sim.store(b))
        .unwrap()
        .unwrap()
        .system;
    let commits: Vec<_> = sim
        .net()
        .take_capture()
        .into_iter()
        .filter(|packet| packet.to.port() == CONTROL_PORT)
        .filter_map(|packet| {
            let opened = open(
                &packet.bytes,
                b_id.into(),
                Membership::Member {
                    system,
                    key: &b_key,
                },
            )
            .ok()?;
            match opened.message() {
                Ok(Message::Commit(commit)) if commit.txn == reply.txn => Some(commit.at),
                _ => None,
            }
        })
        .collect();
    assert!(!commits.is_empty());
    assert!(commits.iter().all(|at| *at == reply.at));

    let (tx, rx) = (table(sim.store(a)), table(sim.store(b)));
    assert_eq!((tx.version, rx.version), (version, version));
    assert_eq!((tx.tx.len(), rx.rx.len()), (1, 1));
    assert_eq!(tx.tx[0].id, rx.rx[0].id);
    assert_eq!(rx.rx[0].sender, id(&sim, a));
    assert_eq!(rx.rx[0].map.len(), 2);
}

/// [ROUTE-32], [ROUTE-22]: the master loses power. At boot it restores
/// its committed table before anything else, the system elects a master
/// again, and the rebuild keeps the routes and both halves of the flow.
#[test]
fn master_restart_restores_its_table() {
    let (mut sim, a, b, _client, reply) = routed_pair(3);
    let version = sim.status(a).table_version;
    assert_eq!(version.txn, reply.txn);
    let before = (table(sim.store(a)).tx, table(sim.store(b)).rx);

    sim.power_off(a);
    sim.power_on(a, Box::new(Silence)).unwrap();
    // The table is back before the device has run at all.
    assert_eq!(sim.status(a).table_version, version);

    let elected = sim.run_until(SETTLE, |sim| {
        let (a, b) = (sim.status(a), sim.status(b));
        (a.master && follows(&b)) || (b.master && follows(&a))
    });
    assert!(elected, "no master after the restart");
    let master = if sim.status(a).master { a } else { b };
    assert!(sim.status(master).accepted_epoch > Epoch(1));
    let client = sim.device_client(master).unwrap();
    // The rebuild derives the routes from the tables it read.
    sim.run_for(Duration::from_secs(5));
    assert_eq!(routes(&mut sim, &client).len(), 2);
    assert_eq!((table(sim.store(a)).tx, table(sim.store(b)).rx), before);
}

/// 02 section 7.4 row 4a, [ROUTE-29]: the sink of a point-to-point link
/// loses power. The master's only link goes down, and comes up twice while
/// the sink boots (its PHY, then its OS), long before the sink's software
/// registers. The master keeps its authority and epoch, so it does not
/// rebuild: the routes and both flow halves survive the 60 s pending hold
/// of [ROUTE-23], and no transaction runs.
#[test]
fn sink_reboot_on_a_point_to_point_link_keeps_the_routes() {
    let (mut sim, a, b, client, _) = routed_pair(9);
    let epoch = sim.status(a).accepted_epoch;
    let version = sim.status(b).table_version;
    let before = (table(sim.store(a)).tx, table(sim.store(b)).rx);
    let link = |sim: &SimSystem, up: bool| {
        for device in [a, b] {
            sim.net()
                .set_link_up(sim.host(device), tunnel_types::Path::A, up);
        }
    };

    sim.power_off(b);
    link(&sim, false);
    sim.run_for(Duration::from_secs(10));
    link(&sim, true);
    sim.run_for(Duration::from_secs(4));
    link(&sim, false);
    sim.run_for(Duration::from_secs(1));
    link(&sim, true);
    sim.run_for(Duration::from_secs(90));
    sim.power_on(b, Box::new(Silence)).unwrap();
    settle(&mut sim, a, &[b]);
    sim.run_for(Duration::from_secs(5));

    assert_eq!(sim.status(a).accepted_epoch, epoch);
    assert_eq!(routes(&mut sim, &client).len(), 2);
    assert_eq!(sim.status(b).table_version, version);
    assert_eq!((table(sim.store(a)).tx, table(sim.store(b)).rx), before);
}

/// [ROUTE-17], [ROUTE-18], [ROUTE-19]: the master names a backup, then
/// hands the master role to it. The backup claims at T, starts authority
/// with a new epoch, and the old master follows it and registers.
#[test]
fn handover_to_a_named_backup() {
    let mut sim = SimSystem::new(4);
    let a = device(&mut sim, 1, Vec::new());
    let b = device(&mut sim, 2, Vec::new());
    system(&mut sim, &[a, b]);
    let client = sim.device_client(a).unwrap();
    let b_id = id(&sim, b);
    // The master hands its role only to a device whose last status says
    // Locked. A host-class device locks once its delay floor settles (02
    // TIME-54), about 25 s; its next status follows within 1 s.
    assert!(sim.run_until(Duration::from_mins(1), |sim| {
        sim.status(b).clock == Some(ClockState::Locked)
    }));
    sim.run_for(Duration::from_secs(2));

    let name = client.set_roles(RoleChanges {
        backup: Some(BackupChange::Name(b_id)),
        ..RoleChanges::default()
    });
    sim.wait(name, REQUEST).unwrap();
    assert!(sim.run_until(Duration::from_secs(2), |sim| {
        table(sim.store(b)).clock_role.priority1 == 2
    }));

    let handover = client.set_roles(RoleChanges {
        master: Some(b_id),
        ..RoleChanges::default()
    });
    let reply = sim.wait(handover, REQUEST).unwrap();
    assert_ne!(reply.txn, TxnReply::NO_CHANGE.txn);
    assert!(sim.run_until(SETTLE, |sim| {
        sim.status(b).master && !sim.status(a).master && follows(&sim.status(a))
    }));
    let (old, new) = (sim.status(a), sim.status(b));
    assert_eq!(old.grandmaster.map(|g| g.device), Some(b_id));
    assert_eq!(new.accepted_epoch, Epoch(2));
    assert_eq!(old.accepted_epoch, Epoch(2));
    // ROUTE-19: the old master is the backup now.
    assert_eq!(table(sim.store(a)).clock_role.priority1, 2);
}

/// [ROUTE-79], [ROUTE-81], [ROUTE-82] through the control layer
/// (CT-ROUTE-17 b, c, f): `SetRoutePolicy` commits on both devices, which
/// store the policy with their tables; a refused route gets `DENIED` on the
/// wire. After a handover the new master has the same policy, from its
/// rebuild, and refuses the same route.
#[test]
fn route_policy_holds_after_a_handover() {
    let source = endpoint(1, EndpointKind::Source);
    let far = endpoint(2, EndpointKind::Sink);
    let near = endpoint(3, EndpointKind::Sink);
    let mut sim = SimSystem::new(11);
    let a = device(&mut sim, 1, vec![source.clone(), near.clone()]);
    let b = device(&mut sim, 2, vec![far.clone()]);
    system(&mut sim, &[a, b]);
    let b_id = id(&sim, b);
    let client = sim.device_client(a).unwrap();
    wait_for_endpoints(&mut sim, &client, 3);
    route(&mut sim, &client, &add_routes(&source, &far));

    let policy = RoutePolicy::Rules(PolicyRules::from_iter([(
        source.id,
        SinkGrant::Device(b_id),
    )]));
    let pending = client.set_route_policy(policy.clone());
    let reply = sim.wait(pending, REQUEST).unwrap();
    committed(&mut sim, &[a, b], a, reply);
    for device in [a, b] {
        assert_eq!(table(sim.store(device)).route_policy, policy);
    }
    let denied = |sim: &mut SimSystem, client: &Client| {
        let pending = client.route(add_routes(&source, &near));
        match sim.wait(pending, REQUEST) {
            Err(ClientError::Rejected(error)) => error.code.effective() == ErrorCode::Denied,
            other => panic!("not DENIED: {other:?}"),
        }
    };
    assert!(denied(&mut sim, &client));

    // A host-class device locks once its delay floor settles (02
    // TIME-54); the master hands its role only to a locked device.
    assert!(sim.run_until(Duration::from_mins(1), |sim| {
        sim.status(b).clock == Some(ClockState::Locked)
    }));
    sim.run_for(Duration::from_secs(2));
    let handover = client.set_roles(RoleChanges {
        master: Some(b_id),
        ..RoleChanges::default()
    });
    sim.wait(handover, REQUEST).unwrap();
    assert!(sim.run_until(SETTLE, |sim| {
        sim.status(b).master && follows(&sim.status(a))
    }));
    sim.run_for(Duration::from_secs(5));

    let client = sim.device_client(b).unwrap();
    assert_eq!(
        query(&mut sim, &client, QueryKind::RoutePolicy),
        QueryValue::RoutePolicy(policy)
    );
    assert_eq!(routes(&mut sim, &client).len(), 2);
    assert!(denied(&mut sim, &client));
}

/// Three adopted devices; the third one is a sink of the second.
fn three_devices(seed: u64) -> (SimSystem, [DeviceIndex; 3], EndpointDecl, EndpointDecl) {
    let source = endpoint(2, EndpointKind::Source);
    let sink = endpoint(3, EndpointKind::Sink);
    let mut sim = SimSystem::new(seed);
    let a = device(&mut sim, 1, Vec::new());
    let b = device(&mut sim, 2, vec![source.clone()]);
    let c = device(&mut sim, 3, vec![sink.clone()]);
    system(&mut sim, &[a, b, c]);
    (sim, [a, b, c], source, sink)
}

/// 05 section 5.3, [ROUTE-21]: with a backup, master loss makes the backup
/// the master, also when BMCA alone would pick the other device.
#[test]
fn master_loss_with_a_backup() {
    let (mut sim, [a, b, c], _, _) = three_devices(5);
    let client = sim.device_client(a).unwrap();
    // The backup is the device that BMCA would not pick: the higher ID.
    let (backup, other) = if id(&sim, b) > id(&sim, c) {
        (b, c)
    } else {
        (c, b)
    };
    let name = client.set_roles(RoleChanges {
        backup: Some(BackupChange::Name(id(&sim, backup))),
        ..RoleChanges::default()
    });
    sim.wait(name, REQUEST).unwrap();
    assert!(sim.run_until(Duration::from_secs(2), |sim| {
        table(sim.store(backup)).clock_role.priority1 == 2
    }));
    drop(client);

    sim.net()
        .set_link_up(sim.host(a), tunnel_types::Path::A, false);
    assert!(sim.run_until(SETTLE, |sim| {
        sim.status(backup).master && follows(&sim.status(other))
    }));
    assert!(!sim.status(other).master);
    assert_eq!(
        sim.status(other).grandmaster.map(|g| g.device),
        Some(id(&sim, backup))
    );
    assert_eq!(sim.status(backup).accepted_epoch, Epoch(2));
    // ROUTE-21: the new master has priority1 1.
    assert_eq!(table(sim.store(backup)).clock_role.priority1, 1);
}

/// 05 section 5.4, [ROUTE-22]: with no backup, master loss elects the
/// best remaining device by BMCA, and its rebuild keeps the route between
/// the two survivors.
#[test]
fn master_loss_without_a_backup_elects_and_rebuilds() {
    let (mut sim, [a, b, c], source, sink) = three_devices(6);
    let client = sim.device_client(a).unwrap();
    wait_for_endpoints(&mut sim, &client, 2);
    route(&mut sim, &client, &add_routes(&source, &sink));
    assert_eq!(routes(&mut sim, &client).len(), 2);
    drop(client);

    sim.net()
        .set_link_up(sim.host(a), tunnel_types::Path::A, false);
    // BMCA: same class and priority2, so the lower device ID wins.
    let (winner, loser) = if id(&sim, b) < id(&sim, c) {
        (b, c)
    } else {
        (c, b)
    };
    assert!(sim.run_until(SETTLE, |sim| {
        sim.status(winner).master && follows(&sim.status(loser))
    }));
    assert_eq!(sim.status(winner).accepted_epoch, Epoch(2));
    let client = sim.device_client(winner).unwrap();
    sim.run_for(Duration::from_secs(5));
    assert_eq!(routes(&mut sim, &client).len(), 2);
    let QueryValue::System(record) = query(&mut sim, &client, QueryKind::System) else {
        panic!("not a system record");
    };
    assert_eq!(record.master, id(&sim, winner));
    assert_eq!(record.epoch, Epoch(2));
}

/// [TIME-22], [CTL-15], [ROUTE-09]: a device of another system on the same
/// link and PTP domain is a stray master. The devices of the first system
/// never follow it, and it never sees their registrations.
#[test]
fn a_stray_systems_master_is_ignored() {
    let mut sim = SimSystem::new(7);
    let a = device(&mut sim, 1, Vec::new());
    let b = device(&mut sim, 2, Vec::new());
    let stray = device(&mut sim, 3, Vec::new());
    system(&mut sim, &[a, b]);
    let other = sim.create_system(stray, SampleRate::Hz48000).unwrap();
    sim.run_for(Duration::from_secs(10));

    let (master, device, stray) = (sim.status(a), sim.status(b), sim.status(stray));
    assert!(master.master && stray.master);
    assert!(follows(&device));
    assert_eq!(device.grandmaster.map(|g| g.device), Some(master.device));
    assert_eq!(device.accepted_epoch, Epoch(1));
    assert!(matches!(stray.adoption, Adoption::Adopted { system, .. } if system == other));
    assert_ne!(device.adoption, stray.adoption);

    let client = sim.device_client(a).unwrap();
    let QueryValue::Devices(records) = query(&mut sim, &client, QueryKind::Devices) else {
        panic!("not devices");
    };
    assert!(records.iter().all(|r| r.device != stray.device));
}

/// [DISC-34], [DISC-35], [ROUTE-03]: `ReleaseRequest` takes its turn in the
/// master's queue. One transaction removes the flow to the released sink
/// from the master's own table, Release wipes the device's system state,
/// and the master forgets the device.
#[test]
fn release_removes_a_device_and_its_routes() {
    let (mut sim, a, b, client, _) = routed_pair(10);
    let b_id = id(&sim, b);
    sim.wait(client.release(b_id), REQUEST).unwrap();

    assert_eq!(sim.status(b).adoption, Adoption::Unadopted);
    assert!(
        records::load::<records::Membership>(sim.store(b))
            .unwrap()
            .is_none()
    );
    // The sink had no other host: its routes and the flow go.
    assert!(routes(&mut sim, &client).is_empty());
    assert!(sim.run_until(Duration::from_secs(2), |sim| {
        table(sim.store(a)).tx.is_empty()
    }));
    let QueryValue::Devices(records) = query(&mut sim, &client, QueryKind::Devices) else {
        panic!("not devices");
    };
    assert!(records.iter().all(|r| r.device != b_id));
    let again = sim.wait(client.release(b_id), REQUEST);
    assert!(matches!(
        again,
        Err(ClientError::Rejected(error)) if error.code.effective() == ErrorCode::UnknownDevice
    ));
}

/// [NET-23], [NET-24], [ROUTE-69], [ROUTE-71]: a preflight run on a routed
/// pair, with the master of another system on the same PTP domain. PF-2
/// names that master from the PTP driver's foreign Announce events at all
/// times. After 60 s the run passes PF-1, PF-3 and PF-5 to PF-7; PF-4 is
/// not measured. Telemetry lists the master's own Status too.
#[test]
fn preflight_run_measures_the_system() {
    let (mut sim, a, _, client, _) = routed_pair(9);
    let stray = device(&mut sim, 3, Vec::new());
    sim.create_system(stray, SampleRate::Hz48000).unwrap();
    sim.run_for(Duration::from_secs(3));

    let preflight = |sim: &mut SimSystem| match query(sim, &client, QueryKind::Preflight) {
        QueryValue::Preflight(record) => record,
        other => panic!("not a preflight record: {other:?}"),
    };
    let idle = preflight(&mut sim);
    let foreign = idle.results.iter().find(|r| r.check == 2).unwrap();
    assert_eq!(foreign.verdict, PreflightVerdict::Warning);
    assert!(foreign.detail.contains(&id(&sim, stray).to_string()));
    let QueryValue::Telemetry(telemetry) = query(&mut sim, &client, QueryKind::Telemetry) else {
        panic!("not telemetry");
    };
    assert!(telemetry.iter().any(|r| r.device == id(&sim, a)));

    sim.wait(client.run_preflight(None), REQUEST).unwrap();
    let busy = sim.wait(client.run_preflight(None), REQUEST);
    assert!(matches!(
        busy,
        Err(ClientError::Rejected(error)) if error.code.effective() == ErrorCode::Busy
    ));
    sim.run_for(Duration::from_secs(61));
    let done = preflight(&mut sim);
    assert_eq!((done.run, done.state), (1, PreflightState::Done));
    let verdicts: Vec<(u8, PreflightVerdict)> =
        done.results.iter().map(|r| (r.check, r.verdict)).collect();
    assert_eq!(
        verdicts,
        [
            (1, PreflightVerdict::Pass),
            (2, PreflightVerdict::Warning),
            (3, PreflightVerdict::Pass),
            (4, PreflightVerdict::Warning),
            (5, PreflightVerdict::Pass),
            (6, PreflightVerdict::Pass),
            (7, PreflightVerdict::Pass),
        ]
    );
}
