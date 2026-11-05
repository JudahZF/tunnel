//! Device tables: the stage order, stage validation, and the stored table.
//!
//! # Persistence ([ROUTE-30], [ROUTE-31], [ROUTE-32])
//!
//! The routing items that a device stores are:
//!
//! - the committed table, as the deterministic CBOR `device-table`
//!   (`tunnel_types::cbor::encode(&table)`). It holds the clock role
//!   (priority1, priority2), the system config, the route policy and the
//!   protected groups too. The device writes
//!   it within 1 s after each commit ([`crate::device::DeviceOutput::Commit`]),
//!   and on each clock role change of the clock state machine;
//! - `E_acc`, as a 32-bit number, before the first response to a master
//!   command of a new epoch ([`crate::device::DeviceOutput::StoreAcceptedEpoch`]).
//!
//! The device writes each item atomically: old or new, never a mix
//! ([ROUTE-31], [PROF-20]). At boot it restores the table with
//! [`restore_table`]. System membership, `E_s`, the master addresses and
//! the device ID belong to adoption (06) and PTP (02).

use alloc::collections::btree_map::Entry;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use tunnel_types::cbor;
use tunnel_types::{
    Capabilities, Change, ChannelRef, ClockRole, DeviceTable, EndpointDecl, EndpointId,
    EndpointKind, ErrorCode, FlowId, FlowRx, FlowTx, Generation, GroupId, PacketTime,
    ProtectGroups, ProtectRef, RoutePolicy, SampleRate, Side, StageChanges, SystemConfig,
    TableVersion,
};

/// The changes of one device in one transaction, keyed so that each flow
/// and endpoint has at most one change of each kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceChanges {
    /// `[4, endpoint, active]`.
    pub active: BTreeMap<EndpointId, bool>,
    /// `[1, flow-id]`.
    pub remove_tx: BTreeSet<FlowId>,
    /// `[3, flow-id]`.
    pub remove_rx: BTreeSet<FlowId>,
    /// `[0, flow-tx]`.
    pub put_tx: BTreeMap<FlowId, FlowTx>,
    /// `[2, flow-rx]`.
    pub put_rx: BTreeMap<FlowId, FlowRx>,
    /// `[5, clock-role]`.
    pub clock_role: Option<ClockRole>,
    /// `[6, system-config]`.
    pub system_config: Option<SystemConfig>,
    /// `[7, route-policy / null]`.
    pub route_policy: Option<RoutePolicy>,
    /// `[8, [* protect-group]]`.
    pub protection: Option<ProtectGroups>,
}

impl DeviceChanges {
    /// Returns true when there is no change.
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
            && self.remove_tx.is_empty()
            && self.remove_rx.is_empty()
            && self.put_tx.is_empty()
            && self.put_rx.is_empty()
            && self.clock_role.is_none()
            && self.system_config.is_none()
            && self.route_policy.is_none()
            && self.protection.is_none()
    }

    /// Adds `other`. A later value for the same key wins.
    pub fn merge(&mut self, other: Self) {
        self.active.extend(other.active);
        self.remove_tx.extend(other.remove_tx);
        self.remove_rx.extend(other.remove_rx);
        self.put_tx.extend(other.put_tx);
        self.put_rx.extend(other.put_rx);
        self.clock_role = other.clock_role.or(self.clock_role);
        self.system_config = other.system_config.or(self.system_config);
        if other.route_policy.is_some() {
            self.route_policy = other.route_policy;
        }
        if other.protection.is_some() {
            self.protection = other.protection;
        }
    }

    /// Returns the changes in the order of [ROUTE-47]: `[4]` endpoint
    /// active changes, `[1]` and `[3]` removes, `[0]` and `[2]` puts, `[5]`
    /// clock role, `[6]` system config, `[7]` route policy, `[8]` protected
    /// groups.
    ///
    /// Inside a group the order is: by endpoint ID; `[1]` then `[3]`, each
    /// by flow ID; `[0]` then `[2]`, each by flow ID. ROUTE-47 leaves that
    /// order open; this one is deterministic.
    pub fn ordered(&self) -> impl Iterator<Item = Change> + '_ {
        let active = self.active.iter().map(|(e, a)| Change::SetActive(*e, *a));
        let remove_tx = self.remove_tx.iter().map(|id| Change::RemoveTx(*id));
        let remove_rx = self.remove_rx.iter().map(|id| Change::RemoveRx(*id));
        let put_tx = self.put_tx.values().cloned().map(Change::PutTx);
        let put_rx = self.put_rx.values().cloned().map(Change::PutRx);
        active
            .chain(remove_tx)
            .chain(remove_rx)
            .chain(put_tx)
            .chain(put_rx)
            .chain(self.clock_role.map(Change::SetClockRole))
            .chain(self.system_config.map(Change::SetSystemConfig))
            .chain(self.route_policy.clone().map(Change::SetRoutePolicy))
            .chain(self.protection.clone().map(Change::SetProtection))
    }

    /// Returns the `stage-changes` value of [ROUTE-47], or `None` when there
    /// is no change (`stage-changes` is `[+ change]`).
    pub fn to_stage_changes(&self) -> Option<StageChanges> {
        let list: Vec<Change> = self.ordered().collect();
        (!list.is_empty()).then_some(StageChanges(list))
    }

    /// Applies the changes in [ROUTE-47] order to a table, with no checks.
    /// The master uses it for its copies; devices use [`validate_stage`].
    pub fn apply(&self, table: &mut DeviceTable) {
        for change in self.ordered() {
            apply_change(table, change);
        }
    }
}

/// Applies one change to a table. Returns false for a remove of a flow ID
/// that is not in the table. Tables keep TX and RX halves in flow ID order
/// and active endpoints in endpoint ID order.
pub(crate) fn apply_change(table: &mut DeviceTable, change: Change) -> bool {
    match change {
        Change::PutTx(tx) => put_sorted(&mut table.tx, tx, |t| t.id),
        Change::PutRx(rx) => put_sorted(&mut table.rx, rx, |r| r.id),
        Change::RemoveTx(id) => return remove_sorted(&mut table.tx, id, |t| t.id),
        Change::RemoveRx(id) => return remove_sorted(&mut table.rx, id, |r| r.id),
        Change::SetActive(endpoint, active) => {
            match (table.active_endpoints.binary_search(&endpoint), active) {
                (Err(at), true) => table.active_endpoints.insert(at, endpoint),
                (Ok(at), false) => {
                    table.active_endpoints.remove(at);
                }
                _ => {}
            }
        }
        Change::SetClockRole(role) => table.clock_role = role,
        Change::SetSystemConfig(config) => table.system_config = config,
        Change::SetRoutePolicy(policy) => table.route_policy = policy,
        Change::SetProtection(groups) => table.protection = groups,
    }
    true
}

fn put_sorted<T>(list: &mut Vec<T>, item: T, id: impl Fn(&T) -> FlowId) {
    match list.binary_search_by_key(&id(&item), &id) {
        Ok(at) => list[at] = item,
        Err(at) => list.insert(at, item),
    }
}

fn remove_sorted<T>(list: &mut Vec<T>, flow: FlowId, id: impl Fn(&T) -> FlowId) -> bool {
    match list.binary_search_by_key(&flow, id) {
        Ok(at) => {
            list.remove(at);
            true
        }
        Err(_) => false,
    }
}

/// What a device knows about itself when it validates a stage
/// ([ROUTE-52]).
#[derive(Clone, Copy, Debug)]
pub struct DeviceContext<'a> {
    /// The device's capabilities.
    pub capabilities: &'a Capabilities,
    /// True when the device has a path B interface.
    pub has_path_b: bool,
    /// The endpoints that the device declares. The master's own device
    /// also lists its preflight endpoint ([ROUTE-60]).
    pub endpoints: &'a [EndpointDecl],
    /// The most samples per channel that the device can hold for one RX
    /// flow: L + 2 × N must fit ([TIME-45]). At least
    /// [`required_rx_buffer`] ([PROF-05]).
    pub rx_buffer_samples: u32,
    /// The largest encoded `device-table` that the device can hold, in
    /// bytes.
    pub max_table_bytes: usize,
}

/// Returns the smallest RX buffer, in samples per channel, that [PROF-05]
/// allows: a host-class latency of 2 ms plus 2 × 24 samples ([TIME-45]).
/// A device cannot tell the class of an RX half, so it sizes every buffer
/// for the larger class.
pub const fn required_rx_buffer(rate: SampleRate) -> u32 {
    rate.hz() / 500 + 2 * 24
}

/// A failed stage validation. The variants are the rows of the [ROUTE-52]
/// table, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StageError {
    /// A remove names a flow ID that is not in the table.
    #[error("flow {0} is not in the table")]
    UnknownFlow(FlowId),
    /// `[4]` names an endpoint that the device does not declare.
    #[error("endpoint {0} is not declared")]
    UnknownEndpoint(EndpointId),
    /// A packet time is not declared, or path B is used without A/B
    /// support or a path B interface ([AB-03]).
    #[error("packet time or path B is not supported")]
    Capability,
    /// A channel, sink, endpoint or map position is wrong.
    #[error("bad channel or endpoint reference")]
    BadReference,
    /// A channel, destination, flow count or buffer limit is exceeded.
    #[error("limit exceeded")]
    Limit,
    /// A put has a wrong generation.
    #[error("bad generation for flow {0}")]
    BadGeneration(FlowId),
    /// A clock role is not valid for the device ([TIME-17]).
    #[error("clock role is not valid for this device")]
    ClockRole,
    /// The result table does not fit in memory.
    #[error("table is too large")]
    TooLarge,
}

impl StageError {
    /// Returns the error code for the Error reply.
    pub const fn code(self) -> ErrorCode {
        match self {
            Self::UnknownFlow(_) => ErrorCode::UnknownFlow,
            Self::UnknownEndpoint(_) => ErrorCode::UnknownEndpoint,
            Self::Capability | Self::ClockRole => ErrorCode::Capability,
            Self::BadReference => ErrorCode::BadReference,
            Self::Limit => ErrorCode::Limit,
            Self::BadGeneration(_) => ErrorCode::BadGeneration,
            Self::TooLarge => ErrorCode::TooLarge,
        }
    }

    /// The row of the ROUTE-52 table.
    const fn row(self) -> u8 {
        match self {
            Self::UnknownFlow(_) => 1,
            Self::UnknownEndpoint(_) => 2,
            Self::Capability => 3,
            Self::BadReference => 4,
            Self::Limit => 5,
            Self::BadGeneration(_) => 6,
            Self::ClockRole => 7,
            Self::TooLarge => 8,
        }
    }
}

/// Keeps the error of the earliest ROUTE-52 row, and the first one found
/// in that row.
#[derive(Default)]
struct FirstError(Option<StageError>);

impl FirstError {
    fn note(&mut self, error: StageError) {
        if self.0.is_none_or(|first| error.row() < first.row()) {
            self.0 = Some(error);
        }
    }
}

/// Validates a stage and returns the result table. The result keeps the
/// committed table version; the swap sets the new one.
///
/// Applies `changes` in list order to a copy of `committed` ([ROUTE-47]),
/// then checks the result. Implements [ROUTE-52] and reports the error of
/// the earliest row in its table. Also implements [TIME-17] (clock roles),
/// [AB-03] (path B) and [WIRE-15] (channels per flow).
///
/// Reading of ROUTE-52 used here: "an existing flow ID" is one in the
/// working copy when the put applies. So a remove and a put of the same ID
/// in one stage make a new flow, with any generation. `[4, e, false]` is
/// valid for any endpoint ID (row 2). An RX put that replaces a half of
/// `committed` needs the buffer of both layouts (row 5, [TIME-45]).
///
/// # Errors
///
/// The [`StageError`] of the earliest failed row.
pub fn validate_stage(
    committed: &DeviceTable,
    changes: &[Change],
    ctx: &DeviceContext<'_>,
) -> Result<DeviceTable, StageError> {
    let mut first = FirstError::default();
    let mut table = committed.clone();
    for change in changes {
        match change {
            Change::RemoveTx(id) | Change::RemoveRx(id) => {
                if !apply_change(&mut table, change.clone()) {
                    first.note(StageError::UnknownFlow(*id));
                }
                continue;
            }
            // Row 2: `[4, e, false]` is valid for any endpoint ID.
            Change::SetActive(endpoint, true) => {
                if !ctx.endpoints.iter().any(|d| d.id == *endpoint) {
                    first.note(StageError::UnknownEndpoint(*endpoint));
                }
            }
            // ROUTE-81 and ROUTE-85: a device stores the route policy and
            // the protected groups and does not check them; row 8 bounds
            // their size.
            Change::SetActive(_, false)
            | Change::SetSystemConfig(_)
            | Change::SetRoutePolicy(_)
            | Change::SetProtection(_) => {}
            Change::PutTx(tx) => {
                if let Ok(at) = table.tx.binary_search_by_key(&tx.id, |t| t.id) {
                    let old = &table.tx[at];
                    if !generation_ok(old.generation, tx.generation, old.channels != tx.channels) {
                        first.note(StageError::BadGeneration(tx.id));
                    }
                }
            }
            Change::PutRx(rx) => {
                if let Ok(at) = table.rx.binary_search_by_key(&rx.id, |r| r.id) {
                    let old = &table.rx[at];
                    let resized = old.channel_count != rx.channel_count;
                    if !generation_ok(old.generation, rx.generation, resized) {
                        first.note(StageError::BadGeneration(rx.id));
                    }
                }
            }
            Change::SetClockRole(role) => {
                if !clock_role_ok(*role, ctx.capabilities.master_capable) {
                    first.note(StageError::ClockRole);
                }
            }
        }
        apply_change(&mut table, change.clone());
    }

    if let Err(error) = check_capability(&table, ctx) {
        first.note(error);
    }
    if let Err(error) = check_references(&table, ctx) {
        first.note(error);
    }
    if let Err(error) = check_limits(committed, &table, ctx) {
        first.note(error);
    }
    if first.0.is_none() && cbor::encode(&table).len() > ctx.max_table_bytes {
        first.note(StageError::TooLarge);
    }
    match first.0 {
        Some(error) => Err(error),
        None => Ok(table),
    }
}

/// The generation rule of ROUTE-52 row 6: the old generation or old + 1
/// (mod 2^16), and not the old one when the layout changes.
pub(crate) fn generation_ok(old: Generation, new: Generation, layout_changed: bool) -> bool {
    (new == old && !layout_changed) || new == old.wrapping_next()
}

/// ROUTE-52 row 7 and [TIME-17]: priority1 1, 2 or 128 on a master-capable
/// device, else 255. Any priority2 is valid.
fn clock_role_ok(role: ClockRole, master_capable: bool) -> bool {
    if master_capable {
        matches!(
            role.priority1,
            ClockRole::PRIORITY1_MASTER
                | ClockRole::PRIORITY1_BACKUP
                | ClockRole::PRIORITY1_MASTER_CAPABLE
        )
    } else {
        role.priority1 == ClockRole::PRIORITY1_NOT_MASTER_CAPABLE
    }
}

/// ROUTE-52 row 3, with the protected-flow checks of [AB-24]: a protected
/// RX half needs capabilities key 12, a protected TX half key 13. Every
/// half of this library is audio, so the essence check holds.
fn check_capability(table: &DeviceTable, ctx: &DeviceContext<'_>) -> Result<(), StageError> {
    let declared = &ctx.capabilities.packet_times;
    let packet_times_ok = table
        .tx
        .iter()
        .map(|t| &t.packet_time)
        .chain(table.rx.iter().map(|r| &r.packet_time))
        .all(|n| declared.contains(n));
    let ab_ok = ctx.capabilities.ab && ctx.has_path_b;
    let uses_b = table
        .tx
        .iter()
        .any(|t| t.ab || t.destinations.iter().any(|d| d.b.is_some()))
        || table.rx.iter().any(|r| r.group_b.is_some());
    let protected_ok = (ctx.capabilities.protected_receive
        || table.rx.iter().all(|r| r.protect.is_none()))
        && (ctx.capabilities.protected_send || table.tx.iter().all(|t| !t.protected));
    if packet_times_ok && (ab_ok || !uses_b) && protected_ok {
        Ok(())
    } else {
        Err(StageError::Capability)
    }
}

/// ROUTE-52 row 4, with the protected-flow rows: a sink may be mapped once
/// in a main and once in a backup RX half of one group, and must then be in
/// both; the RX halves of one group have one packet time and one declared
/// latency (03 AB-23).
fn check_references(table: &DeviceTable, ctx: &DeviceContext<'_>) -> Result<(), StageError> {
    let fits = |channel: &ChannelRef, kind: EndpointKind| {
        table
            .active_endpoints
            .binary_search(&channel.endpoint)
            .is_ok()
            && ctx.endpoints.iter().any(|d| {
                d.id == channel.endpoint && d.kind == kind && channel.channel < d.channel_count
            })
    };
    let tx_ok = table
        .tx
        .iter()
        .flat_map(|t| &t.channels)
        .all(|c| fits(c, EndpointKind::Source));
    // For each sink: its group, if protected, and the roles that map it.
    let mut sinks: BTreeMap<ChannelRef, (Option<GroupId>, [bool; 2])> = BTreeMap::new();
    let mut timing: BTreeMap<GroupId, (PacketTime, u32)> = BTreeMap::new();
    let rx_ok = table.rx.iter().all(|r| {
        let group = r.protect.map(ProtectRef::group);
        let role = r
            .protect
            .map_or(0, |p| usize::from(p.side() == Side::Backup));
        let same_timing = group.is_none_or(|g| {
            *timing
                .entry(g)
                .or_insert((r.packet_time, r.declared_latency))
                == (r.packet_time, r.declared_latency)
        });
        same_timing
            && r.map.iter().all(|m| {
                let mapped = match sinks.entry(m.sink) {
                    Entry::Vacant(entry) => {
                        let mut roles = [false; 2];
                        roles[role] = true;
                        entry.insert((group, roles));
                        true
                    }
                    // A second map of the sink: only the other role of the
                    // same group.
                    Entry::Occupied(mut entry) => {
                        let (held, roles) = entry.get_mut();
                        group.is_some()
                            && *held == group
                            && !core::mem::replace(&mut roles[role], true)
                    }
                };
                m.position < r.channel_count && fits(&m.sink, EndpointKind::Sink) && mapped
            })
    });
    let paired = sinks
        .values()
        .all(|(group, roles)| group.is_none() || roles == &[true, true]);
    if tx_ok && rx_ok && paired {
        Ok(())
    } else {
        Err(StageError::BadReference)
    }
}

/// ROUTE-52 row 5 and [WIRE-15]. An RX half that replaces one of the
/// `committed` table needs the largest L of both layouts plus 2 × the
/// largest N of both ([TIME-45]).
fn check_limits(
    committed: &DeviceTable,
    table: &DeviceTable,
    ctx: &DeviceContext<'_>,
) -> Result<(), StageError> {
    let caps = ctx.capabilities;
    let tx_ok = table.tx.iter().all(|t| {
        let multicast = t.destinations.iter().any(|d| d.a.ip().is_multicast());
        let destinations_ok = if multicast {
            t.destinations.len() == 1
        } else {
            t.destinations.len() <= usize::from(caps.max_unicast_destinations)
        };
        (1..=usize::from(t.packet_time.max_channels())).contains(&t.channels.len())
            && destinations_ok
    });
    let rx_ok = table.rx.iter().all(|r| {
        let old = committed
            .rx
            .binary_search_by_key(&r.id, |old| old.id)
            .ok()
            .map(|at| &committed.rx[at]);
        let (latency, samples) = old.into_iter().fold(
            (r.declared_latency, r.packet_time.samples()),
            |(latency, samples), old| {
                (
                    latency.max(old.declared_latency),
                    samples.max(old.packet_time.samples()),
                )
            },
        );
        let buffer = u64::from(latency) + 2 * u64::from(samples);
        (1..=r.packet_time.max_channels()).contains(&r.channel_count)
            && buffer <= u64::from(ctx.rx_buffer_samples)
    });
    if tx_ok
        && rx_ok
        && table.tx.len() <= usize::from(caps.max_tx_flows)
        && table.rx.len() <= usize::from(caps.max_rx_flows)
    {
        Ok(())
    } else {
        Err(StageError::Limit)
    }
}

/// Returns the table of a device with no stored table, or whose stored
/// table fails its check ([PROF-24]): version `[0, 0]`, no flows, no
/// active endpoints, priority1 128 (255 when not master-capable), priority2
/// 128, the default system config for the rate ([DISC-23]), and no route
/// policy.
pub fn empty_table(rate: SampleRate, master_capable: bool) -> DeviceTable {
    DeviceTable {
        version: TableVersion::default(),
        tx: Vec::new(),
        rx: Vec::new(),
        active_endpoints: Vec::new(),
        clock_role: ClockRole {
            priority1: if master_capable {
                ClockRole::PRIORITY1_MASTER_CAPABLE
            } else {
                ClockRole::PRIORITY1_NOT_MASTER_CAPABLE
            },
            priority2: ClockRole::PRIORITY2_DEFAULT,
        },
        system_config: SystemConfig::defaults(rate),
        route_policy: RoutePolicy::Open,
        protection: ProtectGroups::none(),
    }
}

/// Restores the committed table at boot (step 2 of [ROUTE-32]).
///
/// `stored` is the stored `device-table` bytes, or `None` when there are
/// none. A record that does not decode gives [`empty_table`] ([PROF-24]).
/// A stored priority1 of 1 becomes 128 ([TIME-19]); a device that is not
/// master-capable always gets 255. The caller stores the result again
/// when it differs from what it read.
pub fn restore_table(stored: Option<&[u8]>, rate: SampleRate, master_capable: bool) -> DeviceTable {
    let mut table = stored
        .and_then(|bytes| cbor::decode::<DeviceTable>(bytes).ok())
        .unwrap_or_else(|| empty_table(rate, master_capable));
    if !master_capable {
        table.clock_role.priority1 = ClockRole::PRIORITY1_NOT_MASTER_CAPABLE;
    } else if table.clock_role.priority1 == ClockRole::PRIORITY1_MASTER {
        table.clock_role.priority1 = ClockRole::PRIORITY1_MASTER_CAPABLE;
    }
    table
}
