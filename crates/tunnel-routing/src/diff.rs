//! The diff, flow IDs and multicast groups (05 section 8.5).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::net::Ipv4Addr;

use tunnel_types::{
    Destination, DeviceId, FlowId, FlowRx, FlowTx, Generation, GroupId, MulticastRange, Side,
    SystemConfig,
};

use crate::build::{
    AssignedFlow, Delivery, FlowKind, PlanError, PlannedFlow, Protection, Topology, build,
};
use crate::routes::RouteSet;
use crate::table::DeviceChanges;

/// The changes of one transaction, per device.
pub type Changes = BTreeMap<DeviceId, DeviceChanges>;

/// A current flow: a TX half with its paired RX halves (05 section 8.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentFlow {
    /// The sending device.
    pub sender: DeviceId,
    /// The TX half.
    pub tx: FlowTx,
    /// The paired RX halves, by receiving device.
    pub receivers: BTreeMap<DeviceId, FlowRx>,
    /// Unicast destinations of `tx` whose address is not the path A media
    /// address of a registered device: pending, not orphan ([ROUTE-25]).
    /// The diff keeps them in the TX half ([ROUTE-23]).
    pub pending_destinations: Vec<Destination>,
}

impl CurrentFlow {
    /// Returns the multicast group, or `None` for a unicast flow.
    pub fn group(&self) -> Option<Ipv4Addr> {
        tx_group(&self.tx)
    }

    /// Returns the group and role of a protected flow, from `flow-rx` key
    /// 10 of its RX halves ([ROUTE-88]); `None` for a normal flow.
    pub fn protect(&self) -> Option<(GroupId, Side)> {
        self.receivers
            .values()
            .find_map(|rx| rx.protect)
            .map(|p| (p.group(), p.side()))
    }

    /// Returns unicast or multicast.
    pub fn kind(&self) -> FlowKind {
        match self.group() {
            Some(_) => FlowKind::Multicast,
            None => FlowKind::Unicast,
        }
    }
}

/// Returns the multicast group of a TX half: the path A address of its
/// destination when that address is multicast.
pub(crate) fn tx_group(tx: &FlowTx) -> Option<Ipv4Addr> {
    tx.destinations
        .first()
        .map(|d| *d.a.ip())
        .filter(Ipv4Addr::is_multicast)
}

/// The master's flow ID and multicast group state ([ROUTE-27],
/// [ROUTE-44], [ROUTE-45]). The flow IDs and groups of current flows are
/// always in use; the reserved sets add pending halves and preflight test
/// flows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allocator {
    /// The next value of the flow ID counter.
    pub next_flow_id: FlowId,
    /// Flow IDs in use that are not in current flows.
    pub reserved_flow_ids: BTreeSet<FlowId>,
    /// Multicast groups in use that are not in current flows.
    pub reserved_groups: BTreeSet<Ipv4Addr>,
}

impl Default for Allocator {
    fn default() -> Self {
        Self {
            next_flow_id: FlowId::MIN,
            reserved_flow_ids: BTreeSet::new(),
            reserved_groups: BTreeSet::new(),
        }
    }
}

/// Allocates a flow ID as [ROUTE-44] says: the next value of the counter
/// that is not in use. [`FlowId`] cannot hold 0, and the counter wraps from
/// 2^32 − 1 to 1.
fn allocate_flow_id(next: &mut FlowId, in_use: &BTreeSet<FlowId>) -> Result<FlowId, PlanError> {
    let mut id = *next;
    // At most `in_use.len()` IDs can be skipped before a free one.
    for _ in 0..=in_use.len() {
        if !in_use.contains(&id) {
            *next = id.wrapping_next();
            return Ok(id);
        }
        id = id.wrapping_next();
    }
    Err(PlanError::NoFlowId)
}

/// The low 23 bits of a group, which select its Ethernet multicast address.
const ETHERNET_GROUP_BITS: u32 = 0x007f_ffff;

/// Allocates a multicast group as [ROUTE-45] says: the lowest address of
/// the range, not its first or last address, whose low 23 bits differ from
/// those of every group in use ([WIRE-18]).
fn allocate_group(
    range: MulticastRange,
    in_use: &BTreeSet<Ipv4Addr>,
) -> Result<Ipv4Addr, PlanError> {
    let taken: BTreeSet<u32> = in_use
        .iter()
        .map(|g| u32::from(*g) & ETHERNET_GROUP_BITS)
        .collect();
    let first = u32::from(range.first());
    let last = u32::from(range.last());
    (first.saturating_add(1)..last)
        .find(|a| !taken.contains(&(a & ETHERNET_GROUP_BITS)))
        .map(Ipv4Addr::from)
        .ok_or(PlanError::NoGroup)
}

/// The result of [`diff()`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowDiff {
    /// The planned flows with their IDs, generations and groups, in build
    /// order. These are the current flows after the transaction.
    pub flows: Vec<AssignedFlow>,
    /// The flow changes per device ([ROUTE-43]).
    pub changes: Changes,
    /// IDs of the flows that are new or get a put. [NET-21] checks these.
    pub updated: BTreeSet<FlowId>,
    /// The flow ID counter after the allocations. The caller keeps it only
    /// when it runs the transaction.
    pub next_flow_id: FlowId,
}

/// True when a current flow has the sender, kind, AB flag and packet time
/// of a planned flow. Both passes of [ROUTE-42] need this.
fn same_shape(p: &PlannedFlow, f: &CurrentFlow) -> bool {
    f.sender == p.sender
        && f.kind() == p.kind
        && f.tx.ab == p.ab
        && f.tx.packet_time == p.packet_time
        && f.protect() == p.protect.map(|r| (r.group(), r.side()))
}

/// The number of receivers that a planned and a current flow share.
fn common_receivers(p: &PlannedFlow, f: &CurrentFlow) -> usize {
    p.receivers
        .iter()
        .filter(|r| f.receivers.contains_key(&r.device))
        .count()
}

/// How a planned flow matched a current flow ([ROUTE-42]). Holds the index
/// of the current flow.
#[derive(Clone, Copy)]
enum Match {
    /// Pass 1: the same channel list. Keeps ID, generation and group.
    Layout(usize),
    /// Pass 2: the same receiver set. Keeps ID and group; generation + 1.
    Receivers(usize),
}

impl Match {
    const fn index(self) -> usize {
        match self {
            Self::Layout(i) | Self::Receivers(i) => i,
        }
    }
}

/// The two passes of [ROUTE-42], in build order. Each current flow matches
/// at most one planned flow.
fn match_flows(planned: &[PlannedFlow], current: &[CurrentFlow]) -> Vec<Option<Match>> {
    let mut taken = vec![false; current.len()];
    let mut matches: Vec<Option<Match>> = vec![None; planned.len()];
    for (p, slot) in planned.iter().zip(&mut matches) {
        let best = current
            .iter()
            .enumerate()
            .filter(|&(i, f)| !taken[i] && same_shape(p, f) && f.tx.channels == p.channels)
            .max_by_key(|&(_, f)| (common_receivers(p, f), Reverse(f.tx.id)));
        if let Some((i, _)) = best {
            taken[i] = true;
            *slot = Some(Match::Layout(i));
        }
    }
    for (p, slot) in planned.iter().zip(&mut matches) {
        if slot.is_some() {
            continue;
        }
        let best = current
            .iter()
            .enumerate()
            .filter(|&(i, f)| !taken[i] && same_shape(p, f) && p.same_receivers(f.receivers.keys()))
            .min_by_key(|&(_, f)| f.tx.id);
        if let Some((i, _)) = best {
            taken[i] = true;
            *slot = Some(Match::Receivers(i));
        }
    }
    matches
}

/// Gives each planned flow its flow ID, generation and group: from the
/// matched current flow ([ROUTE-42]), or new ones ([ROUTE-44],
/// [ROUTE-45]).
fn assign(
    planned: Vec<PlannedFlow>,
    matches: &[Option<Match>],
    current: &[CurrentFlow],
    range: MulticastRange,
    allocator: &Allocator,
) -> Result<(Vec<AssignedFlow>, FlowId), PlanError> {
    let mut ids_in_use: BTreeSet<FlowId> = allocator.reserved_flow_ids.clone();
    ids_in_use.extend(current.iter().map(|f| f.tx.id));
    let mut groups_in_use: BTreeSet<Ipv4Addr> = allocator.reserved_groups.clone();
    groups_in_use.extend(current.iter().filter_map(CurrentFlow::group));
    let mut next_flow_id = allocator.next_flow_id;

    let mut flows = Vec::with_capacity(planned.len());
    for (flow, m) in planned.into_iter().zip(matches) {
        let (id, generation, delivery) = if let Some(found) = *m {
            let f = &current[found.index()];
            let generation = match found {
                Match::Layout(_) => f.tx.generation,
                Match::Receivers(_) => f.tx.generation.wrapping_next(),
            };
            let delivery = f
                .group()
                .map_or(Delivery::Unicast, |group| Delivery::Multicast { group });
            (f.tx.id, generation, delivery)
        } else {
            let id = allocate_flow_id(&mut next_flow_id, &ids_in_use)?;
            ids_in_use.insert(id);
            let delivery = match flow.kind {
                FlowKind::Unicast => Delivery::Unicast,
                FlowKind::Multicast => {
                    let group = allocate_group(range, &groups_in_use)?;
                    groups_in_use.insert(group);
                    Delivery::Multicast { group }
                }
            };
            (id, Generation(0), delivery)
        };
        flows.push(AssignedFlow {
            flow,
            id,
            generation,
            delivery,
        });
    }
    Ok((flows, next_flow_id))
}

/// Matches planned flows to current flows, assigns flow IDs, generations
/// and groups, and lists the changes.
///
/// Implements [ROUTE-42] (two passes, in build order), [ROUTE-43] (the
/// changes), [ROUTE-44] (flow IDs) and [ROUTE-45] (groups). A matched
/// flow keeps its pending destinations ([ROUTE-23]).
///
/// The allocator is not changed; [`FlowDiff::next_flow_id`] holds the new
/// counter.
///
/// # Errors
///
/// [`PlanError::NoFlowId`], [`PlanError::NoGroup`] (`LIMIT`), or
/// [`PlanError::UnknownDevice`] when a device is not in `topology`.
pub fn diff(
    planned: Vec<PlannedFlow>,
    current: &[CurrentFlow],
    topology: &Topology,
    range: &MulticastRange,
    allocator: &Allocator,
) -> Result<FlowDiff, PlanError> {
    let matches = match_flows(&planned, current);
    let (flows, next_flow_id) = assign(planned, &matches, current, *range, allocator)?;

    let mut changes = Changes::new();
    let mut updated = BTreeSet::new();
    for (a, m) in flows.iter().zip(&matches) {
        let old = m.map(|found| &current[found.index()]);
        let mut tx = a.tx_half(topology)?;
        if let Some(f) = old {
            tx.destinations
                .extend(f.pending_destinations.iter().copied());
        }
        if old.is_none_or(|f| f.tx != tx) {
            changes
                .entry(a.flow.sender)
                .or_default()
                .put_tx
                .insert(a.id, tx);
            updated.insert(a.id);
        }
        for r in &a.flow.receivers {
            let rx = a.rx_half(r);
            if old.and_then(|f| f.receivers.get(&r.device)) != Some(&rx) {
                changes.entry(r.device).or_default().put_rx.insert(a.id, rx);
                updated.insert(a.id);
            }
        }
        for device in old.iter().flat_map(|f| f.receivers.keys()) {
            if !a.flow.receivers.iter().any(|r| r.device == *device) {
                changes.entry(*device).or_default().remove_rx.insert(a.id);
            }
        }
    }
    let kept: BTreeSet<usize> = matches.iter().flatten().map(|m| m.index()).collect();
    for (_, f) in current
        .iter()
        .enumerate()
        .filter(|(i, _)| !kept.contains(i))
    {
        changes
            .entry(f.sender)
            .or_default()
            .remove_tx
            .insert(f.tx.id);
        for device in f.receivers.keys() {
            changes
                .entry(*device)
                .or_default()
                .remove_rx
                .insert(f.tx.id);
        }
    }

    Ok(FlowDiff {
        flows,
        changes,
        updated,
        next_flow_id,
    })
}

/// Checks the device limits of [ROUTE-46]: TX halves ≤ capabilities key 4
/// and RX halves ≤ key 5. `counts` gives (device, TX halves, RX halves) of
/// each affected device's result table, in device order.
///
/// # Errors
///
/// [`PlanError::Limit`] with the first device that fails, or
/// [`PlanError::UnknownDevice`].
pub fn check_limits(
    counts: impl IntoIterator<Item = (DeviceId, usize, usize)>,
    topology: &Topology,
) -> Result<(), PlanError> {
    for (device, tx, rx) in counts {
        let caps = &topology.device(device)?.capabilities;
        if tx > usize::from(caps.max_tx_flows) || rx > usize::from(caps.max_rx_flows) {
            return Err(PlanError::Limit(device));
        }
    }
    Ok(())
}

/// The flow halves of one device, each list in flow ID order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlowTables {
    /// TX halves (`device-table` key 1).
    pub tx: Vec<FlowTx>,
    /// RX halves (`device-table` key 2).
    pub rx: Vec<FlowRx>,
}

/// Plans the flow tables of a route set for a system with no flows yet.
///
/// Runs [`build()`] ([ROUTE-36], [ROUTE-37], [ROUTE-40]), [`diff()`] with
/// no current flows ([ROUTE-38], [ROUTE-44], [ROUTE-45]) and
/// [`check_limits`] ([ROUTE-46]). This is the `build` operation of the
/// `flow-building` vector set. The result has an entry for every device in
/// `topology`, also when it has no halves.
///
/// # Errors
///
/// Any [`PlanError`]; [`PlanError::Limit`] is the vector error `capacity`.
pub fn plan_tables(
    routes: &RouteSet,
    topology: &Topology,
    config: &SystemConfig,
    allocator: &Allocator,
) -> Result<BTreeMap<DeviceId, FlowTables>, PlanError> {
    let planned = build(routes, topology, config, &Protection::default())?;
    let diff = diff(planned, &[], topology, &config.multicast_range, allocator)?;
    let mut tables: BTreeMap<DeviceId, FlowTables> = topology
        .devices
        .keys()
        .map(|d| (*d, FlowTables::default()))
        .collect();
    for (device, changes) in diff.changes {
        let table = tables.entry(device).or_default();
        table.tx.extend(changes.put_tx.into_values());
        table.rx.extend(changes.put_rx.into_values());
    }
    check_limits(
        tables.iter().map(|(d, t)| (*d, t.tx.len(), t.rx.len())),
        topology,
    )?;
    Ok(tables)
}
