//! Pairing and conflict rules of the rebuild (05 section 6).
//!
//! The master runs [`pair`] over its copies of the device tables in steps
//! 2 to 4 of a rebuild ([ROUTE-22]) and of a reconcile ([ROUTE-28]).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};

use tunnel_types::{
    ClockRole, Destination, DeviceId, DeviceTable, EndpointId, FlowId, FlowRx, FlowTx, GroupId,
    ProtectGroups, ProtectRef, Route, RoutePolicy, Side, SystemConfig,
};

use crate::build::DeviceProfile;
use crate::diff::{Changes, CurrentFlow, tx_group};
use crate::routes::RouteSet;

/// A flow half: (device, flow ID).
pub type Half = (DeviceId, FlowId);

/// One item that [ROUTE-23] keeps while the device on its other side has
/// not registered, and removes when it stays pending too long.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pending {
    /// A pending TX half.
    Tx(Half),
    /// A pending RX half.
    Rx(Half),
    /// A pending unicast destination of a paired TX half, by its path A
    /// address.
    Destination(Half, SocketAddrV4),
}

/// The result of [`pair`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pairing {
    /// Paired flows, in (sender, flow ID) order.
    pub flows: Vec<CurrentFlow>,
    /// TX halves that wait for a receiver that has not registered.
    pub pending_tx: BTreeSet<Half>,
    /// RX halves whose sender has not registered.
    pub pending_rx: BTreeSet<Half>,
    /// TX halves to remove.
    pub orphan_tx: BTreeSet<Half>,
    /// RX halves to remove.
    pub orphan_rx: BTreeSet<Half>,
    /// `host(e)` after the conflict rules: the one device on which each
    /// endpoint stays active.
    pub hosts: BTreeMap<EndpointId, DeviceId>,
    /// Endpoint standby, clock role, system config and route policy
    /// corrections of [ROUTE-26].
    pub corrections: Changes,
    /// The system config that the conflict rule keeps, or `None` when
    /// there are no tables.
    pub system_config: Option<SystemConfig>,
    /// The route policy of the same table as [`Pairing::system_config`].
    pub route_policy: Option<RoutePolicy>,
    /// The protected groups of the kept table: the table of the system
    /// config and the route policy (ROUTE-26). `None` with no table.
    pub protection: Option<ProtectGroups>,
    /// The highest flow ID in any table ([ROUTE-27]).
    pub highest_flow_id: Option<FlowId>,
}

impl Pairing {
    /// Derives the route set from the paired flows: step 4 of [ROUTE-22].
    /// For each paired RX half and each `[pos, sink]` of its map, adds
    /// `tx.channels[pos] → sink`. Valid tables map each sink once; if two
    /// halves map the same sink, the first in (sender, flow ID, receiver)
    /// order wins.
    pub fn routes(&self) -> RouteSet {
        let mut routes = RouteSet::new();
        for flow in &self.flows {
            for rx in flow.receivers.values() {
                // ROUTE-22 step 4: a backup route follows from its main
                // route and the groups (ROUTE-87).
                if rx.protect.is_some_and(|p| p.side() == Side::Backup) {
                    continue;
                }
                for entry in &rx.map {
                    let Some(source) = flow.tx.channels.get(usize::from(entry.position)) else {
                        continue;
                    };
                    if !routes.routes_sink(&entry.sink) {
                        routes.insert(Route {
                            source: *source,
                            sink: entry.sink,
                        });
                    }
                }
            }
        }
        routes
    }

    /// The arm count of each group from the main RX halves of the paired
    /// flows: the highest when they differ ([ROUTE-89]). A group with no
    /// main RX half has none here, which means 0.
    pub fn arm_counts(&self) -> BTreeMap<GroupId, u16> {
        let mut arms = BTreeMap::new();
        for rx in self.flows.iter().flat_map(|flow| flow.receivers.values()) {
            if let Some(ProtectRef::Main { group, arm }) = rx.protect {
                let held = arms.entry(group).or_insert(arm);
                *held = (*held).max(arm);
            }
        }
        arms
    }

    /// Returns the removal of every orphan half ([ROUTE-26]).
    pub fn orphan_removals(&self) -> Changes {
        let mut changes = Changes::new();
        for (device, flow) in &self.orphan_tx {
            changes.entry(*device).or_default().remove_tx.insert(*flow);
        }
        for (device, flow) in &self.orphan_rx {
            changes.entry(*device).or_default().remove_rx.insert(*flow);
        }
        changes
    }

    /// Returns every pending half, and every pending destination of a
    /// paired TX half ([ROUTE-23], [ROUTE-25]).
    pub fn pending(&self) -> BTreeSet<Pending> {
        let tx = self.pending_tx.iter().copied().map(Pending::Tx);
        let rx = self.pending_rx.iter().copied().map(Pending::Rx);
        let destinations = self.flows.iter().flat_map(|flow| {
            let half = (flow.sender, flow.tx.id);
            flow.pending_destinations
                .iter()
                .map(move |destination| Pending::Destination(half, destination.a))
        });
        tx.chain(rx).chain(destinations).collect()
    }

    /// The pending cleanup of [ROUTE-23] for `items`. Returns a remove for
    /// each pending half among them. Forgets each pending destination among
    /// them, so the diff over these flows puts its TX half without it.
    pub fn drop_pending(&mut self, items: &BTreeSet<Pending>) -> Changes {
        let mut changes = Changes::new();
        for item in items {
            match *item {
                Pending::Tx((device, flow)) if self.pending_tx.contains(&(device, flow)) => {
                    changes.entry(device).or_default().remove_tx.insert(flow);
                }
                Pending::Rx((device, flow)) if self.pending_rx.contains(&(device, flow)) => {
                    changes.entry(device).or_default().remove_rx.insert(flow);
                }
                _ => {}
            }
        }
        for flow in &mut self.flows {
            let half = (flow.sender, flow.tx.id);
            flow.pending_destinations
                .retain(|destination| !items.contains(&Pending::Destination(half, destination.a)));
        }
        changes
    }
}

/// Halves that the conflict rules make orphans.
#[derive(Default)]
struct Excluded {
    tx: BTreeSet<Half>,
    rx: BTreeSet<Half>,
}

/// The classification of every half, for one set of excluded halves.
#[derive(Default)]
struct Classified {
    flows: Vec<CurrentFlow>,
    pending_tx: BTreeSet<Half>,
    pending_rx: BTreeSet<Half>,
    orphan_tx: BTreeSet<Half>,
    orphan_rx: BTreeSet<Half>,
}

struct Pairer<'a> {
    tables: BTreeMap<DeviceId, &'a DeviceTable>,
    devices: &'a BTreeMap<DeviceId, DeviceProfile>,
    registered_media: BTreeSet<SocketAddrV4>,
}

impl Pairer<'_> {
    fn registered(&self, device: DeviceId) -> bool {
        self.tables.contains_key(&device)
    }

    fn media_a(&self, device: DeviceId) -> Option<SocketAddrV4> {
        self.devices.get(&device).map(DeviceProfile::media_a)
    }

    /// The pairing rule of [ROUTE-25] for TX half `t` and RX half `r` on
    /// device `d`.
    fn pairs(&self, t: &FlowTx, r: &FlowRx, d: DeviceId) -> bool {
        let layout = t.generation == r.generation
            && t.packet_time == r.packet_time
            && t.channels.len() == usize::from(r.channel_count);
        let reaches = match tx_group(t) {
            Some(group) => r.group_a == Some(group),
            None => self
                .media_a(d)
                .is_some_and(|a| t.destinations.iter().any(|dst| dst.a == a)),
        };
        layout && reaches
    }

    fn classify(&self, excluded: &Excluded) -> Classified {
        let mut out = Classified::default();
        let mut paired: BTreeMap<Half, BTreeMap<DeviceId, FlowRx>> = BTreeMap::new();
        for (&d, table) in &self.tables {
            for r in &table.rx {
                let half = (d, r.id);
                if excluded.rx.contains(&half) {
                    out.orphan_rx.insert(half);
                } else if !self.registered(r.sender) {
                    out.pending_rx.insert(half);
                } else if let Some(t) = self.tables[&r.sender]
                    .tx
                    .iter()
                    .find(|t| t.id == r.id && !excluded.tx.contains(&(r.sender, t.id)))
                    .filter(|t| self.pairs(t, r, d))
                {
                    paired
                        .entry((r.sender, t.id))
                        .or_default()
                        .insert(d, r.clone());
                } else {
                    out.orphan_rx.insert(half);
                }
            }
        }
        for (&s, table) in &self.tables {
            for t in &table.tx {
                let half = (s, t.id);
                if excluded.tx.contains(&half) {
                    out.orphan_tx.insert(half);
                    continue;
                }
                let receivers = paired.remove(&half).unwrap_or_default();
                let multicast = tx_group(t).is_some();
                let pending_destinations: Vec<Destination> = if multicast {
                    Vec::new()
                } else {
                    t.destinations
                        .iter()
                        .filter(|dst| !self.registered_media.contains(&dst.a))
                        .copied()
                        .collect()
                };
                if !receivers.is_empty() {
                    out.flows.push(CurrentFlow {
                        sender: s,
                        tx: t.clone(),
                        receivers,
                        pending_destinations,
                    });
                } else if multicast || !pending_destinations.is_empty() {
                    out.pending_tx.insert(half);
                } else {
                    out.orphan_tx.insert(half);
                }
            }
        }
        out
    }
}

/// Rule 1 of [ROUTE-26]: one flow ID on several senders. The lowest sender
/// keeps it.
fn duplicate_flow_ids(tables: &BTreeMap<DeviceId, &DeviceTable>, excluded: &mut Excluded) {
    let mut senders: BTreeMap<FlowId, Vec<DeviceId>> = BTreeMap::new();
    for (&s, table) in tables {
        for t in &table.tx {
            senders.entry(t.id).or_default().push(s);
        }
    }
    for (id, list) in &senders {
        excluded.tx.extend(list.iter().skip(1).map(|s| (*s, *id)));
    }
}

/// Rule 2 of [ROUTE-26]: one group on several kept multicast flows. The
/// lowest (sender, flow ID) keeps it. Pending multicast TX halves count as
/// kept.
fn duplicate_groups(
    tables: &BTreeMap<DeviceId, &DeviceTable>,
    orphans: &BTreeSet<Half>,
    excluded: &mut Excluded,
) {
    let mut groups: BTreeMap<Ipv4Addr, BTreeSet<Half>> = BTreeMap::new();
    for (&s, table) in tables {
        for t in &table.tx {
            let half = (s, t.id);
            if let Some(group) = tx_group(t).filter(|_| !orphans.contains(&half)) {
                groups.entry(group).or_default().insert(half);
            }
        }
    }
    for halves in groups.values() {
        excluded.tx.extend(halves.iter().skip(1));
    }
}

/// Rule 3 of [ROUTE-26]: an endpoint active on several devices. The lowest
/// device keeps it; the others set standby, and their halves that use it
/// are orphans. Returns `host(e)` of every active endpoint.
fn duplicate_endpoints(
    tables: &BTreeMap<DeviceId, &DeviceTable>,
    excluded: &mut Excluded,
    corrections: &mut Changes,
) -> BTreeMap<EndpointId, DeviceId> {
    let mut active: BTreeMap<EndpointId, Vec<DeviceId>> = BTreeMap::new();
    for (&d, table) in tables {
        for e in &table.active_endpoints {
            active.entry(*e).or_default().push(d);
        }
    }
    let mut hosts = BTreeMap::new();
    for (&e, list) in &active {
        let Some((&keeper, others)) = list.split_first() else {
            continue;
        };
        hosts.insert(e, keeper);
        for &d in others {
            corrections.entry(d).or_default().active.insert(e, false);
            let table = tables[&d];
            excluded.tx.extend(
                table
                    .tx
                    .iter()
                    .filter(|t| t.channels.iter().any(|c| c.endpoint == e))
                    .map(|t| (d, t.id)),
            );
            excluded.rx.extend(
                table
                    .rx
                    .iter()
                    .filter(|r| r.map.iter().any(|m| m.sink.endpoint == e))
                    .map(|r| (d, r.id)),
            );
        }
    }
    hosts
}

/// Rules 4 and 5 of [ROUTE-26]: one backup at most (the lowest device ID
/// keeps priority1 2), and no priority1 of 1 except on the master. The
/// others get `[128, p2]`.
fn clock_roles(
    tables: &BTreeMap<DeviceId, &DeviceTable>,
    master: DeviceId,
    corrections: &mut Changes,
) {
    let mut backup_seen = false;
    for (&d, table) in tables {
        let role = table.clock_role;
        let demote = match role.priority1 {
            ClockRole::PRIORITY1_BACKUP => core::mem::replace(&mut backup_seen, true),
            ClockRole::PRIORITY1_MASTER => d != master,
            _ => false,
        };
        if demote {
            corrections.entry(d).or_default().clock_role = Some(ClockRole {
                priority1: ClockRole::PRIORITY1_MASTER_CAPABLE,
                priority2: role.priority2,
            });
        }
    }
}

/// Rule 6 of [ROUTE-26]: the config and the route policy of the table with
/// the highest version go to every device whose config or policy differs.
/// With equal versions the lowest device ID wins. Returns the kept config
/// and policy.
fn system_state(
    tables: &BTreeMap<DeviceId, &DeviceTable>,
    corrections: &mut Changes,
) -> Option<(SystemConfig, RoutePolicy, ProtectGroups)> {
    let kept = tables
        .values()
        .fold(None, |best: Option<&DeviceTable>, t| match best {
            Some(b) if b.version >= t.version => Some(b),
            _ => Some(t),
        })?;
    for (&d, table) in tables {
        if table.system_config != kept.system_config {
            corrections.entry(d).or_default().system_config = Some(kept.system_config);
        }
        if table.route_policy != kept.route_policy {
            corrections.entry(d).or_default().route_policy = Some(kept.route_policy.clone());
        }
        if table.protection != kept.protection {
            corrections.entry(d).or_default().protection = Some(kept.protection.clone());
        }
    }
    Some((
        kept.system_config,
        kept.route_policy.clone(),
        kept.protection.clone(),
    ))
}

/// Pairs flow halves and applies the conflict rules.
///
/// `tables` holds the master's copies; a device is registered when it has
/// a copy and a profile in `devices`. `master` is the master's own device.
///
/// Implements:
///
/// - [ROUTE-25]: the pairing rule, pending and orphan halves, pending and
///   orphan unicast destinations.
/// - [ROUTE-26]: the conflict rules in order: duplicate flow IDs, duplicate
///   multicast groups, endpoints active on several devices, two backups, a
///   priority1 of 1 on a device other than the master, and differing
///   system configs or route policies.
/// - [ROUTE-27]: the highest flow ID read.
pub fn pair(
    tables: &BTreeMap<DeviceId, DeviceTable>,
    devices: &BTreeMap<DeviceId, DeviceProfile>,
    master: DeviceId,
) -> Pairing {
    let tables: BTreeMap<DeviceId, &DeviceTable> = tables
        .iter()
        .filter(|(d, _)| devices.contains_key(d))
        .map(|(d, t)| (*d, t))
        .collect();
    let pairer = Pairer {
        registered_media: tables
            .keys()
            .filter_map(|d| devices.get(d).map(DeviceProfile::media_a))
            .collect(),
        tables,
        devices,
    };
    let tables = &pairer.tables;
    let mut excluded = Excluded::default();
    let mut corrections = Changes::new();
    duplicate_flow_ids(tables, &mut excluded);
    let first = pairer.classify(&excluded);
    duplicate_groups(tables, &first.orphan_tx, &mut excluded);
    let hosts = duplicate_endpoints(tables, &mut excluded, &mut corrections);
    clock_roles(tables, master, &mut corrections);
    let kept = system_state(tables, &mut corrections);

    let highest_flow_id = tables
        .values()
        .flat_map(|t| t.tx.iter().map(|h| h.id).chain(t.rx.iter().map(|h| h.id)))
        .max();

    let last = pairer.classify(&excluded);
    Pairing {
        flows: last.flows,
        pending_tx: last.pending_tx,
        pending_rx: last.pending_rx,
        orphan_tx: last.orphan_tx,
        orphan_rx: last.orphan_rx,
        hosts,
        corrections,
        system_config: kept.as_ref().map(|(config, _, _)| *config),
        route_policy: kept.as_ref().map(|(_, policy, _)| policy.clone()),
        protection: kept.map(|(_, _, groups)| groups),
        highest_flow_id,
    }
}
