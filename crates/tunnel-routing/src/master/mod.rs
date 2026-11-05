//! The master side of routing (05 sections 3 to 12).
//!
//! [`Master`] is a sans-IO state machine. It exists while the device is in
//! the master state: the device makes one when it starts authority
//! ([ROUTE-15]) and drops it when it stops authority ([ROUTE-16]). Events
//! come in as method calls; actions come out of [`Master::poll_action`].
//! The master's own device takes part like any other device: the caller
//! delivers its [`MasterAction::Stage`], `Commit` and `Cancel` locally to
//! its own [`crate::device::DeviceRouting`] and reports the results back,
//! with no datagrams ([CTL-37]).

mod plan;
mod protect;
mod query;
mod requests;
mod txn;
mod work;

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::net::SocketAddrV4;
use core::time::Duration;

use tunnel_types::{
    Capabilities, ClockRole, DeviceId, DeviceInfo, DeviceTable, EndpointDecl, EndpointId, Epoch,
    ErrorBody, ErrorCode, FlowId, GroupId, Instant, MediaTime, ProtectGroups, Registration,
    RoleChanges, RouteOp, RoutePolicy, SampleRate, Side, StageChanges, Status, SystemConfig,
    SystemId, TableVersion, TxnId, TxnReply,
};

use crate::build::{DeviceProfile, PlannedFlow};
use crate::diff::Changes;
use crate::pairing::{Pairing, Pending};
use crate::preflight::{self, ForeignSource, Preflight};
use crate::routes::RouteSet;
use crate::time::Now;

pub use query::QueryValue;

/// The client request queue holds at least this many requests
/// ([ROUTE-03]).
pub const QUEUE_LIMIT: usize = 16;
/// Rebuild window ([ROUTE-22]).
pub const REBUILD_WINDOW: Duration = Duration::from_secs(2);
/// Pending halves and pending destinations are kept this long after the
/// rebuild window, or after the reconcile that made them pending
/// ([ROUTE-23]).
pub const PENDING_HOLD: Duration = Duration::from_mins(1);
/// Stage timer, from the first Stage chunk ([ROUTE-48]).
pub const STAGE_TIMER: Duration = Duration::from_secs(2);
/// A device is lost after this long with no Status ([ROUTE-65]).
pub const DEVICE_LOST: Duration = Duration::from_secs(3);
/// Smallest hardware-class latency that `SetSystemConfig` accepts
/// ([ROUTE-67]).
pub const MIN_LATENCY_HARDWARE: u32 = 6;
/// Smallest host-class latency that `SetSystemConfig` accepts ([ROUTE-67]).
pub const MIN_LATENCY_HOST: u32 = 24;
/// A transaction that removes the preflight test flows and fails is tried
/// again after this long.
const TEST_FLOWS_RETRY: Duration = Duration::from_secs(1);
/// How long after T of a handover the old master waits for the target to
/// take the role: `T_settle` + 2 × `T_announce_rx` (02 section 7.3). In a
/// working handover the old master follows the target about one announce
/// interval after T ([ROUTE-19]) and drops this state machine long before.
const HANDOVER_GRACE: Duration = Duration::from_millis(2_500);

/// An opaque handle for a client request. The reply carries it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ticket(pub u64);

/// A client request that changes state ([ROUTE-03]). The master runs them
/// one at a time, in arrival order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientRequest {
    /// `RouteRequest` key 0: the route operations ([ROUTE-35]).
    Route(Vec<RouteOp>),
    /// `SetActive`: make `device` the active host of `endpoint` ([ROUTE-58]).
    SetActive {
        /// `SetActive` key 0.
        endpoint: EndpointId,
        /// `SetActive` key 1.
        device: DeviceId,
    },
    /// `SetRoles` ([ROUTE-17] to [ROUTE-19]).
    SetRoles(RoleChanges),
    /// `SetSystemConfig` ([ROUTE-67]).
    SetSystemConfig(SystemConfig),
    /// `SetRoutePolicy` ([ROUTE-82]).
    SetRoutePolicy(RoutePolicy),
    /// `SetProtection` ([ROUTE-86]): replace every protected group.
    SetProtection(ProtectGroups),
    /// `AdoptRequest` ([DISC-18]): the caller runs the adoption steps when
    /// [`MasterAction::Adopt`] comes.
    Adopt {
        /// `AdoptRequest` key 0: the device.
        device: DeviceId,
        /// `AdoptRequest` key 1: its control address.
        address: SocketAddrV4,
    },
    /// `ReleaseRequest` ([DISC-34]).
    Release(DeviceId),
    /// `RunPreflight` ([ROUTE-71], 08 section 10): a run on the listed
    /// devices, or on every online device when `None`.
    RunPreflight(Option<Vec<DeviceId>>),
}

/// A device that adoption added to the registry: step 4 of [DISC-18]. It
/// stays in state `adopting` until it registers ([DISC-21]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptedDevice {
    /// The device.
    pub device: DeviceId,
    /// Its device info, from `IdentifyReply`.
    pub info: DeviceInfo,
    /// Its capabilities, from `IdentifyReply`.
    pub capabilities: Capabilities,
    /// Its control address, from `AdoptRequest`.
    pub address: SocketAddrV4,
}

/// Which read of a device failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadKind {
    /// `ReadEndpoints`.
    Endpoints,
    /// `ReadTable`.
    Table,
}

/// Actions for the master's control layer. Process them in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MasterAction {
    /// Read the device's endpoint list (chunked `ReadEndpoints`).
    ReadEndpoints(DeviceId),
    /// Read the device's table (chunked `ReadTable`).
    ReadTable(DeviceId),
    /// Send `changes` to the device as Stage chunks ([CTL-45]). Report the
    /// final `StageAck` with [`Master::on_stage_ack`].
    Stage {
        /// The device.
        device: DeviceId,
        /// The transaction.
        txn: TxnId,
        /// The encoded value of the Stage chunks.
        changes: StageChanges,
    },
    /// Send Commit(txn, T) (a long request).
    Commit {
        /// The device.
        device: DeviceId,
        /// The transaction.
        txn: TxnId,
        /// T.
        at: MediaTime,
    },
    /// Send Cancel(txn).
    Cancel {
        /// The device.
        device: DeviceId,
        /// The transaction.
        txn: TxnId,
    },
    /// Run steps 1 to 4 of [DISC-18] for a queued `AdoptRequest`, then
    /// report the end with [`Master::on_adopted`]. The client queue waits
    /// until then ([ROUTE-03]).
    Adopt {
        /// The request.
        ticket: Ticket,
        /// `AdoptRequest` key 0.
        device: DeviceId,
        /// `AdoptRequest` key 1.
        address: SocketAddrV4,
    },
    /// Step 3 of [DISC-34]: send Release to the device, then report the
    /// answer with [`Master::on_released`]. The client queue waits until
    /// then.
    Release {
        /// The request.
        ticket: Ticket,
        /// The device.
        device: DeviceId,
    },
    /// Reply to a client request: `TxnReply` or Error. For `AdoptRequest`,
    /// `ReleaseRequest` and `RunPreflight`, `Ok` means Ack; its
    /// `TxnReply` names the transaction that the request ran, or is
    /// [`TxnReply::NO_CHANGE`].
    Reply {
        /// The request.
        ticket: Ticket,
        /// The reply.
        result: Result<TxnReply, ErrorBody>,
    },
    /// Store the new epoch as `E_s` and `E_acc`, and announce it as `E_m`
    /// ([ROUTE-12]).
    StoreEpoch(Epoch),
    /// Send `ProtectSwitch(group, side)` to the device at once (a short
    /// request), or apply it locally on the own device ([CTL-37]). Not a
    /// transaction: no Stage, no commit time ([ROUTE-90]). The device's
    /// answer changes nothing in the master.
    ProtectSwitch {
        /// The device.
        device: DeviceId,
        /// The group.
        group: GroupId,
        /// The side to play from the next group slot.
        side: Side,
    },
}

/// What the master needs to start authority ([ROUTE-15]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MasterSetup {
    /// The master's own device.
    pub own: DeviceId,
    /// The system ID.
    pub system: SystemId,
    /// The system rate.
    pub rate: SampleRate,
    /// The PTP domainNumber.
    pub ptp_domain: u8,
    /// E: the epoch that the clock state machine chose ([ROUTE-11]).
    pub epoch: Epoch,
    /// `E_s` ([ROUTE-12]); at least `epoch`.
    pub stored_epoch: Epoch,
    /// The own device's registration values.
    pub registration: Registration,
    /// The own device's endpoints.
    pub endpoints: Vec<EndpointDecl>,
    /// The own device's committed table.
    pub table: DeviceTable,
    /// A new endpoint ID for the preflight endpoint ([ROUTE-60]).
    pub preflight_endpoint: EndpointId,
}

/// The master's record of one registered device.
#[derive(Clone, Debug)]
struct Entry {
    registration: Registration,
    endpoints: Option<Vec<EndpointDecl>>,
    /// The master's copy of the table. Its version is the master's record
    /// ([ROUTE-33]).
    table: Option<DeviceTable>,
    online: bool,
    last_heard: Instant,
    status: Option<(Status, Instant)>,
    unsynced: bool,
    /// The next reconcile of this device pairs all copies again: an
    /// internal transaction failed on it ([ROUTE-48]).
    repair: bool,
    /// Reads in progress.
    reading: Reading,
    /// A table read for a reconcile, waiting until no transaction runs.
    read_table: Option<DeviceTable>,
}

impl Entry {
    fn new(registration: Registration, now: Instant) -> Self {
        Self {
            registration,
            endpoints: None,
            table: None,
            online: true,
            last_heard: now,
            status: None,
            unsynced: false,
            repair: false,
            reading: Reading::default(),
            read_table: None,
        }
    }

    fn profile(&self) -> DeviceProfile {
        DeviceProfile {
            capabilities: self.registration.capabilities.clone(),
            addresses: self.registration.addresses,
        }
    }

    fn declares(&self, endpoint: EndpointId) -> Option<&EndpointDecl> {
        self.endpoints.iter().flatten().find(|d| d.id == endpoint)
    }
}

/// The reads of a device that are in progress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Reading {
    endpoints: bool,
    table: bool,
}

/// The rebuild of [ROUTE-22].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rebuild {
    /// Step 1: collect until the window ends and every read is done.
    Collecting { until: Instant },
    /// Steps 2 to 6: the rebuild transaction runs.
    Committing,
    /// The rebuild has ended.
    Done,
}

/// What a transaction does to the preflight test flows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TestFlows {
    Keep,
    Start(Vec<PlannedFlow>),
    Stop,
}

/// Why a transaction runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Client(Ticket),
    /// Steps 1 and 2 of [DISC-34]: the flows without the released device.
    Release {
        ticket: Ticket,
        device: DeviceId,
    },
    Rebuild,
    Reconcile,
    Cleanup,
    Maintenance,
    /// The removal of the preflight test flows ([ROUTE-71]).
    TestFlows,
    /// The master takes its role back after a handover that did not happen.
    Reclaim(Reclaim),
}

/// A handover that this master committed ([ROUTE-19], [ROUTE-20]). While it
/// holds, the master answers `NOT_MASTER` and starts no transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Handover {
    target: DeviceId,
    txn: TxnId,
    /// T + [`HANDOVER_GRACE`]: a master that still has authority then takes
    /// its role back.
    deadline: Instant,
}

/// The transaction that ends a handover that did not happen: the Commit to
/// the target failed, or the target did not take the role in time. The
/// master's own clock role goes back to `[1, p2]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reclaim {
    /// Also sets the target back to `[128, p2]`, so that it does not claim
    /// later with priority1 1.
    WithTarget(DeviceId),
    /// Only the own role: a try with the target failed on the target.
    OwnOnly,
}

/// A client request that runs outside the master: the client queue waits
/// for its end ([ROUTE-03]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outside {
    /// Adoption steps 1 to 4 ([DISC-18]).
    Adopt(Ticket),
    /// Release to the device: step 3 of [DISC-34].
    Release(Ticket, DeviceId),
}

/// A planned transaction and the master state it gives at commit.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    changes: Changes,
    routes: RouteSet,
    config: SystemConfig,
    route_policy: RoutePolicy,
    protection: ProtectGroups,
    arms: BTreeMap<GroupId, u16>,
    next_flow_id: FlowId,
    budget: Option<u32>,
    test_flows: BTreeSet<FlowId>,
    handover: Option<DeviceId>,
    /// The devices of a preflight run that starts at commit.
    run: Option<Vec<DeviceId>>,
}

/// The inputs of [`Master::plan`].
struct PlanInput {
    pairing: Pairing,
    routes: RouteSet,
    hosts: BTreeMap<EndpointId, DeviceId>,
    config: SystemConfig,
    route_policy: RoutePolicy,
    protection: ProtectGroups,
    arms: BTreeMap<GroupId, u16>,
    extra: Changes,
    next_flow_id: FlowId,
    test_flows: TestFlows,
}

/// The transaction state machine of [ROUTE-48].
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Staging {
        deadline: Instant,
        targets: BTreeSet<DeviceId>,
        waiting: BTreeSet<DeviceId>,
    },
    Committing {
        waiting: BTreeSet<DeviceId>,
    },
    Cancelling {
        waiting: BTreeSet<DeviceId>,
        failure: ErrorBody,
        /// The devices that sent an Error or had not answered their Stage
        /// when the transaction failed ([ROUTE-48]).
        failed: BTreeSet<DeviceId>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlight {
    txn: TxnId,
    origin: Origin,
    plan: Plan,
}

/// Snapshot counters per query kind ([CTL-41]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Revisions {
    system: u32,
    devices: u32,
    endpoints: u32,
    routes: u32,
    flows: u32,
    telemetry: u32,
    preflight: u32,
    route_policy: u32,
    protection: u32,
}

/// The master: registry, routes, rebuild, reconcile, transactions and
/// queries.
///
/// Implements, on the master side:
///
/// - [ROUTE-03]: one state-changing request at a time, a queue of
///   [`QUEUE_LIMIT`], `BUSY` when full. `AdoptRequest` and `ReleaseRequest`
///   take their turn in the queue too ([DISC-18], [DISC-34]).
/// - [ROUTE-12]: epochs from Register, Status and `STALE_EPOCH`
///   ([`on_device_epoch`](Self::on_device_epoch)); Announce rows 18 and 19
///   through [`raise_epoch`](Self::raise_epoch).
/// - [ROUTE-13]: transaction IDs from 1 in each epoch.
/// - [ROUTE-15] step 3 and [ROUTE-22] to [ROUTE-24], [ROUTE-27]: the
///   rebuild with its window, pending halves, cleanup and `BUSY`.
/// - [ROUTE-17] to [ROUTE-20]: backup naming, handover, `NOT_MASTER`
///   after a handover.
/// - [ROUTE-28], [ROUTE-29], [ROUTE-33]: reconcile, lost devices, table
///   version records.
/// - [ROUTE-35], [ROUTE-42] to [ROUTE-47]: `RouteRequest`, diff, limits,
///   stage order.
/// - [ROUTE-48] to [ROUTE-50]: the transaction states and the commit time.
/// - [ROUTE-55] to [ROUTE-60]: endpoint reads, activation, withdrawal,
///   relocation, the preflight endpoint.
/// - [ROUTE-64] to [ROUTE-71]: `StatusAck`, liveness, reconcile on Status,
///   `SetSystemConfig`, `ResolveEndpoint`, Query, preflight runs.
/// - [ROUTE-75] to [ROUTE-82]: the route policy: `DENIED` for
///   `RouteRequest` and `SetActive`, `SetRoutePolicy`, refused routes
///   removed by the master, the policy in every table.
/// - [ROUTE-85] to [ROUTE-93]: protected groups: `SetProtection` and its
///   checks, protected routes as main and backup flows, the arm count,
///   `ProtectReport` and `ProtectSelect` at once, outside the queue and any
///   transaction, the side of each group and its repair from Status.
/// - [NET-21]: `TxnReply` key 2. [DISC-21] and [DISC-33] on Register.
/// - [DISC-34]: release. [NET-23], [NET-24]: preflight checks PF-1 to
///   PF-8.
#[derive(Clone, Debug)]
pub struct Master {
    own: DeviceId,
    system: SystemId,
    rate: SampleRate,
    ptp_domain: u8,
    epoch: Epoch,
    stored_epoch: Epoch,
    config: SystemConfig,
    route_policy: RoutePolicy,
    /// The protected groups ([ROUTE-85]).
    protection: ProtectGroups,
    /// The arm count of each group ([ROUTE-89]).
    arms: BTreeMap<GroupId, u16>,
    /// The side of each group, in volatile memory only; absent means main
    /// ([ROUTE-91]).
    sides: BTreeMap<GroupId, Side>,
    /// When the master last sent `ProtectSwitch` for a group to a device:
    /// the Status repair holds off for [`PROTECT_HOLD_OFF`] after it
    /// ([ROUTE-91]).
    ///
    /// [`PROTECT_HOLD_OFF`]: tunnel_types::constants::PROTECT_HOLD_OFF
    switched: BTreeMap<(DeviceId, GroupId), Instant>,
    devices: BTreeMap<DeviceId, Entry>,
    routes: RouteSet,
    next_flow_id: FlowId,
    preflight_endpoint: EndpointDecl,
    test_flows: BTreeSet<FlowId>,
    preflight: Preflight,
    /// Devices in state `adopting` ([DISC-18] step 4).
    adopting: BTreeMap<DeviceId, AdoptedDevice>,
    /// The device of a release whose transaction has committed: out of the
    /// working registry, still in the registry ([DISC-34] steps 1 and 4).
    releasing: Option<DeviceId>,
    rebuild: Rebuild,
    /// When each pending item is removed if it is still pending
    /// ([ROUTE-23]).
    pending_due: BTreeMap<Pending, Instant>,
    maintain: bool,
    next_txn: TxnId,
    phase: Phase,
    in_flight: Option<InFlight>,
    queue: VecDeque<(Ticket, ClientRequest)>,
    outside: Option<Outside>,
    handed_over: Option<Handover>,
    reclaim: Option<Reclaim>,
    revisions: Revisions,
    actions: VecDeque<MasterAction>,
}

impl Master {
    /// Starts authority: step 3 of [ROUTE-15], the rebuild of [ROUTE-22].
    /// Steps 1 and 2 (store the epoch, TXT `m=1`) belong to the caller.
    pub fn new(setup: MasterSetup, now: Now) -> Self {
        let mut table = setup.table;
        table.clock_role.priority1 = ClockRole::PRIORITY1_MASTER;
        let config = table.system_config;
        let route_policy = table.route_policy.clone();
        let protection = table.protection.clone();
        let mut own = Entry::new(setup.registration, now.mono);
        own.endpoints = Some(setup.endpoints);
        own.table = Some(table);
        let mut master = Self {
            own: setup.own,
            system: setup.system,
            rate: setup.rate,
            ptp_domain: setup.ptp_domain,
            epoch: setup.epoch,
            stored_epoch: setup.stored_epoch.max(setup.epoch),
            config,
            route_policy,
            protection,
            arms: BTreeMap::new(),
            sides: BTreeMap::new(),
            switched: BTreeMap::new(),
            devices: BTreeMap::from([(setup.own, own)]),
            routes: RouteSet::new(),
            next_flow_id: FlowId::MIN,
            preflight_endpoint: preflight::endpoint(setup.preflight_endpoint),
            test_flows: BTreeSet::new(),
            preflight: Preflight::default(),
            adopting: BTreeMap::new(),
            releasing: None,
            rebuild: Rebuild::Collecting {
                until: now.mono.saturating_add(REBUILD_WINDOW),
            },
            pending_due: BTreeMap::new(),
            maintain: false,
            next_txn: TxnId(1),
            phase: Phase::Idle,
            in_flight: None,
            queue: VecDeque::new(),
            outside: None,
            handed_over: None,
            reclaim: None,
            revisions: Revisions::default(),
            actions: VecDeque::new(),
        };
        master.drive(now);
        master
    }

    /// Returns the current epoch E.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// Returns the system config.
    pub fn config(&self) -> &SystemConfig {
        &self.config
    }

    /// Returns the route policy ([ROUTE-75]).
    pub fn route_policy(&self) -> &RoutePolicy {
        &self.route_policy
    }

    /// Returns the route set.
    pub fn routes(&self) -> &RouteSet {
        &self.routes
    }

    /// Returns the preflight endpoint. The own device's
    /// [`crate::table::DeviceContext`] must list it ([ROUTE-60]).
    pub fn preflight_endpoint(&self) -> &EndpointDecl {
        &self.preflight_endpoint
    }

    /// Returns the master's copy of a device's table.
    pub fn table_copy(&self, device: DeviceId) -> Option<&DeviceTable> {
        self.devices.get(&device).and_then(|e| e.table.as_ref())
    }

    /// Returns true while the rebuild runs: from the start of authority to
    /// the end of the rebuild transaction ([ROUTE-24]).
    pub fn is_rebuilding(&self) -> bool {
        self.rebuild != Rebuild::Done
    }

    /// Returns true when the device is registered and not lost.
    pub fn is_online(&self, device: DeviceId) -> bool {
        self.devices.get(&device).is_some_and(|e| e.online)
    }

    /// Returns true when the master marked the device unsynced.
    pub fn is_unsynced(&self, device: DeviceId) -> bool {
        self.devices.get(&device).is_some_and(|e| e.unsynced)
    }

    /// Returns the next action.
    pub fn poll_action(&mut self) -> Option<MasterAction> {
        self.actions.pop_front()
    }

    /// Returns true while a preflight run is in progress ([ROUTE-71]).
    pub fn is_preflight_running(&self) -> bool {
        self.preflight.run.is_some()
    }

    /// Handles an Announce that the master received on the system's PTP
    /// domain and that failed the Tunnel Announce checks: PF-2, which runs
    /// at all times ([NET-24]).
    pub fn on_foreign_announce(&mut self, now: Now, source: ForeignSource) {
        if self.preflight.foreign.note(now.mono, source) {
            self.revisions.preflight = self.revisions.preflight.wrapping_add(1);
        }
    }

    /// Handles the master's own Status values, which it does not send to
    /// itself: Query kind telemetry lists them ([ROUTE-69]), and a
    /// preflight run uses them (PF-7).
    pub fn on_own_status(&mut self, now: Now, status: Status) {
        if let Some(run) = &mut self.preflight.run {
            run.record(self.own, &status);
        }
        self.repair_sides(now, self.own, &status.protection);
        if let Some(entry) = self.devices.get_mut(&self.own) {
            entry.status = Some((status, now.mono));
            self.revisions.telemetry = self.revisions.telemetry.wrapping_add(1);
        }
    }

    /// Handles the end of the adoption of a queued `AdoptRequest`
    /// ([DISC-18]): on success the device enters the registry with state
    /// `adopting`. The client gets Ack or the Error, and the client queue
    /// goes on ([ROUTE-03]).
    pub fn on_adopted(
        &mut self,
        now: Now,
        ticket: Ticket,
        result: Result<AdoptedDevice, ErrorBody>,
    ) {
        if self.outside != Some(Outside::Adopt(ticket)) {
            return;
        }
        self.outside = None;
        let reply = result.map(|adopted| {
            if !self.devices.contains_key(&adopted.device) {
                self.adopting.insert(adopted.device, adopted);
                self.revisions.devices = self.revisions.devices.wrapping_add(1);
            }
            TxnReply::NO_CHANGE
        });
        self.reply(ticket, reply);
        self.drive(now);
    }

    /// Handles the answer to Release, step 3 of [DISC-34]: Ack, the
    /// device's Error, or `TIMEOUT` with the device. The master removes the
    /// device from the registry either way (step 4) and replies to the
    /// client (step 5).
    pub fn on_released(&mut self, now: Now, ticket: Ticket, result: Result<(), ErrorBody>) {
        let Some(Outside::Release(held, device)) = self.outside else {
            return;
        };
        if held != ticket {
            return;
        }
        self.outside = None;
        self.forget(device);
        self.reply(ticket, result.map(|()| TxnReply::NO_CHANGE));
        self.drive(now);
    }

    fn not_master(&self) -> Result<(), ErrorBody> {
        match self.handed_over {
            None => Ok(()),
            Some(Handover { target, .. }) => Err(ErrorBody::not_master(
                self.devices.get(&target).map(|e| e.profile().control_a()),
            )),
        }
    }

    /// Handles a Register from a device. `epoch` is the envelope epoch.
    /// Returns the reply: Ack, or an Error.
    ///
    /// Implements [DISC-33] (`CAPABILITY` when the system rate is missing),
    /// [ROUTE-12], [ROUTE-55] (endpoint read), [ROUTE-65] (online), the
    /// collect step of [ROUTE-22], and [ROUTE-28] (reconcile after the
    /// window).
    ///
    /// # Errors
    ///
    /// `NOT_MASTER` after a handover, or `CAPABILITY`.
    pub fn on_register(
        &mut self,
        now: Now,
        device: DeviceId,
        epoch: Epoch,
        registration: Registration,
    ) -> Result<(), ErrorBody> {
        self.not_master()?;
        if !registration.capabilities.sample_rates.contains(&self.rate) {
            return Err(ErrorBody::from(ErrorCode::Capability));
        }
        if device == self.own {
            return Ok(());
        }
        self.on_device_epoch(now, epoch);
        // DISC-21: an adopting device is online from its Register.
        self.adopting.remove(&device);
        let entry = self
            .devices
            .entry(device)
            .or_insert_with(|| Entry::new(registration.clone(), now.mono));
        let new_config = entry.endpoints.is_none()
            || entry.registration.config_version != registration.config_version;
        entry.registration = registration;
        entry.online = true;
        entry.last_heard = now.mono;
        if new_config {
            self.read(device, ReadKind::Endpoints);
        }
        self.read(device, ReadKind::Table);
        if self.rebuild == Rebuild::Done {
            self.read(device, ReadKind::Endpoints);
        }
        self.revisions.devices = self.revisions.devices.wrapping_add(1);
        self.drive(now);
        Ok(())
    }

    /// Handles a Status from a device. Returns `StatusAck` key 0: false when
    /// the master has no registration for it or its config version
    /// differs ([ROUTE-64]).
    ///
    /// Also implements [ROUTE-12], [ROUTE-65] (online at the next Status)
    /// and [ROUTE-66] (reconcile when the table version differs or the
    /// device is unsynced, and no transaction with it runs). After the
    /// rebuild, it reads the endpoint list again while the master has none
    /// (all tries of an earlier read failed): an unknown list keeps the
    /// device's routes ([ROUTE-57]) but cannot activate or check them.
    ///
    /// # Errors
    ///
    /// `NOT_MASTER` after a handover.
    pub fn on_status(
        &mut self,
        now: Now,
        device: DeviceId,
        epoch: Epoch,
        status: Status,
    ) -> Result<bool, ErrorBody> {
        self.not_master()?;
        self.on_device_epoch(now, epoch);
        let busy = self.involves(device);
        let rebuilding = self.is_rebuilding();
        let Some(entry) = self.devices.get_mut(&device) else {
            return Ok(false);
        };
        if entry.registration.config_version != status.config_version {
            return Ok(false);
        }
        if !entry.online {
            self.revisions.devices = self.revisions.devices.wrapping_add(1);
        }
        entry.online = true;
        entry.last_heard = now.mono;
        let differs = entry.table.as_ref().map(|t| t.version) != Some(status.table_version);
        if let Some(run) = &mut self.preflight.run {
            run.record(device, &status);
        }
        let protection = status.protection.clone();
        entry.status = Some((status, now.mono));
        self.revisions.telemetry = self.revisions.telemetry.wrapping_add(1);
        let unknown_endpoints = entry.endpoints.is_none();
        if !rebuilding && !busy && (differs || entry.unsynced) && entry.read_table.is_none() {
            self.read(device, ReadKind::Endpoints);
            self.read(device, ReadKind::Table);
        } else if !rebuilding && unknown_endpoints {
            self.read(device, ReadKind::Endpoints);
        }
        self.repair_sides(now, device, &protection);
        self.drive(now);
        Ok(true)
    }

    /// Handles a completed `ReadEndpoints`.
    pub fn on_endpoints(&mut self, now: Now, device: DeviceId, endpoints: Vec<EndpointDecl>) {
        if let Some(entry) = self.devices.get_mut(&device) {
            entry.reading.endpoints = false;
            entry.endpoints = Some(endpoints);
            self.maintain = true;
            self.revisions.endpoints = self.revisions.endpoints.wrapping_add(1);
        }
        self.drive(now);
    }

    /// Handles a completed `ReadTable`. During the rebuild window the table
    /// becomes the master's copy; after it, the master reconciles the
    /// device ([ROUTE-28]) when no transaction runs.
    pub fn on_table(&mut self, now: Now, device: DeviceId, table: DeviceTable) {
        let collecting = matches!(self.rebuild, Rebuild::Collecting { .. });
        if let Some(entry) = self.devices.get_mut(&device) {
            entry.reading.table = false;
            if collecting {
                entry.table = Some(table);
            } else {
                entry.read_table = Some(table);
            }
        }
        self.drive(now);
    }

    /// Handles a failed read. The rebuild goes on without the table; the
    /// next Status of the device starts a reconcile.
    pub fn on_read_failed(&mut self, now: Now, device: DeviceId, kind: ReadKind) {
        if let Some(entry) = self.devices.get_mut(&device) {
            match kind {
                ReadKind::Endpoints => entry.reading.endpoints = false,
                ReadKind::Table => entry.reading.table = false,
            }
        }
        self.drive(now);
    }

    /// Handles an epoch from a device: the envelope epoch of a Register or
    /// Status, or `STALE_EPOCH` key 4. When `e > E`, sets
    /// `E = max(e, E_s) + 1`, stores it, and restarts the rebuild
    /// ([ROUTE-12]).
    pub fn on_device_epoch(&mut self, now: Now, epoch: Epoch) {
        if epoch > self.epoch
            && let Some(next) = epoch.max(self.stored_epoch).checked_next()
        {
            self.raise_epoch(now, next);
        }
    }

    /// Moves to a higher epoch and restarts the rebuild: [ROUTE-12], and
    /// 02 section 7.4 rows 18 and 19 (the clock state machine picks the
    /// epoch). The caller stores the epoch; this method gives
    /// [`MasterAction::StoreEpoch`] too.
    ///
    /// A transaction that is staging stops with no Commit; its client gets
    /// `BUSY`. Devices discard the staged changes when they accept the new
    /// epoch ([ROUTE-10]). A client whose transaction is cancelling gets its
    /// failure. A release whose transaction has committed goes on with step
    /// 3 of [DISC-34]. Transaction IDs restart at 1 ([ROUTE-13]).
    ///
    /// The caller drops every pending Stage, Commit, Cancel and read
    /// request of the old epoch: a late answer for an old transaction would
    /// carry a reused ID, and a device that moved to the new epoch rejects
    /// the old reads. The master sends a table read to every other device
    /// again under the new epoch, and an endpoint read where one was in
    /// flight. A table read that waits for its reconcile is dropped too: the
    /// rebuild reads every table again, and a later Status with another
    /// version starts a new reconcile ([ROUTE-28]).
    pub fn raise_epoch(&mut self, now: Now, epoch: Epoch) {
        if epoch <= self.epoch {
            return;
        }
        self.epoch = epoch;
        self.stored_epoch = self.stored_epoch.max(epoch);
        self.actions.push_back(MasterAction::StoreEpoch(epoch));
        let phase = core::mem::replace(&mut self.phase, Phase::Idle);
        let mut release = None;
        match (self.in_flight.take().map(|flight| flight.origin), phase) {
            (
                Some(Origin::Client(ticket) | Origin::Release { ticket, .. }),
                Phase::Staging { .. },
            ) => self.reply(ticket, Err(ErrorBody::from(ErrorCode::Busy))),
            (
                Some(Origin::Client(ticket) | Origin::Release { ticket, .. }),
                Phase::Cancelling { failure, .. },
            ) => self.reply(ticket, Err(failure)),
            (Some(Origin::Release { ticket, device }), Phase::Committing { .. }) => {
                release = Some((ticket, device));
            }
            (Some(Origin::TestFlows), Phase::Staging { .. } | Phase::Cancelling { .. }) => {
                self.preflight.stop_test_flows = Some(now.mono);
            }
            (Some(Origin::Reclaim(reclaim)), Phase::Staging { .. } | Phase::Cancelling { .. }) => {
                self.reclaim = Some(reclaim);
            }
            _ => {}
        }
        self.next_txn = TxnId(1);
        self.rebuild = Rebuild::Collecting {
            until: now.mono.saturating_add(REBUILD_WINDOW),
        };
        self.pending_due.clear();
        let mut again = Vec::new();
        for (device, entry) in self.devices.iter_mut().filter(|(d, _)| **d != self.own) {
            let endpoints = core::mem::take(&mut entry.reading.endpoints);
            entry.reading.table = false;
            entry.read_table = None;
            again.push((*device, endpoints));
        }
        for (device, endpoints) in again {
            self.read(device, ReadKind::Table);
            if endpoints {
                self.read(device, ReadKind::Endpoints);
            }
        }
        if let Some((ticket, device)) = release {
            self.release_device(ticket, device);
        }
        self.revisions.system = self.revisions.system.wrapping_add(1);
        self.drive(now);
    }

    /// Queues a client request that changes state ([ROUTE-03]). The reply
    /// comes as [`MasterAction::Reply`].
    ///
    /// # Errors
    ///
    /// `NOT_MASTER` after a handover ([ROUTE-20]), and `BUSY` during the
    /// rebuild ([ROUTE-24]), when the queue is full ([ROUTE-03]), and for
    /// `RunPreflight` while a run is in progress ([ROUTE-71]).
    pub fn submit(
        &mut self,
        now: Now,
        ticket: Ticket,
        request: ClientRequest,
    ) -> Result<(), ErrorBody> {
        self.not_master()?;
        let preflight_busy =
            matches!(request, ClientRequest::RunPreflight(_)) && self.is_preflight_running();
        if self.is_rebuilding() || self.queue.len() >= QUEUE_LIMIT || preflight_busy {
            return Err(ErrorBody::from(ErrorCode::Busy));
        }
        self.queue.push_back((ticket, request));
        self.drive(now);
        Ok(())
    }

    /// Handles the final `StageAck` (next offset = total) of a device.
    pub fn on_stage_ack(&mut self, now: Now, device: DeviceId, txn: TxnId) {
        if !self.is_current(txn) {
            return;
        }
        if let Phase::Staging { waiting, .. } = &mut self.phase {
            waiting.remove(&device);
            if waiting.is_empty() {
                self.commit(now);
            }
        }
    }

    /// Handles an Error reply to a Stage chunk (`Some(code)`) or a Stage
    /// request that failed (`None`): the master cancels the transaction
    /// ([ROUTE-48]).
    pub fn on_stage_failed(
        &mut self,
        now: Now,
        device: DeviceId,
        txn: TxnId,
        error: Option<ErrorCode>,
    ) {
        if self.is_current(txn) && matches!(self.phase, Phase::Staging { .. }) {
            let code = error.unwrap_or(ErrorCode::Timeout);
            self.cancel(now, ErrorBody::caused_by(code, device));
        }
    }

    /// Handles a `CommitAck`: records the device's table version `(E, txn)`
    /// ([ROUTE-33]).
    pub fn on_commit_ack(&mut self, now: Now, device: DeviceId, txn: TxnId) {
        if !self.is_current(txn) {
            return;
        }
        let version = TableVersion {
            epoch: self.epoch,
            txn,
        };
        if let Some(table) = self.devices.get_mut(&device).and_then(|e| e.table.as_mut()) {
            table.version = version;
        }
        self.revisions.devices = self.revisions.devices.wrapping_add(1);
        self.commit_answered(now, device);
    }

    /// Handles an Error reply to a Commit, or a Commit that failed: marks
    /// the device unsynced ([ROUTE-48]). When the device is the target of a
    /// handover, the target cannot take the role, so the master takes it
    /// back ([ROUTE-20]).
    pub fn on_commit_failed(&mut self, now: Now, device: DeviceId, txn: TxnId) {
        if !self.is_current(txn) {
            return;
        }
        if let Some(entry) = self.devices.get_mut(&device) {
            entry.unsynced = true;
        }
        if self
            .handed_over
            .is_some_and(|handover| handover.target == device && handover.txn == txn)
        {
            self.reclaim_role();
        }
        self.commit_answered(now, device);
    }

    /// Handles the end of a Cancel: Ack, Error or no response.
    pub fn on_cancel_done(&mut self, now: Now, device: DeviceId, txn: TxnId) {
        if !self.is_current(txn) {
            return;
        }
        if let Phase::Cancelling { waiting, .. } = &mut self.phase {
            waiting.remove(&device);
            if waiting.is_empty() {
                self.finish_failed(now);
            }
        }
    }

    /// Runs the timers: device loss ([ROUTE-65]), the stage timer
    /// ([ROUTE-48]), the end of the rebuild window ([ROUTE-22]), the
    /// pending cleanup ([ROUTE-23]), the end of a handover that did not
    /// happen ([ROUTE-20]), and the preflight timers: the end of the test
    /// flows and of the run, and the PF-2 sources ([ROUTE-71], [NET-23],
    /// [NET-24]).
    pub fn poll(&mut self, now: Now) {
        if self
            .handed_over
            .is_some_and(|handover| handover.deadline <= now.mono)
        {
            self.reclaim_role();
        }
        if self.preflight.foreign.expire(now.mono) {
            self.revisions.preflight = self.revisions.preflight.wrapping_add(1);
        }
        if self
            .preflight
            .run
            .as_ref()
            .is_some_and(|run| run.ends <= now.mono)
        {
            self.finish_preflight();
        }
        for (device, entry) in &mut self.devices {
            if *device != self.own
                && entry.online
                && now.mono.saturating_since(entry.last_heard) >= DEVICE_LOST
            {
                entry.online = false;
                self.revisions.devices = self.revisions.devices.wrapping_add(1);
            }
        }
        if let Phase::Staging {
            deadline, waiting, ..
        } = &self.phase
            && *deadline <= now.mono
        {
            let late = waiting.first().copied().unwrap_or(self.own);
            self.cancel(now, ErrorBody::caused_by(ErrorCode::Timeout, late));
        }
        self.drive(now);
    }

    /// Returns when [`poll`](Self::poll) next has work.
    pub fn next_deadline(&self) -> Option<Instant> {
        let stage = match &self.phase {
            Phase::Staging { deadline, .. } => Some(*deadline),
            _ => None,
        };
        let window = match self.rebuild {
            Rebuild::Collecting { until } => Some(until),
            _ => None,
        };
        let lost = self
            .devices
            .iter()
            .filter(|(d, e)| **d != self.own && e.online)
            .map(|(_, e)| e.last_heard.saturating_add(DEVICE_LOST));
        // The cleanup waits for the transaction in flight; its due time
        // must not keep the caller polling until then.
        let cleanup = self
            .pending_due
            .values()
            .min()
            .copied()
            .filter(|_| self.phase == Phase::Idle && self.in_flight.is_none());
        let handover = self.handed_over.map(|handover| handover.deadline);
        [
            stage,
            window,
            cleanup,
            handover,
            self.preflight.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .chain(lost)
        .min()
    }

    /// Starts the next piece of work while no transaction runs: the
    /// rebuild, the end of a handover that did not happen, reconciles, the
    /// pending cleanup, the end of the preflight test flows, endpoint
    /// maintenance, then queued client requests. A client request that runs
    /// outside the master holds the queue ([ROUTE-03]).
    fn drive(&mut self, now: Now) {
        while self.phase == Phase::Idle && self.in_flight.is_none() {
            if self.handed_over.is_some() {
                let rejection = self.not_master().err();
                while let Some((ticket, _)) = self.queue.pop_front() {
                    if let Some(rejection) = &rejection {
                        self.reply(ticket, Err(rejection.clone()));
                    }
                }
                return;
            }
            let started = match self.rebuild {
                Rebuild::Collecting { until } => {
                    if now.mono < until || self.reads_pending() {
                        return;
                    }
                    self.run_rebuild(now)
                }
                Rebuild::Committing => return,
                Rebuild::Done => {
                    if let Some(reclaim) = self.reclaim.take() {
                        self.run_reclaim(now, reclaim)
                    } else if let Some(device) = self.next_reconcile() {
                        self.run_reconcile(now, device)
                    } else if self.pending_due.values().any(|due| *due <= now.mono) {
                        self.run_cleanup(now)
                    } else if self
                        .preflight
                        .stop_test_flows
                        .is_some_and(|due| due <= now.mono)
                    {
                        self.run_stop_test_flows(now)
                    } else if core::mem::take(&mut self.maintain) {
                        self.run_maintenance(now)
                    } else if self.outside.is_some() {
                        return;
                    } else if let Some((ticket, request)) = self.queue.pop_front() {
                        self.run_request(now, ticket, request);
                        false
                    } else {
                        return;
                    }
                }
            };
            if started {
                return;
            }
        }
    }

    /// The end of a preflight run: evaluates its checks ([NET-23]).
    fn finish_preflight(&mut self) {
        let Some(run) = self.preflight.run.take() else {
            return;
        };
        let profiles = self.profiles();
        let tables: BTreeMap<DeviceId, DeviceTable> = self
            .devices
            .iter()
            .filter_map(|(d, e)| Some((*d, e.table.clone()?)))
            .collect();
        let results = run.evaluate(&preflight::Context {
            master: self.own,
            config: &self.config,
            rate: self.rate,
            profiles: &profiles,
            tables: &tables,
        });
        self.preflight.results = results;
        self.revisions.preflight = self.revisions.preflight.wrapping_add(1);
    }

    /// Ends a committed handover that did not happen ([ROUTE-20]): the
    /// master answers requests again, marks the target unsynced so that its
    /// next Status reconciles it, and queues the transaction that gives its
    /// own device the master role back.
    fn reclaim_role(&mut self) {
        let Some(Handover { target, .. }) = self.handed_over.take() else {
            return;
        };
        if let Some(entry) = self.devices.get_mut(&target) {
            entry.unsynced = true;
        }
        self.reclaim = Some(Reclaim::WithTarget(target));
        self.revisions.system = self.revisions.system.wrapping_add(1);
    }

    fn reads_pending(&self) -> bool {
        self.devices
            .values()
            .any(|e| e.reading.table || e.reading.endpoints)
    }

    fn next_reconcile(&self) -> Option<DeviceId> {
        self.devices
            .iter()
            .find(|(_, e)| e.read_table.is_some())
            .map(|(d, _)| *d)
    }

    fn read(&mut self, device: DeviceId, kind: ReadKind) {
        let Some(entry) = self.devices.get_mut(&device) else {
            return;
        };
        let flag = match kind {
            ReadKind::Endpoints => &mut entry.reading.endpoints,
            ReadKind::Table => &mut entry.reading.table,
        };
        if !core::mem::replace(flag, true) {
            self.actions.push_back(match kind {
                ReadKind::Endpoints => MasterAction::ReadEndpoints(device),
                ReadKind::Table => MasterAction::ReadTable(device),
            });
        }
    }

    fn reply(&mut self, ticket: Ticket, result: Result<TxnReply, ErrorBody>) {
        self.actions
            .push_back(MasterAction::Reply { ticket, result });
    }
}

/// Adds `other` to `changes`, device by device.
fn merge(changes: &mut Changes, other: Changes) {
    for (device, change) in other {
        changes.entry(device).or_default().merge(change);
    }
}
