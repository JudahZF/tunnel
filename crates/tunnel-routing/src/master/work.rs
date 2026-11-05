//! Jobs of the work loop: the rebuild, reconciles, the pending cleanup and
//! endpoint maintenance (05 sections 6 and 10).

use alloc::collections::{BTreeMap, BTreeSet};

use tunnel_types::{
    ClockRole, DeviceId, DeviceTable, EndpointId, EndpointKind, ErrorBody, FlowId, Instant,
};

use super::{
    Changes, Master, Origin, PENDING_HOLD, Plan, PlanInput, Rebuild, Reclaim, TEST_FLOWS_RETRY,
    TestFlows, merge,
};
use crate::pairing::{Pairing, Pending};
use crate::routes::RouteSet;
use crate::table::{DeviceChanges, generation_ok};
use crate::time::Now;

impl Master {
    /// Steps 2 to 6 of [ROUTE-22], and [ROUTE-27]. Returns true when a
    /// transaction started.
    pub(super) fn run_rebuild(&mut self, now: Now) -> bool {
        let window_end = match self.rebuild {
            Rebuild::Collecting { until } => until,
            _ => now.mono,
        };
        let pairing = self.pairing();
        self.pending_due.clear();
        self.note_pending(&pairing, window_end.saturating_add(PENDING_HOLD));
        self.next_flow_id = pairing
            .highest_flow_id
            .map_or(FlowId::MIN, FlowId::wrapping_next);
        self.maintain = true;
        self.rebuild = Rebuild::Committing;
        // A rebuild of valid tables does not fail; if it does, the master
        // keeps its copies, and the reconciles that come with later Status
        // try again.
        let started = self.resync(now, pairing, Origin::Rebuild).unwrap_or(false);
        if !started {
            self.rebuild = Rebuild::Done;
        }
        started
    }

    /// Steps 2 to 6 of [ROUTE-22] over all copies: orphan removals,
    /// corrections and the flow diff of the derived routes, without those
    /// that the kept route policy refuses ([ROUTE-80]). Returns true
    /// when a transaction started, and an error when the copies give no
    /// valid plan.
    pub(super) fn resync(
        &mut self,
        now: Now,
        pairing: Pairing,
        origin: Origin,
    ) -> Result<bool, ErrorBody> {
        let config = pairing.system_config.unwrap_or(self.config);
        let route_policy = pairing
            .route_policy
            .clone()
            .unwrap_or_else(|| self.route_policy.clone());
        // ROUTE-26: the groups of the kept table; ROUTE-89: the arm counts
        // of the main RX halves.
        let protection = pairing
            .protection
            .clone()
            .unwrap_or_else(|| self.protection.clone());
        let arms = pairing.arm_counts();
        let hosts = pairing.hosts.clone();
        let mut routes = pairing.routes();
        routes.retain(|r| {
            hosts.contains_key(&r.source.endpoint) && hosts.contains_key(&r.sink.endpoint)
        });
        routes.retain_allowed(&route_policy, &hosts);
        let mut extra = pairing.orphan_removals();
        merge(&mut extra, pairing.corrections.clone());
        let next_flow_id = match pairing.highest_flow_id {
            Some(highest) if highest >= self.next_flow_id => highest.wrapping_next(),
            _ => self.next_flow_id,
        };
        let input = PlanInput {
            pairing,
            routes,
            hosts,
            config,
            route_policy,
            protection,
            arms,
            extra,
            next_flow_id,
            test_flows: TestFlows::Keep,
        };
        let plan = self.plan(&input)?;
        if plan.changes.is_empty() {
            self.adopt_without_txn(plan);
            Ok(false)
        } else {
            Ok(self.start(now, origin, plan))
        }
    }

    /// Takes the routes, config, route policy and protected groups of a
    /// plan that needs no transaction.
    pub(super) fn adopt_without_txn(&mut self, plan: Plan) {
        self.take_protection(&plan.protection, &plan.arms);
        self.routes = plan.routes;
        self.config = plan.config;
        self.route_policy = plan.route_policy;
        self.next_flow_id = plan.next_flow_id;
    }

    /// [ROUTE-28]: reconcile one device from the table just read. When an
    /// internal transaction failed on this device, its table is the truth
    /// and the master pairs all copies again ([ROUTE-48]).
    pub(super) fn run_reconcile(&mut self, now: Now, device: DeviceId) -> bool {
        let Some(entry) = self.devices.get_mut(&device) else {
            return false;
        };
        let Some(read) = entry.read_table.take() else {
            return false;
        };
        let repair = core::mem::take(&mut entry.repair);
        let newer = entry
            .table
            .as_ref()
            .is_none_or(|copy| read.version > copy.version);
        if newer || repair {
            entry.table = Some(read);
            entry.unsynced = false;
            let pairing = self.pairing();
            self.note_pending(&pairing, now.mono.saturating_add(PENDING_HOLD));
            return self
                .resync(now, pairing, Origin::Reconcile)
                .unwrap_or_else(|_| {
                    // The next Status reconciles the device again.
                    if let Some(entry) = self.devices.get_mut(&device) {
                        entry.unsynced = true;
                        entry.repair = true;
                    }
                    false
                });
        }
        let Some(copy) = entry.table.as_mut() else {
            return false;
        };
        copy.clock_role = read.clock_role;
        let changes = sync_changes(copy, &read);
        if changes.is_empty() {
            copy.version = read.version;
            entry.unsynced = false;
            return false;
        }
        let plan = Plan {
            changes: Changes::from([(device, changes)]),
            routes: self.routes.clone(),
            config: self.config,
            route_policy: self.route_policy.clone(),
            protection: self.protection.clone(),
            arms: self.arms.clone(),
            next_flow_id: self.next_flow_id,
            budget: None,
            test_flows: self.test_flows.clone(),
            handover: None,
            run: None,
        };
        self.start(now, Origin::Reconcile, plan)
    }

    /// [ROUTE-23]: forgets the timers of items that are no longer pending,
    /// and gives each newly pending item of `pairing` the removal time
    /// `due`. A rebuild and each reconcile call it.
    fn note_pending(&mut self, pairing: &Pairing, due: Instant) {
        let pending = pairing.pending();
        self.pending_due.retain(|item, _| pending.contains(item));
        for item in pending {
            self.pending_due.entry(item).or_insert(due);
        }
    }

    /// [ROUTE-23]: one transaction that removes the pending halves and
    /// pending destinations whose time is up: a remove for a pending half,
    /// and a TX put without them for a TX half with pending destinations.
    pub(super) fn run_cleanup(&mut self, now: Now) -> bool {
        let mut pairing = self.pairing();
        let pending = pairing.pending();
        self.pending_due.retain(|item, _| pending.contains(item));
        let due: BTreeSet<Pending> = self
            .pending_due
            .iter()
            .filter(|(_, due)| **due <= now.mono)
            .map(|(item, _)| *item)
            .collect();
        if due.is_empty() {
            return false;
        }
        let extra = pairing.drop_pending(&due);
        let input = self.input(pairing, self.routes.clone(), extra);
        match self.plan(&input) {
            Ok(plan) if !plan.changes.is_empty() => self.start(now, Origin::Cleanup, plan),
            // Nothing to remove: forget the items, so the loop does not
            // come back to them.
            _ => {
                self.pending_due.retain(|item, _| !due.contains(item));
                false
            }
        }
    }

    /// [ROUTE-71]: one transaction that removes the preflight test flows
    /// when their time is up. A failure tries again a little later.
    pub(super) fn run_stop_test_flows(&mut self, now: Now) -> bool {
        self.preflight.stop_test_flows = None;
        let pairing = self.pairing();
        let mut input = self.input(pairing, self.routes.clone(), Changes::new());
        input.test_flows = TestFlows::Stop;
        match self.plan(&input) {
            Ok(plan) if !plan.changes.is_empty() => self.start(now, Origin::TestFlows, plan),
            Ok(_) => {
                self.test_flows.clear();
                false
            }
            Err(_) => {
                self.preflight.stop_test_flows = Some(now.mono.saturating_add(TEST_FLOWS_RETRY));
                false
            }
        }
    }

    /// [ROUTE-56]: gives each declared endpoint with no active host the
    /// first device, in device order, that declares it; `without` is left
    /// out. Adds the activations to `extra`.
    pub(super) fn activate_unhosted(
        &self,
        hosts: &mut BTreeMap<EndpointId, DeviceId>,
        extra: &mut Changes,
        without: Option<DeviceId>,
    ) {
        let declaring = self
            .devices
            .iter()
            .filter(|(device, _)| Some(**device) != without);
        for (device, entry) in declaring {
            for decl in entry.endpoints.iter().flatten() {
                if decl.id != self.preflight_endpoint.id && !hosts.contains_key(&decl.id) {
                    hosts.insert(decl.id, *device);
                    extra
                        .entry(*device)
                        .or_default()
                        .active
                        .insert(decl.id, true);
                }
            }
        }
    }

    /// [ROUTE-57]: the routes whose endpoints still fit their active hosts.
    pub(super) fn fitting_routes(&self, hosts: &BTreeMap<EndpointId, DeviceId>) -> RouteSet {
        let mut routes = self.routes.clone();
        routes.retain(|r| {
            self.fits(
                hosts,
                r.source.endpoint,
                EndpointKind::Source,
                r.source.channel,
            ) && self.fits(hosts, r.sink.endpoint, EndpointKind::Sink, r.sink.channel)
        });
        routes
    }

    /// [ROUTE-56] and [ROUTE-57]: activate endpoints that have no active
    /// host, and remove routes that no longer fit their endpoints.
    pub(super) fn run_maintenance(&mut self, now: Now) -> bool {
        let pairing = self.pairing();
        let mut extra = Changes::new();
        let mut hosts = pairing.hosts.clone();
        self.activate_unhosted(&mut hosts, &mut extra, None);
        let routes = self.fitting_routes(&hosts);
        if extra.is_empty() && routes == self.routes {
            return false;
        }
        let mut input = self.input(pairing, routes, extra);
        input.hosts = hosts;
        match self.plan(&input) {
            Ok(plan) if !plan.changes.is_empty() => self.start(now, Origin::Maintenance, plan),
            Ok(plan) => {
                self.adopt_without_txn(plan);
                false
            }
            Err(_) => false,
        }
    }

    /// True when the active host of `endpoint` declares it with this kind
    /// and a channel count above `channel`, or when the master has not read
    /// the host's endpoint list: a list that is unknown is not a withdrawal
    /// ([ROUTE-57]).
    pub(super) fn fits(
        &self,
        hosts: &BTreeMap<EndpointId, DeviceId>,
        endpoint: EndpointId,
        kind: EndpointKind,
        channel: u16,
    ) -> bool {
        hosts
            .get(&endpoint)
            .and_then(|host| self.devices.get(host))
            .is_some_and(|entry| {
                entry.endpoints.as_ref().is_none_or(|list| {
                    list.iter()
                        .any(|d| d.id == endpoint && d.kind == kind && channel < d.channel_count)
                })
            })
    }

    /// Ends a handover that did not happen ([ROUTE-20]): one transaction
    /// that sets the own clock role back to `[1, p2]` and, with
    /// [`Reclaim::WithTarget`], the target's to `[128, p2]`. The target's
    /// reconcile repairs the rest ([ROUTE-28]).
    pub(super) fn run_reclaim(&mut self, now: Now, reclaim: Reclaim) -> bool {
        let target = match reclaim {
            Reclaim::WithTarget(target) => Some((target, ClockRole::PRIORITY1_MASTER_CAPABLE)),
            Reclaim::OwnOnly => None,
        };
        let mut extra = Changes::new();
        for (device, priority1) in [(self.own, ClockRole::PRIORITY1_MASTER)]
            .into_iter()
            .chain(target)
        {
            if let Some(mut role) = self.table_copy(device).map(|t| t.clock_role)
                && role.priority1 != priority1
            {
                role.priority1 = priority1;
                extra.entry(device).or_default().clock_role = Some(role);
            }
        }
        if extra.is_empty() {
            return false;
        }
        let pairing = self.pairing();
        let input = self.input(pairing, self.routes.clone(), extra);
        match self.plan(&input) {
            Ok(plan) if !plan.changes.is_empty() => self.start(now, Origin::Reclaim(reclaim), plan),
            Ok(plan) => {
                self.adopt_without_txn(plan);
                false
            }
            Err(_) => false,
        }
    }
}

/// The changes that make a device's table equal to the master's copy in
/// flow halves, active endpoints, system config, route policy and
/// protected groups (step 2 of [ROUTE-28]; the groups are in every table,
/// [ROUTE-85]). A half whose generation cannot follow the device's one
/// ([ROUTE-52] row 6) is removed and put again.
fn sync_changes(copy: &DeviceTable, read: &DeviceTable) -> DeviceChanges {
    let mut changes = DeviceChanges::default();
    for tx in &copy.tx {
        match read.tx.iter().find(|t| t.id == tx.id) {
            Some(old) if old == tx => {}
            Some(old) => {
                if !generation_ok(old.generation, tx.generation, old.channels != tx.channels) {
                    changes.remove_tx.insert(tx.id);
                }
                changes.put_tx.insert(tx.id, tx.clone());
            }
            None => {
                changes.put_tx.insert(tx.id, tx.clone());
            }
        }
    }
    for tx in read
        .tx
        .iter()
        .filter(|t| !copy.tx.iter().any(|c| c.id == t.id))
    {
        changes.remove_tx.insert(tx.id);
    }
    for rx in &copy.rx {
        match read.rx.iter().find(|r| r.id == rx.id) {
            Some(old) if old == rx => {}
            Some(old) => {
                let layout = old.channel_count != rx.channel_count;
                if !generation_ok(old.generation, rx.generation, layout) {
                    changes.remove_rx.insert(rx.id);
                }
                changes.put_rx.insert(rx.id, rx.clone());
            }
            None => {
                changes.put_rx.insert(rx.id, rx.clone());
            }
        }
    }
    for rx in read
        .rx
        .iter()
        .filter(|r| !copy.rx.iter().any(|c| c.id == r.id))
    {
        changes.remove_rx.insert(rx.id);
    }
    for endpoint in &copy.active_endpoints {
        if !read.active_endpoints.contains(endpoint) {
            changes.active.insert(*endpoint, true);
        }
    }
    for endpoint in &read.active_endpoints {
        if !copy.active_endpoints.contains(endpoint) {
            changes.active.insert(*endpoint, false);
        }
    }
    if copy.system_config != read.system_config {
        changes.system_config = Some(copy.system_config);
    }
    if copy.route_policy != read.route_policy {
        changes.route_policy = Some(copy.route_policy.clone());
    }
    if copy.protection != read.protection {
        changes.protection = Some(copy.protection.clone());
    }
    changes
}
