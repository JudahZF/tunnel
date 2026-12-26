//! Master scenarios: a real `Master` with real `DeviceRouting` devices
//! (05 sections 3 to 12). The harness plays the control layer: it carries
//! actions to devices and results back, and sends Status every second.

mod common;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU16;

use common::{addresses, ch, decl, dev, ep, hardware, host, registration};
use tunnel_routing::Now;
use tunnel_routing::device::{CommitReply, DeviceOutput, DeviceRouting};
use tunnel_routing::master::{
    AdoptedDevice, ClientRequest, Master, MasterAction, MasterSetup, QueryValue, Ticket,
};
use tunnel_routing::preflight::ForeignSource;
use tunnel_routing::table::{DeviceContext, empty_table, required_rx_buffer};
use tunnel_types::cbor;
use tunnel_types::{
    BackupChange, Capabilities, ClockRole, ClockState, Destination, DeviceAddresses, DeviceId,
    DeviceState, DeviceTable, EndpointDecl, EndpointId, EndpointKind, Epoch, ErrorBody, ErrorCode,
    FlowId, FlowRx, FlowTx, Generation, GroupId, Instant, LatencyClass, LinkState, MediaTime,
    MulticastRange, PacketTime, PolicyRules, PreflightRecord, PreflightState, PreflightVerdict,
    ProtectGroup, ProtectGroups, ProtectRef, ProtectState, QueryKind, RoleChanges, RouteOp,
    RouteOpKind, RoutePolicy, RouteRange, RxMap, RxMore, RxStats, SampleRate, Side, SinkGrant,
    Stage, Status, SystemId, TableVersion, TxnId, TxnReply,
};

const M: u8 = 1;
const D: u8 = 2;
const E: u8 = 3;
const PREFLIGHT: u8 = 0xff;

/// One emulated device.
#[expect(clippy::struct_excessive_bools, reason = "one switch per fault")]
struct Node {
    device: DeviceRouting,
    capabilities: Capabilities,
    addresses: DeviceAddresses,
    endpoints: Vec<EndpointDecl>,
    config_version: u32,
    clock_state: ClockState,
    /// Status key 3.
    offset_ns: i32,
    /// Sends no Status and answers nothing.
    silent: bool,
    /// Rejects every Stage with this code.
    reject: Option<ErrorCode>,
    /// Every Commit to it fails, as when all its Commit datagrams are lost.
    fail_commits: bool,
    /// Every `ReadEndpoints` of it fails.
    fail_endpoint_reads: bool,
    /// Holds its Stage in `deferred` instead of answering it.
    hold_stage: bool,
    /// Status key 7 ([AB-34]).
    protection: Vec<ProtectState>,
}

struct Sim {
    master: Master,
    nodes: BTreeMap<DeviceId, Node>,
    now: Now,
    millis: u64,
    replies: Vec<(Ticket, Result<TxnReply, ErrorBody>)>,
    epochs: Vec<Epoch>,
    stages: Vec<(DeviceId, TxnId)>,
    commits: Vec<(DeviceId, TxnId, MediaTime)>,
    next_ticket: u64,
    /// Holds reads in `deferred` instead of answering them.
    defer_reads: bool,
    deferred: Vec<MasterAction>,
    adoptions: Vec<Ticket>,
    releases: Vec<(Ticket, DeviceId)>,
    /// `ProtectSwitch` commands in order: device, group, side, time (ms).
    switches: Vec<(DeviceId, GroupId, Side, u64)>,
}

fn node(
    capabilities: Capabilities,
    ip: [u8; 4],
    endpoints: Vec<EndpointDecl>,
    table: DeviceTable,
) -> Node {
    Node {
        device: DeviceRouting::new(table, Epoch(1), 65_536),
        capabilities,
        addresses: addresses(ip),
        endpoints,
        config_version: 1,
        clock_state: ClockState::Locked,
        offset_ns: 0,
        silent: false,
        reject: None,
        fail_commits: false,
        fail_endpoint_reads: false,
        hold_stage: false,
        protection: Vec::new(),
    }
}

fn now_at(millis: u64) -> Now {
    Now {
        mono: Instant::from_nanos(millis * 1_000_000),
        media: MediaTime(millis * 96),
    }
}

impl Sim {
    /// Master M (hardware class) with a 16-channel source 0x11 and sink
    /// 0x12, and the preflight endpoint 0xff.
    fn new() -> Self {
        let endpoints = vec![
            decl(ep(0x11), EndpointKind::Source, 16),
            decl(ep(0x12), EndpointKind::Sink, 16),
        ];
        let own = node(
            hardware(),
            [10, 0, 0, 1],
            endpoints.clone(),
            empty_table(SampleRate::Hz96000, true),
        );
        let setup = MasterSetup {
            own: dev(M),
            system: SystemId([7; 16]),
            rate: SampleRate::Hz96000,
            ptp_domain: 84,
            epoch: Epoch(1),
            stored_epoch: Epoch(1),
            registration: registration(hardware(), own.addresses, 2, own.device.table().version),
            endpoints,
            table: own.device.table().clone(),
            preflight_endpoint: ep(PREFLIGHT),
        };
        let mut own = own;
        own.endpoints
            .push(tunnel_routing::preflight::endpoint(ep(PREFLIGHT)));
        let mut sim = Self {
            master: Master::new(setup, now_at(0)),
            nodes: BTreeMap::from([(dev(M), own)]),
            now: now_at(0),
            millis: 0,
            replies: Vec::new(),
            epochs: Vec::new(),
            stages: Vec::new(),
            commits: Vec::new(),
            next_ticket: 0,
            defer_reads: false,
            deferred: Vec::new(),
            adoptions: Vec::new(),
            releases: Vec::new(),
            switches: Vec::new(),
        };
        sim.run();
        sim
    }

    fn add(&mut self, n: u8, node: Node) {
        self.nodes.insert(dev(n), node);
    }

    /// M starts authority again with `epoch` and its current table, as
    /// after a power cycle ([ROUTE-15]).
    fn restart_master(&mut self, epoch: Epoch) {
        let own = &self.nodes[&dev(M)];
        let setup = MasterSetup {
            own: dev(M),
            system: SystemId([7; 16]),
            rate: SampleRate::Hz96000,
            ptp_domain: 84,
            epoch,
            stored_epoch: epoch,
            registration: registration(
                own.capabilities.clone(),
                own.addresses,
                2,
                own.device.table().version,
            ),
            endpoints: own
                .endpoints
                .iter()
                .filter(|e| e.id != ep(PREFLIGHT))
                .cloned()
                .collect(),
            table: own.device.table().clone(),
            preflight_endpoint: ep(PREFLIGHT),
        };
        self.master = Master::new(setup, self.now);
        self.run();
    }

    fn register_with_epoch(&mut self, n: u8, epoch: Epoch) -> Result<(), ErrorBody> {
        let node = &self.nodes[&dev(n)];
        let mut body = registration(
            node.capabilities.clone(),
            node.addresses,
            0,
            node.device.table().version,
        );
        body.config_version = node.config_version;
        let result = self.master.on_register(self.now, dev(n), epoch, body);
        self.run();
        result
    }

    fn register(&mut self, n: u8) {
        let epoch = self.master.epoch();
        self.register_with_epoch(n, epoch).unwrap();
    }

    fn submit(&mut self, request: ClientRequest) -> Result<Ticket, ErrorBody> {
        self.next_ticket += 1;
        let ticket = Ticket(self.next_ticket);
        self.master.submit(self.now, ticket, request)?;
        self.run();
        Ok(ticket)
    }

    fn reply(&self, ticket: Ticket) -> Option<Result<TxnReply, ErrorBody>> {
        self.replies
            .iter()
            .find(|(t, _)| *t == ticket)
            .map(|(_, r)| r.clone())
    }

    /// Carries every master action to its device and the results back.
    fn run(&mut self) {
        let now = self.now;
        while let Some(action) = self.master.poll_action() {
            match action {
                MasterAction::ReadEndpoints(_) | MasterAction::ReadTable(_) if self.defer_reads => {
                    self.deferred.push(action);
                }
                MasterAction::ReadEndpoints(d) => {
                    let node = &self.nodes[&d];
                    if node.silent || node.fail_endpoint_reads {
                        self.master.on_read_failed(
                            now,
                            d,
                            tunnel_routing::master::ReadKind::Endpoints,
                        );
                    } else {
                        let list = node
                            .endpoints
                            .iter()
                            .filter(|e| e.id != ep(PREFLIGHT))
                            .cloned()
                            .collect();
                        self.master.on_endpoints(now, d, list);
                    }
                }
                MasterAction::ReadTable(d) => {
                    let table = self.nodes[&d].device.table().clone();
                    self.master.on_table(now, d, table);
                }
                MasterAction::Stage {
                    device,
                    txn,
                    changes,
                } => self.stage(device, txn, changes),
                MasterAction::Commit { device, txn, at } => {
                    self.commits.push((device, txn, at));
                    if self.nodes[&device].fail_commits {
                        self.master.on_commit_failed(now, device, txn);
                        continue;
                    }
                    match self
                        .nodes
                        .get_mut(&device)
                        .unwrap()
                        .device
                        .on_commit(now, txn, at)
                    {
                        CommitReply::Ack { .. } => self.master.on_commit_ack(now, device, txn),
                        CommitReply::Wait => {}
                        CommitReply::UnknownTxn => self.master.on_commit_failed(now, device, txn),
                    }
                }
                MasterAction::Cancel { device, txn } => {
                    self.nodes.get_mut(&device).unwrap().device.on_cancel(txn);
                    self.master.on_cancel_done(now, device, txn);
                }
                MasterAction::Reply { ticket, result } => self.replies.push((ticket, result)),
                MasterAction::StoreEpoch(epoch) => self.epochs.push(epoch),
                MasterAction::Adopt { ticket, .. } => self.adoptions.push(ticket),
                MasterAction::Release { ticket, device } => self.releases.push((ticket, device)),
                MasterAction::ProtectSwitch {
                    device,
                    group,
                    side,
                } => self.switches.push((device, group, side, self.millis)),
            }
        }
    }

    /// Carries a Stage to its device and the result back.
    fn stage(&mut self, device: DeviceId, txn: TxnId, changes: tunnel_types::StageChanges) {
        let now = self.now;
        if self.nodes[&device].hold_stage {
            self.deferred.push(MasterAction::Stage {
                device,
                txn,
                changes,
            });
            return;
        }
        self.stages.push((device, txn));
        let epoch = self.master.epoch();
        let node = self.nodes.get_mut(&device).unwrap();
        if node.silent {
            return;
        }
        if let Some(code) = node.reject {
            self.master.on_stage_failed(now, device, txn, Some(code));
            return;
        }
        let bytes = cbor::encode(&changes);
        let chunk = Stage {
            txn,
            total: u32::try_from(bytes.len()).unwrap(),
            offset: 0,
            data: bytes,
        };
        let capabilities = node.capabilities.clone();
        let endpoints = node.endpoints.clone();
        let ctx = DeviceContext {
            capabilities: &capabilities,
            has_path_b: false,
            endpoints: &endpoints,
            rx_buffer_samples: required_rx_buffer(SampleRate::Hz96000),
            max_table_bytes: 65_536,
        };
        match node.device.on_stage(now, epoch, &chunk, &ctx, |_| Ok(())) {
            Ok(_) => self.master.on_stage_ack(now, device, txn),
            Err(code) => self.master.on_stage_failed(now, device, txn, Some(code)),
        }
    }

    /// Moves time on in 50 ms steps. Devices send Status every second
    /// ([ROUTE-61]).
    fn advance(&mut self, millis: u64) {
        for _ in 0..millis / 50 {
            self.millis += 50;
            self.now = now_at(self.millis);
            let now = self.now;
            if self.millis.is_multiple_of(1_000) {
                let senders: Vec<DeviceId> = self
                    .nodes
                    .iter()
                    .filter(|(d, n)| **d != dev(M) && !n.silent)
                    .map(|(d, _)| *d)
                    .collect();
                for d in senders {
                    let status = self.status_of(d);
                    let epoch = self.master.epoch();
                    // After a handover the old master answers NOT_MASTER
                    // ([ROUTE-20]).
                    let Ok(registered) = self.master.on_status(now, d, epoch, status) else {
                        continue;
                    };
                    self.run();
                    if !registered {
                        self.register(d.0[7]);
                    }
                }
            }
            self.master.poll(now);
            for (d, node) in &mut self.nodes {
                node.device.poll(now);
                while let Some(output) = node.device.poll_output() {
                    if let DeviceOutput::CommitAck { txn, .. } = output {
                        self.master.on_commit_ack(now, *d, txn);
                    }
                }
            }
            self.run();
        }
    }

    /// The Status of device `d` now ([ROUTE-62]): every RX half delivers
    /// each slot with a 100 µs margin, and key 7 is the node's protected
    /// state.
    fn status_of(&self, d: DeviceId) -> Status {
        let node = &self.nodes[&d];
        let table = node.device.table();
        // Every RX half delivers each slot with a 100 µs margin
        // and the system's media DSCP.
        let rx_stats = table
            .rx
            .iter()
            .map(|rx| RxStats {
                flow: rx.id,
                received: 1_000,
                late: 0,
                lost: 0,
                duplicate: 0,
                margin_us: Some(100),
                more: Some(RxMore {
                    copies_a: None,
                    copies_b: None,
                    dscp: Some(table.system_config.dscp_media),
                }),
            })
            .collect();
        Status {
            config_version: node.config_version,
            table_version: table.version,
            clock_state: node.clock_state,
            offset_ns: node.offset_ns,
            rx_stats,
            links: LinkState { a: true, b: None },
            counters: None,
            protection: node.protection.clone(),
        }
    }

    fn table(&self, n: u8) -> &DeviceTable {
        self.nodes[&dev(n)].device.table()
    }
}

fn route(
    source: EndpointId,
    source_first: u16,
    sink: EndpointId,
    sink_first: u16,
    count: u16,
) -> ClientRequest {
    ClientRequest::Route(vec![RouteOp {
        kind: RouteOpKind::Add,
        range: RouteRange {
            source,
            source_first,
            sink,
            sink_first,
            count: NonZeroU16::new(count).unwrap(),
        },
    }])
}

fn flow(id: u32) -> FlowId {
    FlowId::new(id).unwrap()
}

/// M and device D (hardware, sink 0x21 with 16 channels) after the rebuild
/// and the endpoint activation transaction.
fn running() -> Sim {
    let mut sim = Sim::new();
    sim.add(
        D,
        node(
            hardware(),
            [10, 0, 0, 2],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(D);
    sim.advance(2_500);
    sim
}

/// [ROUTE-22], [ROUTE-24], [ROUTE-56], [ROUTE-35], [ROUTE-48], [ROUTE-49],
/// [ROUTE-33] and CT-ROUTE-01 from the master side.
#[test]
fn rebuild_then_route_request() {
    let mut sim = Sim::new();
    sim.add(
        D,
        node(
            hardware(),
            [10, 0, 0, 2],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(D);
    assert_eq!(
        sim.submit(route(ep(0x11), 0, ep(0x21), 0, 4)),
        Err(ErrorBody::from(ErrorCode::Busy))
    );
    assert!(sim.master.is_rebuilding());

    // The window ends at 2 s. The tables hold no flows, so the rebuild
    // needs no transaction; the endpoint activation runs one.
    sim.advance(2_000);
    assert!(!sim.master.is_rebuilding());
    assert_eq!(sim.stages, [(dev(M), TxnId(1)), (dev(D), TxnId(1))]);
    // T = ceil24(now + 150 ms) with every device hardware class.
    assert_eq!(sim.commits[0].2, MediaTime(2_000 * 96 + 14_400));
    sim.advance(200);
    assert_eq!(sim.table(D).active_endpoints, [ep(0x21)]);
    assert_eq!(sim.master.table_copy(dev(D)).unwrap().version.txn, TxnId(1));

    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 4)).unwrap();
    let outcome = sim.reply(ticket).unwrap().unwrap();
    assert_eq!(outcome.txn, TxnId(2));
    assert!(outcome.at.is_commit_aligned());
    assert_eq!(outcome.budget, None);
    sim.advance(200);
    let rx = &sim.table(D).rx[0];
    assert_eq!(
        (rx.channel_count, rx.packet_time, rx.declared_latency),
        (4, PacketTime::N3, 16)
    );
    assert_eq!(sim.table(M).tx[0].id, rx.id);

    let QueryValue::Flows(flows) = sim.master.query(sim.now, QueryKind::Flows, None).unwrap()
    else {
        panic!();
    };
    assert_eq!(
        (flows.len(), flows[0].latency_class),
        (1, LatencyClass::Hardware)
    );
    let QueryValue::Routes(routes) = sim
        .master
        .query(sim.now, QueryKind::Routes, Some(dev(D)))
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(routes.len(), 4);
}

/// [ROUTE-35] step 1, step 4 and [ROUTE-60]: reference errors change
/// nothing; a request with no effect gets `TxnReply` {0, 0}.
#[test]
fn route_request_checks() {
    let mut sim = running();
    let cases = [
        (
            route(ep(0x99), 0, ep(0x21), 0, 1),
            ErrorCode::UnknownEndpoint,
        ),
        (
            route(ep(PREFLIGHT), 0, ep(0x21), 0, 1),
            ErrorCode::UnknownEndpoint,
        ),
        (route(ep(0x21), 0, ep(0x12), 0, 1), ErrorCode::BadReference),
        (route(ep(0x11), 10, ep(0x21), 0, 7), ErrorCode::BadReference),
    ];
    for (request, code) in cases {
        let ticket = sim.submit(request).unwrap();
        assert_eq!(sim.reply(ticket), Some(Err(ErrorBody::from(code))));
    }
    let ticket = sim
        .submit(ClientRequest::Route(vec![RouteOp {
            kind: RouteOpKind::Remove,
            range: RouteRange {
                source: ep(0x11),
                source_first: 0,
                sink: ep(0x21),
                sink_first: 0,
                count: NonZeroU16::MIN,
            },
        }]))
        .unwrap();
    assert_eq!(sim.reply(ticket), Some(Ok(TxnReply::NO_CHANGE)));
}

/// [ROUTE-03]: one request at a time, at least 16 queued, then `BUSY`.
/// [ROUTE-48]: a device error cancels the transaction and the client gets
/// the device's code with the device in key 2 ([CTL-38]); a silent device
/// gives `TIMEOUT` after the 2 s stage timer.
#[test]
fn queue_cancel_and_timeout() {
    let mut sim = running();
    sim.nodes.get_mut(&dev(D)).unwrap().reject = Some(ErrorCode::Limit);
    let first = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)).unwrap();
    assert_eq!(
        sim.reply(first),
        Some(Err(ErrorBody {
            device: Some(dev(D)),
            ..ErrorBody::from(ErrorCode::Limit)
        }))
    );
    assert!(sim.table(M).tx.is_empty());

    let node = sim.nodes.get_mut(&dev(D)).unwrap();
    node.reject = None;
    node.silent = true;
    let held = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)).unwrap();
    for _ in 0..16 {
        sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)).unwrap();
    }
    assert_eq!(
        sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)),
        Err(ErrorBody::from(ErrorCode::Busy))
    );
    sim.advance(2_000);
    assert_eq!(
        sim.reply(held),
        Some(Err(ErrorBody {
            device: Some(dev(D)),
            ..ErrorBody::from(ErrorCode::Timeout)
        }))
    );
}

/// [ROUTE-65], [ROUTE-48], [ROUTE-28] (CT-ROUTE-12, CT-ROUTE-14): a device
/// with no Status for 3 s is lost and gets no Stage; the master updates
/// its copy and marks it unsynced. When it registers again with its old
/// table, the reconcile brings it up to date.
#[test]
fn lost_device_is_reconciled() {
    let mut sim = running();
    sim.nodes.get_mut(&dev(D)).unwrap().silent = true;
    sim.advance(3_000);
    assert!(!sim.master.is_online(dev(D)));

    let stages = sim.stages.len();
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    assert!(sim.stages[stages..].iter().all(|(d, _)| *d == dev(M)));
    assert!(sim.master.is_unsynced(dev(D)));
    assert_eq!(sim.master.table_copy(dev(D)).unwrap().rx.len(), 1);
    assert!(sim.table(D).rx.is_empty());

    sim.nodes.get_mut(&dev(D)).unwrap().silent = false;
    sim.register(D);
    sim.advance(500);
    assert_eq!(sim.table(D).rx.len(), 1);
    assert!(!sim.master.is_unsynced(dev(D)));
    assert_eq!(
        sim.master.table_copy(dev(D)).unwrap().version,
        sim.table(D).version
    );
}

/// [ROUTE-17] to [ROUTE-20], [ROUTE-07]: backup naming, then a handover;
/// after it the old master answers `NOT_MASTER` with the target's control
/// address.
#[test]
fn backup_and_handover() {
    let mut sim = running();
    let mut not_capable = hardware();
    not_capable.master_capable = false;
    sim.add(
        E,
        node(
            not_capable,
            [10, 0, 0, 3],
            vec![],
            empty_table(SampleRate::Hz96000, false),
        ),
    );
    sim.register(E);
    sim.advance(1_000);

    let roles = |master, backup| {
        ClientRequest::SetRoles(RoleChanges {
            master,
            backup,
            priority2: None,
        })
    };
    let ticket = sim
        .submit(roles(None, Some(BackupChange::Name(dev(E)))))
        .unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody {
            device: Some(dev(E)),
            ..ErrorBody::from(ErrorCode::Capability)
        }))
    );
    let ticket = sim
        .submit(roles(None, Some(BackupChange::Name(dev(D)))))
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(
        sim.table(D).clock_role.priority1,
        ClockRole::PRIORITY1_BACKUP
    );
    let QueryValue::System(system) = sim.master.query(sim.now, QueryKind::System, None).unwrap()
    else {
        panic!();
    };
    assert_eq!(system.backup, Some(dev(D)));

    // ROUTE-18: an unregistered target, then the master itself.
    let ticket = sim.submit(roles(Some(dev(9)), None)).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::caused_by(ErrorCode::UnknownDevice, dev(9))))
    );
    let ticket = sim.submit(roles(Some(dev(M)), None)).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::caused_by(ErrorCode::BadState, dev(M))))
    );

    sim.nodes.get_mut(&dev(D)).unwrap().clock_state = ClockState::Acquiring;
    sim.advance(1_000);
    let ticket = sim.submit(roles(Some(dev(D)), None)).unwrap();
    assert_eq!(
        sim.reply(ticket).unwrap().unwrap_err().code.effective(),
        ErrorCode::BadState
    );

    sim.nodes.get_mut(&dev(D)).unwrap().clock_state = ClockState::Locked;
    sim.advance(1_000);
    let ticket = sim.submit(roles(Some(dev(D)), None)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(
        sim.table(D).clock_role.priority1,
        ClockRole::PRIORITY1_MASTER
    );
    assert_eq!(
        sim.table(M).clock_role.priority1,
        ClockRole::PRIORITY1_BACKUP
    );
    let not_master = ErrorBody {
        master: Some(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5141)),
        ..ErrorBody::from(ErrorCode::NotMaster)
    };
    assert_eq!(
        sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)),
        Err(not_master.clone())
    );
    assert_eq!(
        sim.master.query(sim.now, QueryKind::Routes, None),
        Err(not_master)
    );
}

/// [ROUTE-19], [ROUTE-20]: a committed handover holds only while the
/// target can take the role. When the Commit to the target fails, or the
/// master still has authority 2.5 s after T, the master answers requests
/// again and takes the role back: its own priority1 goes back to 1 and the
/// target's to 128.
#[test]
fn a_handover_that_does_not_happen_is_taken_back() {
    let mut sim = running();
    let handover = ClientRequest::SetRoles(RoleChanges {
        master: Some(dev(D)),
        backup: None,
        priority2: None,
    });
    let not_master = ErrorBody {
        master: Some(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5141)),
        ..ErrorBody::from(ErrorCode::NotMaster)
    };
    let roles = |sim: &Sim| {
        (
            sim.table(M).clock_role.priority1,
            sim.table(D).clock_role.priority1,
        )
    };
    let back = (
        ClockRole::PRIORITY1_MASTER,
        ClockRole::PRIORITY1_MASTER_CAPABLE,
    );

    // Every Commit datagram to the target is lost.
    sim.nodes.get_mut(&dev(D)).unwrap().fail_commits = true;
    let ticket = sim.submit(handover.clone()).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.nodes.get_mut(&dev(D)).unwrap().fail_commits = false;
    sim.advance(1_000);
    assert_eq!(roles(&sim), back);
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(500);

    // The target commits, but never claims (it reboots before T).
    let ticket = sim.submit(handover).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(500);
    assert_eq!(roles(&sim).1, ClockRole::PRIORITY1_MASTER);
    assert_eq!(
        sim.submit(route(ep(0x11), 1, ep(0x21), 1, 1)),
        Err(not_master)
    );
    sim.advance(3_000);
    assert_eq!(roles(&sim), back);
    let ticket = sim.submit(route(ep(0x11), 1, ep(0x21), 1, 1)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
}

/// [ROUTE-57], [ROUTE-55]: a new master that cannot read a device's
/// endpoint list keeps that device's routes, because an unknown list is not
/// a withdrawal. It reads the list again at a later Status.
#[test]
fn routes_stay_while_an_endpoint_list_is_unknown() {
    let mut sim = running();
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(500);

    sim.restart_master(Epoch(2));
    sim.nodes.get_mut(&dev(D)).unwrap().fail_endpoint_reads = true;
    sim.register(D);
    sim.advance(5_000);
    assert!(!sim.master.is_rebuilding());
    assert_eq!(sim.master.routes().len(), 2);
    assert_eq!(sim.table(D).rx.len(), 1);

    sim.nodes.get_mut(&dev(D)).unwrap().fail_endpoint_reads = false;
    sim.advance(1_000);
    assert_eq!(sim.master.resolve(ep(0x21)).unwrap().host, dev(D));
    assert_eq!(sim.master.routes().len(), 2);
}

/// [ROUTE-48]: only the reconcile of a device that failed an internal
/// transaction pairs all copies again. D missed a route commit while lost;
/// then the removal of preflight test flows fails on E. D's reconcile still
/// pushes the master's copy, so the route stays.
#[test]
fn a_failed_internal_transaction_repairs_only_its_device() {
    let mut sim = running();
    sim.add(
        E,
        node(
            hardware(),
            [10, 0, 0, 3],
            vec![],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(E);
    sim.advance(1_000);

    sim.nodes.get_mut(&dev(D)).unwrap().silent = true;
    sim.advance(3_000);
    assert!(!sim.master.is_online(dev(D)));
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    assert!(sim.master.is_unsynced(dev(D)));
    assert!(sim.table(D).rx.is_empty());
    sim.advance(500);

    let ticket = sim
        .submit(ClientRequest::RunPreflight(Some(vec![dev(E)])))
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(8_000);
    sim.nodes.get_mut(&dev(E)).unwrap().silent = true;
    sim.advance(4_000);
    assert!(sim.master.is_unsynced(dev(E)));

    sim.nodes.get_mut(&dev(D)).unwrap().silent = false;
    sim.advance(2_000);
    assert_eq!(sim.table(D).rx.len(), 1);
    assert!(!sim.master.is_unsynced(dev(D)));
    assert_eq!(sim.master.routes().len(), 2);
}

/// [NET-24] (PF-2): forged Announce sources cannot grow the master's
/// state. It keeps 32 sources, counts the rest, and forgets both after
/// 60 s.
#[test]
fn foreign_announce_sources_are_bounded() {
    let mut sim = running();
    for n in 0_u64..1_000 {
        let source = ForeignSource {
            clock: DeviceId(n.to_be_bytes()),
            address: Ipv4Addr::new(10, 0, 0, 9),
        };
        sim.master.on_foreign_announce(sim.now, source);
    }
    let record = preflight(&sim);
    assert_eq!(record.results[0].verdict, PreflightVerdict::Warning);
    assert!(
        record.results[0]
            .detail
            .starts_with("more than 32 foreign Announce sources (968 Announce"),
        "{}",
        record.results[0].detail
    );
    sim.advance(61_000);
    assert_eq!(preflight(&sim).results[0].verdict, PreflightVerdict::Pass);
}

/// [ROUTE-12] (CT-ROUTE-13 (c)): a Register with an epoch above E moves the
/// master to max(e, `E_s`) + 1 and restarts the rebuild.
#[test]
fn higher_epoch_restarts_rebuild() {
    let mut sim = running();
    sim.add(
        E,
        node(
            host(),
            [10, 0, 0, 3],
            vec![],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register_with_epoch(E, Epoch(7)).unwrap();
    assert_eq!(sim.epochs, [Epoch(8)]);
    assert_eq!(sim.master.epoch(), Epoch(8));
    assert!(sim.master.is_rebuilding());
    assert_eq!(
        sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)),
        Err(ErrorBody::from(ErrorCode::Busy))
    );
    sim.advance(2_500);
    assert!(!sim.master.is_rebuilding());
}

/// [ROUTE-67] (CT-ROUTE-15 (c)) and [NET-21]: bad latencies and ranges get
/// `BAD_REFERENCE`; a valid config goes to every device with the flow
/// diff. A hardware-class latency of 6 samples does not cover the budget,
/// so `TxnReply` key 2 reports it.
#[test]
fn system_config_and_budget() {
    let mut sim = running();
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 16)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);

    let mut config = *sim.master.config();
    config.latency_hardware = 5;
    let ticket = sim.submit(ClientRequest::SetSystemConfig(config)).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::from(ErrorCode::BadReference)))
    );
    config.latency_hardware = 6;
    config.multicast_range = MulticastRange {
        base: Ipv4Addr::new(224, 0, 0, 0),
        prefix: 24,
    };
    let ticket = sim.submit(ClientRequest::SetSystemConfig(config)).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::from(ErrorCode::BadReference)))
    );

    config.multicast_range = sim.master.config().multicast_range;
    let ticket = sim.submit(ClientRequest::SetSystemConfig(config)).unwrap();
    let outcome = sim.reply(ticket).unwrap().unwrap();
    // 16 channels at N = 3: w = 230 bytes, h = 3, no transparent clocks:
    // B_µs = 31.25 + 1.84 + 3 × 16.976 + 2 + 10 + 5 = 101.018 → 10 samples.
    assert_eq!(outcome.budget, Some(10));
    sim.advance(200);
    for n in [M, D] {
        assert_eq!(sim.table(n).system_config, config);
    }
    assert_eq!(sim.table(D).rx[0].declared_latency, 6);
}

/// [ROUTE-58] (CT-ROUTE-06): `SetActive` moves a source to another host in
/// one transaction; the routes stay bound to the endpoint. A host with a
/// different channel count gets `ENDPOINT_MISMATCH`.
#[test]
fn set_active_relocates() {
    let mut sim = running();
    let shared = decl(ep(0x31), EndpointKind::Source, 8);
    sim.nodes
        .get_mut(&dev(D))
        .unwrap()
        .endpoints
        .push(shared.clone());
    sim.nodes.get_mut(&dev(D)).unwrap().config_version = 2;
    sim.add(
        E,
        node(
            hardware(),
            [10, 0, 0, 3],
            vec![shared],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.add(
        5,
        node(
            hardware(),
            [10, 0, 0, 5],
            vec![decl(ep(0x31), EndpointKind::Source, 4)],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(D);
    sim.register(E);
    sim.register(5);
    sim.advance(1_000);
    assert_eq!(sim.table(D).active_endpoints, [ep(0x21), ep(0x31)]);

    let ticket = sim.submit(route(ep(0x31), 0, ep(0x12), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(sim.table(D).tx.len(), 1);

    let ticket = sim
        .submit(ClientRequest::SetActive {
            endpoint: ep(0x31),
            device: dev(5),
        })
        .unwrap();
    assert_eq!(
        sim.reply(ticket).unwrap().unwrap_err().code.effective(),
        ErrorCode::EndpointMismatch
    );

    let ticket = sim
        .submit(ClientRequest::SetActive {
            endpoint: ep(0x31),
            device: dev(E),
        })
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert!(sim.table(D).tx.is_empty());
    assert_eq!(sim.table(D).active_endpoints, [ep(0x21)]);
    assert_eq!(sim.table(E).tx[0].channels[0], ch(ep(0x31), 0));
    assert_eq!(sim.master.resolve(ep(0x31)).unwrap().host, dev(E));
    assert_eq!(sim.master.routes().len(), 2);
}

/// [ROUTE-57] (CT-ROUTE-16): when the active host withdraws an endpoint,
/// the master removes its routes and does not move it to another device
/// that declares it.
#[test]
fn withdrawal_removes_routes() {
    let mut sim = running();
    sim.add(
        4,
        node(
            hardware(),
            [10, 0, 0, 4],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(4);
    sim.advance(1_000);
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(sim.table(D).rx.len(), 1);

    let node = sim.nodes.get_mut(&dev(D)).unwrap();
    node.endpoints.clear();
    node.config_version = 2;
    sim.advance(1_000);
    sim.advance(500);
    assert!(sim.master.routes().is_empty());
    assert!(sim.table(D).rx.is_empty());
    assert!(sim.table(4).active_endpoints.is_empty());
    assert_eq!(
        sim.master.resolve(ep(0x21)),
        Err(ErrorBody::from(ErrorCode::UnknownEndpoint))
    );

    // ROUTE-58: a client moves it. The old host no longer declares it, so
    // there is no ENDPOINT_MISMATCH check, and it still gets
    // `[4, e, false]`.
    let ticket = sim
        .submit(ClientRequest::SetActive {
            endpoint: ep(0x21),
            device: dev(4),
        })
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert!(sim.table(D).active_endpoints.is_empty());
    assert_eq!(sim.table(4).active_endpoints, [ep(0x21)]);
}

/// [ROUTE-22] to [ROUTE-27] (CT-ROUTE-10): the rebuild removes an orphan
/// half in one transaction and allocates above the highest flow ID read; a
/// pending half stays, loses a sink that a client routes, and goes 60 s
/// after the window.
#[test]
fn rebuild_orphans_and_pending_halves() {
    let mut sim = Sim::new();
    let half = |id: u32, sender: u8, sink: u16| FlowRx {
        id: flow(id),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channel_count: 2,
        map: vec![RxMap {
            position: 0,
            sink: ch(ep(0x21), sink),
        }],
        declared_latency: 16,
        sender: dev(sender),
        group_a: None,
        group_b: None,
        protect: None,
    };
    let mut table = empty_table(SampleRate::Hz96000, true);
    table.active_endpoints = vec![ep(0x21)];
    table.rx = vec![half(40, M, 0), half(41, 9, 1)];
    sim.add(
        D,
        node(
            hardware(),
            [10, 0, 0, 2],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            table,
        ),
    );
    sim.register(D);
    sim.advance(2_500);
    assert_eq!(
        sim.table(D)
            .rx
            .iter()
            .map(|r| r.id.get())
            .collect::<Vec<_>>(),
        [41],
        "the orphan from M is gone, the pending half from device 9 stays"
    );

    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 1, 1)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    let rx = &sim.table(D).rx;
    assert_eq!(rx[0].id, flow(41));
    assert!(rx[0].map.is_empty());
    assert_eq!(rx[1].id, flow(42));

    sim.advance(60_000);
    assert_eq!(
        sim.table(D)
            .rx
            .iter()
            .map(|r| r.id.get())
            .collect::<Vec<_>>(),
        [42]
    );
}

/// [ROUTE-23]: a reconcile that makes a half or a destination pending
/// starts its own 60 s cleanup. The cleanup removes the pending half and
/// puts the paired TX half without its pending destination.
#[test]
fn pending_after_reconcile_is_cleaned_up_later() {
    let mut sim = Sim::new();
    let rx_half = |id: u32, sender: u8, sink: EndpointId| FlowRx {
        id: flow(id),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channel_count: 1,
        map: vec![RxMap {
            position: 0,
            sink: ch(sink, 0),
        }],
        declared_latency: 16,
        sender: dev(sender),
        group_a: None,
        group_b: None,
        protect: None,
    };
    let mut d_table = empty_table(SampleRate::Hz96000, true);
    d_table.active_endpoints = vec![ep(0x21)];
    d_table.rx = vec![rx_half(51, E, ep(0x21))];
    sim.add(
        D,
        node(
            hardware(),
            [10, 0, 0, 2],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            d_table,
        ),
    );
    sim.register(D);
    sim.advance(5_000);

    // E: flow 51 to D and to an address that no device registered, and an
    // RX half from device 9, which has not registered.
    let unknown = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 9), 5140);
    let d_media = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5140);
    let mut e_table = empty_table(SampleRate::Hz96000, true);
    e_table.active_endpoints = vec![ep(0x41), ep(0x42)];
    e_table.tx = vec![FlowTx {
        id: flow(51),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channels: vec![ch(ep(0x41), 0)],
        destinations: [d_media, unknown]
            .map(|a| Destination { a, b: None })
            .to_vec(),
        ab: false,
        protected: false,
    }];
    e_table.rx = vec![rx_half(52, 9, ep(0x42))];
    sim.add(
        E,
        node(
            hardware(),
            [10, 0, 0, 3],
            vec![
                decl(ep(0x41), EndpointKind::Source, 4),
                decl(ep(0x42), EndpointKind::Sink, 4),
            ],
            e_table,
        ),
    );
    sim.register(E);
    let e_flows = |sim: &Sim| {
        let table = sim.table(E);
        let destinations: Vec<SocketAddrV4> = table
            .tx
            .iter()
            .flat_map(|t| &t.destinations)
            .map(|d| d.a)
            .collect();
        let rx: Vec<u32> = table.rx.iter().map(|r| r.id.get()).collect();
        (destinations, rx)
    };

    // The rebuild's cleanup time (62 s) is not theirs: they became pending
    // at 5 s.
    sim.advance(57_500);
    assert_eq!(e_flows(&sim), (vec![d_media, unknown], vec![52]));
    sim.advance(3_000);
    assert_eq!(e_flows(&sim), (vec![d_media], vec![]));
    assert_eq!(sim.table(D).rx[0].id, flow(51));
}

/// [ROUTE-23]: while the cleanup transaction stages, the master's next
/// deadline is its stage timer, not the cleanup time that has passed, so a
/// caller that sleeps until the deadline does not spin.
#[test]
fn a_running_cleanup_is_not_due_again() {
    let mut sim = Sim::new();
    let mut table = empty_table(SampleRate::Hz96000, true);
    table.active_endpoints = vec![ep(0x21)];
    table.rx = vec![FlowRx {
        id: flow(41),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channel_count: 2,
        map: vec![RxMap {
            position: 0,
            sink: ch(ep(0x21), 0),
        }],
        declared_latency: 16,
        sender: dev(9),
        group_a: None,
        group_b: None,
        protect: None,
    }];
    sim.add(
        D,
        node(
            hardware(),
            [10, 0, 0, 2],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            table,
        ),
    );
    sim.register(D);
    sim.advance(61_900);
    assert_eq!(
        sim.table(D).rx.len(),
        1,
        "the half from device 9 is pending"
    );

    // The cleanup is due at 62 s; its Stage to D gets no answer.
    sim.nodes.get_mut(&dev(D)).unwrap().silent = true;
    sim.advance(200);
    assert_eq!(sim.stages.last().map(|(d, _)| *d), Some(dev(D)));
    let now = sim.now.mono;
    assert!(sim.master.next_deadline().is_some_and(|due| due > now));
}

/// [ROUTE-68] to [ROUTE-70]: `ResolveEndpoint` and Query; the preflight
/// endpoint is hidden.
#[test]
fn queries_and_resolve() {
    let sim = running();
    let resolved = sim.master.resolve(ep(0x21)).unwrap();
    assert_eq!(resolved.host, dev(D));
    assert_eq!(
        resolved.a,
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5142)
    );
    assert_eq!(
        sim.master.resolve(ep(PREFLIGHT)),
        Err(ErrorBody::from(ErrorCode::UnknownEndpoint))
    );

    let QueryValue::Endpoints(list) = sim
        .master
        .query(sim.now, QueryKind::Endpoints, None)
        .unwrap()
    else {
        panic!();
    };
    let ids: Vec<EndpointId> = list.iter().map(|r| r.decl.id).collect();
    assert_eq!(ids, [ep(0x11), ep(0x12), ep(0x21)]);
    let QueryValue::Devices(devices) = sim
        .master
        .query(sim.now, QueryKind::Devices, Some(dev(D)))
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(devices.len(), 1);
    let value = sim
        .master
        .query(sim.now, QueryKind::Telemetry, None)
        .unwrap();
    assert!(cbor::check_deterministic(&value.encode()).is_ok());
}

fn preflight(sim: &Sim) -> PreflightRecord {
    match sim.master.query(sim.now, QueryKind::Preflight, None) {
        Ok(QueryValue::Preflight(record)) => record,
        other => panic!("not a preflight record: {other:?}"),
    }
}

fn verdicts(record: &PreflightRecord) -> Vec<(u8, PreflightVerdict)> {
    record
        .results
        .iter()
        .map(|r| (r.check, r.verdict))
        .collect()
}

/// [ROUTE-71], [NET-23] to [NET-25], [ROUTE-60]: a run commits test flows
/// with no routes, keeps them out of route diffs, removes them after 10 s
/// and evaluates PF-1 to PF-7 after 60 s. PF-2 and PF-4 are in the record
/// at all times; PF-4 has no data source and is not measured.
#[test]
fn preflight_run_reports_every_check() {
    let mut sim = running();
    let stray = ForeignSource {
        clock: dev(9),
        address: Ipv4Addr::new(10, 0, 0, 9),
    };
    sim.master.on_foreign_announce(sim.now, stray);
    let idle = preflight(&sim);
    assert_eq!((idle.run, idle.state), (0, PreflightState::Idle));
    assert_eq!(
        verdicts(&idle),
        [
            (2, PreflightVerdict::Warning),
            (4, PreflightVerdict::Warning)
        ]
    );
    assert!(idle.results[0].detail.contains("10.0.0.9"));
    assert!(idle.results[1].detail.starts_with("not measured"));

    // Above bound A of a hardware-class device (5 µs without transparent
    // clocks).
    sim.nodes.get_mut(&dev(D)).unwrap().offset_ns = -20_000;
    let ticket = sim.submit(ClientRequest::RunPreflight(None)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    assert_eq!(
        sim.submit(ClientRequest::RunPreflight(None)),
        Err(ErrorBody::from(ErrorCode::Busy))
    );
    sim.advance(200);
    assert_eq!(preflight(&sim).state, PreflightState::Running);
    let test = sim.table(D).rx[0].clone();
    assert!(test.map.is_empty());
    assert_eq!(test.channel_count, 161);

    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(sim.table(D).rx.len(), 2);
    assert_eq!(sim.table(D).rx[0], test);

    sim.advance(10_000);
    assert_eq!(sim.table(D).rx.len(), 1);
    assert_ne!(sim.table(D).rx[0].id, test.id);
    assert!(!sim.table(M).active_endpoints.contains(&ep(PREFLIGHT)));

    sim.advance(50_000);
    let done = preflight(&sim);
    assert_eq!((done.run, done.state), (1, PreflightState::Done));
    assert_eq!(
        verdicts(&done),
        [
            (1, PreflightVerdict::Error),
            // The stray source was last seen over 60 s ago.
            (2, PreflightVerdict::Pass),
            (3, PreflightVerdict::Pass),
            (4, PreflightVerdict::Warning),
            (5, PreflightVerdict::Pass),
            (6, PreflightVerdict::Pass),
            (7, PreflightVerdict::Pass),
        ]
    );
    assert_eq!(done.results[0].failed, Some(vec![dev(D)]));
    assert!(cbor::check_deterministic(&QueryValue::Preflight(done).encode()).is_ok());
}

/// [ROUTE-12]: reads in flight belong to the old epoch, and the control
/// layer drops them with its other requests of that epoch. A second raise
/// sends the table read again under the new epoch, so the rebuild can end.
#[test]
fn table_read_is_sent_again_after_an_epoch_raise() {
    let mut sim = running();
    sim.defer_reads = true;
    sim.master.raise_epoch(sim.now, Epoch(5));
    sim.run();
    assert_eq!(sim.deferred, [MasterAction::ReadTable(dev(D))]);

    sim.deferred.clear();
    sim.master.raise_epoch(sim.now, Epoch(6));
    sim.run();
    assert_eq!(sim.deferred, [MasterAction::ReadTable(dev(D))]);

    sim.defer_reads = false;
    let table = sim.table(D).clone();
    sim.master.on_table(sim.now, dev(D), table);
    sim.advance(2_500);
    assert!(!sim.master.is_rebuilding());
    assert_eq!(sim.epochs, [Epoch(5), Epoch(6)]);
}

/// [ROUTE-03], [DISC-18], [DISC-21], [ROUTE-69]: `AdoptRequest` takes its
/// turn in the client queue and holds it while the adoption runs. The
/// adopted device is listed in state `adopting` until it registers.
#[test]
fn adoption_holds_the_client_queue() {
    let mut sim = running();
    let address = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 3), 5141);
    let adopt = sim
        .submit(ClientRequest::Adopt {
            device: dev(E),
            address,
        })
        .unwrap();
    assert_eq!(sim.adoptions, [adopt]);
    let waiting = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 1)).unwrap();
    assert_eq!(sim.reply(waiting), None);

    let adopted = AdoptedDevice {
        device: dev(E),
        info: registration(host(), addresses([10, 0, 0, 3]), 0, TableVersion::default()).info,
        capabilities: host(),
        address,
    };
    sim.master.on_adopted(sim.now, adopt, Ok(adopted));
    sim.run();
    assert_eq!(sim.reply(adopt), Some(Ok(TxnReply::NO_CHANGE)));
    assert!(sim.reply(waiting).unwrap().is_ok());
    let state = |sim: &Sim| match sim.master.query(sim.now, QueryKind::Devices, Some(dev(E))) {
        Ok(QueryValue::Devices(records)) => records.first().map(|r| r.state),
        other => panic!("not devices: {other:?}"),
    };
    assert_eq!(state(&sim), Some(DeviceState::Adopting));

    sim.add(
        E,
        node(
            host(),
            [10, 0, 0, 3],
            vec![],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(E);
    assert_eq!(state(&sim), Some(DeviceState::Online));
}

/// [DISC-34]: `ReleaseRequest`. The master itself gets `BAD_STATE`, an
/// unknown device `UNKNOWN_DEVICE`. Otherwise one transaction without the
/// device moves its endpoint to the other device that declares it, with
/// its routes; then Release goes to the device, and the client queue
/// waits for the answer before the device leaves the registry.
#[test]
fn release_rebuilds_without_the_device() {
    let mut sim = running();
    sim.add(
        E,
        node(
            hardware(),
            [10, 0, 0, 3],
            vec![decl(ep(0x21), EndpointKind::Sink, 16)],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(E);
    sim.advance(1_000);
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(sim.master.resolve(ep(0x21)).unwrap().host, dev(D));

    for (device, code) in [
        (dev(M), ErrorCode::BadState),
        (dev(9), ErrorCode::UnknownDevice),
    ] {
        let ticket = sim.submit(ClientRequest::Release(device)).unwrap();
        assert_eq!(
            sim.reply(ticket),
            Some(Err(ErrorBody::caused_by(code, device)))
        );
    }

    let stages = sim.stages.len();
    let release = sim.submit(ClientRequest::Release(dev(D))).unwrap();
    sim.advance(200);
    assert!(sim.stages[stages..].iter().all(|(d, _)| *d != dev(D)));
    assert_eq!(sim.releases, [(release, dev(D))]);
    assert_eq!(sim.reply(release), None);
    assert_eq!(sim.table(E).rx.len(), 1);
    assert_eq!(sim.master.resolve(ep(0x21)).unwrap().host, dev(E));
    assert_eq!(sim.master.routes().len(), 2);

    let waiting = sim.submit(route(ep(0x11), 2, ep(0x21), 2, 1)).unwrap();
    assert_eq!(sim.reply(waiting), None);
    // The device wipes its system state.
    sim.nodes.remove(&dev(D));
    sim.master.on_released(sim.now, release, Ok(()));
    sim.run();
    assert_eq!(sim.reply(release), Some(Ok(TxnReply::NO_CHANGE)));
    assert!(sim.reply(waiting).unwrap().is_ok());
    let Ok(QueryValue::Devices(records)) = sim.master.query(sim.now, QueryKind::Devices, None)
    else {
        panic!("not devices");
    };
    assert!(records.iter().all(|r| r.device != dev(D)));
}

/// A policy with one rule: `source` may reach the sinks of `grants`.
fn policy(source: EndpointId, grants: &[SinkGrant]) -> RoutePolicy {
    RoutePolicy::Rules(grants.iter().map(|grant| (source, *grant)).collect())
}

fn query_policy(sim: &Sim) -> RoutePolicy {
    match sim.master.query(sim.now, QueryKind::RoutePolicy, None) {
        Ok(QueryValue::RoutePolicy(policy)) => policy,
        other => panic!("not a route policy: {other:?}"),
    }
}

/// [ROUTE-75] to [ROUTE-80], [ROUTE-82] (CT-ROUTE-17 a to c, e, g): with
/// no policy every route is allowed. `SetRoutePolicy` writes the policy to
/// every table in one transaction, which also removes the flows of the
/// routes that it refuses. Then the master answers `DENIED` to a refused
/// add, and null allows every route again.
#[test]
fn route_policy_admits_and_removes_routes() {
    let mut sim = running();
    assert_eq!(query_policy(&sim), RoutePolicy::Open);
    for request in [
        route(ep(0x11), 0, ep(0x21), 0, 4),
        route(ep(0x11), 8, ep(0x12), 0, 4),
    ] {
        let ticket = sim.submit(request).unwrap();
        assert!(sim.reply(ticket).unwrap().is_ok());
        sim.advance(200);
    }
    assert_eq!(sim.master.routes().len(), 8);
    assert_eq!(sim.table(M).rx.len(), 1);

    // 0x11 may reach the sinks of D only: the route to M's sink 0x12 goes.
    let grant_d = policy(ep(0x11), &[SinkGrant::Device(dev(D))]);
    let stages = sim.stages.len();
    let ticket = sim
        .submit(ClientRequest::SetRoutePolicy(grant_d.clone()))
        .unwrap();
    let txn = sim.reply(ticket).unwrap().unwrap().txn;
    assert_eq!(sim.stages[stages..], [(dev(M), txn), (dev(D), txn)]);
    sim.advance(200);
    for n in [M, D] {
        assert_eq!(sim.table(n).route_policy, grant_d);
    }
    assert!(sim.table(M).rx.is_empty());
    assert_eq!(sim.table(D).rx.len(), 1);
    assert_eq!(sim.master.routes().len(), 4);
    assert!(
        sim.master
            .routes()
            .iter()
            .all(|r| r.sink.endpoint == ep(0x21))
    );
    assert_eq!(query_policy(&sim), grant_d);

    let ticket = sim.submit(route(ep(0x11), 8, ep(0x12), 0, 1)).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::from(ErrorCode::Denied)))
    );
    assert_eq!(sim.master.routes().len(), 4);
    let ticket = sim.submit(route(ep(0x11), 4, ep(0x21), 4, 4)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);

    // The same policy changes nothing; 1025 grants are too many.
    let ticket = sim
        .submit(ClientRequest::SetRoutePolicy(grant_d.clone()))
        .unwrap();
    assert_eq!(sim.reply(ticket), Some(Ok(TxnReply::NO_CHANGE)));
    let too_many: PolicyRules = (0..=255)
        .flat_map(|n| (1..=4).map(move |d| (ep(n), SinkGrant::Device(dev(d)))))
        .chain([(ep(0), SinkGrant::Device(dev(5)))])
        .collect();
    let ticket = sim
        .submit(ClientRequest::SetRoutePolicy(RoutePolicy::Rules(too_many)))
        .unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::from(ErrorCode::TooLarge)))
    );

    let ticket = sim
        .submit(ClientRequest::SetRoutePolicy(RoutePolicy::Open))
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(sim.table(D).route_policy, RoutePolicy::Open);
    let ticket = sim.submit(route(ep(0x11), 8, ep(0x12), 0, 4)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
}

/// [ROUTE-79] (CT-ROUTE-17 d): a device grant holds only on that device,
/// so `SetActive` may not move a routed sink to a device that the policy
/// does not grant. An endpoint grant follows the sink to every host.
#[test]
fn set_active_keeps_a_routed_sink_where_the_policy_allows_it() {
    let mut sim = running();
    let shared = decl(ep(0x41), EndpointKind::Sink, 8);
    let d = sim.nodes.get_mut(&dev(D)).unwrap();
    d.endpoints.push(shared.clone());
    d.config_version = 2;
    sim.add(
        E,
        node(
            hardware(),
            [10, 0, 0, 3],
            vec![shared],
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(D);
    sim.register(E);
    sim.advance(1_000);
    assert_eq!(sim.master.resolve(ep(0x41)).unwrap().host, dev(D));
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x41), 0, 2)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);

    let move_to_e = ClientRequest::SetActive {
        endpoint: ep(0x41),
        device: dev(E),
    };
    let grant_d = policy(ep(0x11), &[SinkGrant::Device(dev(D))]);
    let ticket = sim.submit(ClientRequest::SetRoutePolicy(grant_d)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    let ticket = sim.submit(move_to_e.clone()).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::from(ErrorCode::Denied)))
    );
    assert_eq!(sim.master.resolve(ep(0x41)).unwrap().host, dev(D));

    let grant_sink = policy(ep(0x11), &[SinkGrant::Endpoint(ep(0x41))]);
    let ticket = sim
        .submit(ClientRequest::SetRoutePolicy(grant_sink))
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    let ticket = sim.submit(move_to_e).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    assert_eq!(sim.master.resolve(ep(0x41)).unwrap().host, dev(E));
    assert_eq!(sim.master.routes().len(), 2);
}

/// [ROUTE-81], [ROUTE-26], [DISC-21]: the policy is in every committed
/// table, so a master that starts again takes it from the tables in its
/// rebuild, and a device that registers later gets it too.
#[test]
fn route_policy_survives_a_master_restart() {
    let mut sim = running();
    let ticket = sim.submit(route(ep(0x11), 0, ep(0x21), 0, 4)).unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);
    let grant_d = policy(ep(0x11), &[SinkGrant::Device(dev(D))]);
    let ticket = sim
        .submit(ClientRequest::SetRoutePolicy(grant_d.clone()))
        .unwrap();
    assert!(sim.reply(ticket).unwrap().is_ok());
    sim.advance(200);

    sim.restart_master(Epoch(2));
    sim.register(D);
    sim.advance(2_500);
    assert!(!sim.master.is_rebuilding());
    assert_eq!(query_policy(&sim), grant_d);
    assert_eq!(sim.master.routes().len(), 4);
    let ticket = sim.submit(route(ep(0x11), 8, ep(0x12), 0, 1)).unwrap();
    assert_eq!(
        sim.reply(ticket),
        Some(Err(ErrorBody::from(ErrorCode::Denied)))
    );

    sim.add(
        E,
        node(
            hardware(),
            [10, 0, 0, 3],
            Vec::new(),
            empty_table(SampleRate::Hz96000, true),
        ),
    );
    sim.register(E);
    sim.advance(1_000);
    assert_eq!(sim.table(E).route_policy, grant_d);
}

// ------------------------------------------------------------ protected groups

const SM: u8 = 4;
const SB: u8 = 5;
const R1: u8 = 6;
const R2: u8 = 7;
const R3: u8 = 8;
const SX: u8 = 9;
const SY: u8 = 10;
const R4: u8 = 11;

/// A host-class device with the protected-flow keys and packet times.
fn protected_caps(master_capable: bool, receive: bool, send: bool, packets: &[u8]) -> Capabilities {
    Capabilities {
        master_capable,
        protected_receive: receive,
        protected_send: send,
        ..common::with_packet_times(host(), packets)
    }
}

fn group_id(n: u16) -> GroupId {
    GroupId::new(n).unwrap()
}

fn groups(list: &[(u16, u8, u8)]) -> ProtectGroups {
    ProtectGroups::new(
        list.iter()
            .map(|&(id, main, backup)| ProtectGroup {
                id: group_id(id),
                main: ep(main),
                backup: ep(backup),
            })
            .collect(),
    )
    .unwrap()
}

/// The devices of CT-ROUTE-23 after the rebuild: host-class senders `S_m`
/// (sources 0x41, 0x42) and `S_b` (sources 0x51, and 0x52 with 2 channels),
/// receivers R1 and R2 (key 12) with packet time lists that share 12, R3
/// without key 12, a master-capable sender `S_x` (0x91, key 13), a sender
/// `S_y` without key 13 (0xa1), and R4 that takes packet time 6 only.
fn protected_system() -> Sim {
    let mut sim = Sim::new();
    let source = |n, channels| decl(ep(n), EndpointKind::Source, channels);
    let sink = |n| decl(ep(n), EndpointKind::Sink, 4);
    let devices = [
        (
            SM,
            protected_caps(false, false, true, &[6, 12, 24]),
            vec![source(0x41, 4), source(0x42, 4)],
            false,
        ),
        (
            SB,
            protected_caps(false, false, true, &[12, 24]),
            vec![source(0x51, 4), source(0x52, 2)],
            false,
        ),
        (
            R1,
            protected_caps(true, true, false, &[12, 24]),
            vec![sink(0x61)],
            true,
        ),
        (
            R2,
            protected_caps(true, true, false, &[6, 12]),
            vec![sink(0x71)],
            true,
        ),
        (
            R3,
            protected_caps(true, false, false, &[12, 24]),
            vec![sink(0x81)],
            true,
        ),
        (
            SX,
            protected_caps(true, false, true, &[12, 24]),
            vec![source(0x91, 4)],
            true,
        ),
        (
            SY,
            protected_caps(false, false, false, &[12, 24]),
            vec![source(0xa1, 4)],
            false,
        ),
        (
            R4,
            protected_caps(true, false, false, &[6]),
            vec![sink(0xb1)],
            true,
        ),
    ];
    for (n, caps, endpoints, master_capable) in devices {
        sim.add(
            n,
            node(
                caps,
                [10, 0, 0, n],
                endpoints,
                empty_table(SampleRate::Hz96000, master_capable),
            ),
        );
        sim.register(n);
    }
    sim.advance(2_500);
    sim
}

fn txn_reply(sim: &mut Sim, request: ClientRequest) -> Result<TxnReply, ErrorBody> {
    let ticket = sim.submit(request)?;
    sim.advance(500);
    sim.reply(ticket).unwrap()
}

/// The main and backup routes of CT-ROUTE-23: 0x41 to R1 and R2.
fn protected_routes(sim: &mut Sim) {
    sim.master
        .submit(sim.now, Ticket(900), route(ep(0x41), 0, ep(0x61), 0, 4))
        .unwrap();
    sim.run();
    sim.advance(500);
    txn_reply(sim, route(ep(0x41), 0, ep(0x71), 0, 4)).unwrap();
}

/// CT-ROUTE-23, [ROUTE-85] to [ROUTE-89]: `SetProtection` checks, protected
/// flows to receivers that declare key 12, the arm count on a cycle
/// change of the main sender, and the groups after a rebuild.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one conformance procedure, step by step"
)]
fn protected_groups_as_master() {
    let mut sim = protected_system();
    let stages = sim.stages.len();

    // (a) to (d): refused with the errors of ROUTE-86, nothing changes.
    let cases = [
        (
            groups(&[(1, 0x91, 0x51)]),
            ErrorBody::caused_by(ErrorCode::Capability, dev(SX)),
        ),
        (
            groups(&[(1, 0xa1, 0x51)]),
            ErrorBody::caused_by(ErrorCode::Capability, dev(SY)),
        ),
        (
            groups(&[(1, 0x41, 0x52)]),
            ErrorBody::from(ErrorCode::BadReference),
        ),
        (
            groups(&[(1, 0x41, 0x42)]),
            ErrorBody::from(ErrorCode::BadReference),
        ),
    ];
    for (list, error) in cases {
        assert_eq!(
            txn_reply(&mut sim, ClientRequest::SetProtection(list)),
            Err(error)
        );
    }
    assert!(sim.master.protection().is_empty());
    assert_eq!(sim.stages.len(), stages);

    // (e) One transaction writes the groups to every device.
    let list = groups(&[(1, 0x41, 0x51)]);
    txn_reply(&mut sim, ClientRequest::SetProtection(list.clone())).unwrap();
    for n in [M, SM, SB, R1, R2, R3, SX, SY, R4] {
        assert_eq!(sim.table(n).protection, list, "device {n}");
    }
    protected_routes(&mut sim);
    assert_eq!(
        txn_reply(&mut sim, route(ep(0x41), 0, ep(0x81), 0, 4)),
        Err(ErrorBody::caused_by(ErrorCode::Capability, dev(R3)))
    );

    let main = |sim: &Sim, n: u8| -> FlowRx {
        sim.table(n)
            .rx
            .iter()
            .find(|rx| rx.protect.is_some_and(|p| p.side() == Side::Main))
            .unwrap()
            .clone()
    };
    for n in [R1, R2] {
        let table = sim.table(n);
        assert_eq!(table.rx.len(), 2, "device {n}");
        let backup = table
            .rx
            .iter()
            .find(|rx| rx.protect == Some(ProtectRef::Backup { group: group_id(1) }))
            .unwrap();
        let main = main(&sim, n);
        assert_eq!(
            main.protect,
            Some(ProtectRef::Main {
                group: group_id(1),
                arm: 0
            })
        );
        assert_eq!(main.sender, dev(SM));
        assert_eq!(backup.sender, dev(SB));
        assert_eq!(
            (main.packet_time, main.declared_latency),
            (backup.packet_time, backup.declared_latency)
        );
        assert_eq!(main.packet_time, PacketTime::N12);
    }
    assert!(sim.table(SM).tx.iter().all(|tx| tx.protected));
    assert!(sim.table(SB).tx.iter().all(|tx| tx.protected));
    let Ok(QueryValue::Routes(routes)) = sim.master.query(sim.now, QueryKind::Routes, None) else {
        panic!("routes");
    };
    assert_eq!(routes.len(), 8);
    assert!(routes.iter().all(|r| r.source.endpoint == ep(0x41)));
    let Ok(QueryValue::Protection(records)) =
        sim.master.query(sim.now, QueryKind::Protection, None)
    else {
        panic!("protection");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].side, Side::Main);

    // (f) A normal flow with packet time 6 from S_m changes its cycle: the
    // transaction raises the arm count and puts every main RX half.
    let before = sim.stages.len();
    txn_reply(&mut sim, route(ep(0x42), 0, ep(0xb1), 0, 4)).unwrap();
    assert_eq!(sim.master.arm_count(group_id(1)), 1);
    for n in [R1, R2] {
        assert_eq!(
            main(&sim, n).protect,
            Some(ProtectRef::Main {
                group: group_id(1),
                arm: 1
            })
        );
        assert!(sim.stages[before..].iter().any(|(d, _)| *d == dev(n)));
    }

    // (g) After a rebuild: the same groups, routes, flows and arm count.
    let tables: Vec<DeviceTable> = [SM, SB, R1, R2, R4].map(|n| sim.table(n).clone()).into();
    let routes = sim.master.routes().clone();
    sim.restart_master(Epoch(2));
    for n in [SM, SB, R1, R2, R3, SX, SY, R4] {
        sim.register_with_epoch(n, Epoch(2)).unwrap();
    }
    sim.advance(3_000);
    assert!(!sim.master.is_rebuilding());
    assert_eq!(*sim.master.protection(), list);
    assert_eq!(*sim.master.routes(), routes);
    assert_eq!(sim.master.arm_count(group_id(1)), 1);
    for (n, before) in [SM, SB, R1, R2, R4].into_iter().zip(tables) {
        assert_eq!(sim.table(n).tx, before.tx, "device {n}");
        assert_eq!(sim.table(n).rx, before.rx, "device {n}");
    }
}

fn state(group: u16, side: Side) -> ProtectState {
    ProtectState {
        group: group_id(group),
        side,
        armed: true,
        split: false,
    }
}

/// CT-ROUTE-24, [ROUTE-90] to [ROUTE-93]: `ProtectSwitch` at once, in a
/// transaction; later reports; the Status repair and its hold-off;
/// `ProtectSelect`; no route, flow or table change.
#[test]
fn switch_command_as_master() {
    let mut sim = protected_system();
    txn_reply(
        &mut sim,
        ClientRequest::SetProtection(groups(&[(1, 0x41, 0x51)])),
    )
    .unwrap();
    protected_routes(&mut sim);
    let four = [SM, SB, R1, R2].map(dev);
    let sent = |sim: &Sim, from: usize| -> Vec<(DeviceId, Side)> {
        sim.switches[from..]
            .iter()
            .map(|(d, _, side, _)| (*d, *side))
            .collect()
    };

    // (a) A client transaction is in STAGING: R4 holds its StageAck.
    sim.nodes.get_mut(&dev(R4)).unwrap().hold_stage = true;
    let ticket = sim.submit(route(ep(0x42), 0, ep(0xb1), 0, 4)).unwrap();
    let stages = sim.stages.len();
    let commits = sim.commits.len();
    sim.master
        .on_protect_report(sim.now, dev(R1), group_id(1))
        .unwrap();
    sim.run();
    assert_eq!(sent(&sim, 0), four.map(|d| (d, Side::Backup)));
    assert!(sim.switches.iter().all(|s| s.3 == sim.millis));
    assert_eq!((sim.stages.len(), sim.commits.len()), (stages, commits));
    assert_eq!(sim.master.side(group_id(1)), Side::Backup);
    // The client transaction goes on.
    sim.nodes.get_mut(&dev(R4)).unwrap().hold_stage = false;
    for action in std::mem::take(&mut sim.deferred) {
        let MasterAction::Stage { device, txn, .. } = action else {
            continue;
        };
        sim.master.on_stage_ack(sim.now, device, txn);
    }
    sim.run();
    sim.advance(500);
    assert!(sim.reply(ticket).unwrap().is_ok());
    let tables: Vec<DeviceTable> = [SM, SB, R1, R2].map(|n| sim.table(n).clone()).into();
    let routes = sim.master.routes().clone();

    // (b) A later report: ProtectSwitch to the reporter only.
    let from = sim.switches.len();
    sim.master
        .on_protect_report(sim.now, dev(R2), group_id(1))
        .unwrap();
    sim.run();
    assert_eq!(sent(&sim, from), [(dev(R2), Side::Backup)]);

    // (c) R2 missed it and reports main 3 s later: repaired.
    sim.advance(3_000);
    let from = sim.switches.len();
    sim.nodes.get_mut(&dev(R2)).unwrap().protection = vec![state(1, Side::Main)];
    let status = sim.status_of(dev(R2));
    let epoch = sim.master.epoch();
    sim.master
        .on_status(sim.now, dev(R2), epoch, status)
        .unwrap();
    sim.run();
    assert_eq!(sent(&sim, from), [(dev(R2), Side::Backup)]);
    sim.nodes.get_mut(&dev(R2)).unwrap().protection = Vec::new();

    // (d) The operator returns the group to the main.
    let from = sim.switches.len();
    sim.master
        .protect_select(sim.now, group_id(1), Side::Main)
        .unwrap();
    sim.run();
    assert_eq!(sent(&sim, from), four.map(|d| (d, Side::Main)));
    assert_eq!(sim.master.side(group_id(1)), Side::Main);

    // (e) 0.5 s later R1's Status in flight still shows the backup: held off.
    sim.advance(500);
    let from = sim.switches.len();
    sim.nodes.get_mut(&dev(R1)).unwrap().protection = vec![state(1, Side::Backup)];
    let status = sim.status_of(dev(R1));
    sim.master
        .on_status(sim.now, dev(R1), epoch, status)
        .unwrap();
    sim.run();
    assert_eq!(sent(&sim, from), []);
    assert_eq!(sim.master.side(group_id(1)), Side::Main);

    // ROUTE-93: no switch changed a route, a flow or a table.
    assert_eq!(*sim.master.routes(), routes);
    for (n, before) in [SM, SB, R1, R2].into_iter().zip(tables) {
        assert_eq!(*sim.table(n), before, "device {n}");
    }

    // ROUTE-90: a group that is not in the list.
    assert_eq!(
        sim.master.on_protect_report(sim.now, dev(R1), group_id(9)),
        Err(ErrorBody::from(ErrorCode::BadReference))
    );
}
