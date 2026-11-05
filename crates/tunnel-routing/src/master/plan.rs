//! Transaction planning (05 sections 6 and 8, 08 section 9).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::net::Ipv4Addr;

use tunnel_types::{
    DeviceId, DeviceTable, EndpointId, ErrorBody, FlowId, GroupId, LatencyClass, PacketTime,
};

use super::{Entry, Master, Plan, PlanInput, TestFlows, merge};
use crate::budget::{largest_budget, reported_budget};
use crate::build::{Delivery, DeviceProfile, Protection, Topology, build};
use crate::diff::{Allocator, Changes, CurrentFlow, check_limits, diff, tx_group};
use crate::pairing::{Pairing, pair};
use crate::routes::RouteSet;

impl Master {
    /// Pairs the table copies of the working registry: every registered
    /// device but one under release ([DISC-34] step 1).
    pub(super) fn pairing(&self) -> Pairing {
        let tables: BTreeMap<DeviceId, DeviceTable> = self
            .working()
            .filter_map(|(d, e)| Some((*d, e.table.clone()?)))
            .collect();
        pair(&tables, &self.profiles(), self.own)
    }

    /// The profiles of the working registry.
    pub(super) fn profiles(&self) -> BTreeMap<DeviceId, DeviceProfile> {
        self.working().map(|(d, e)| (*d, e.profile())).collect()
    }

    fn working(&self) -> impl Iterator<Item = (&DeviceId, &Entry)> {
        self.devices
            .iter()
            .filter(|(d, _)| Some(**d) != self.releasing)
    }

    pub(super) fn topology(&self, hosts: BTreeMap<EndpointId, DeviceId>) -> Topology {
        Topology {
            master: self.own,
            devices: self.profiles(),
            hosts,
        }
    }

    pub(super) fn input(&self, pairing: Pairing, routes: RouteSet, extra: Changes) -> PlanInput {
        PlanInput {
            hosts: pairing.hosts.clone(),
            pairing,
            routes,
            config: self.config,
            route_policy: self.route_policy.clone(),
            protection: self.protection.clone(),
            arms: self.arms.clone(),
            extra,
            next_flow_id: self.next_flow_id,
            test_flows: TestFlows::Keep,
        }
    }

    pub(super) fn is_test_flow(&self, flow: &CurrentFlow) -> bool {
        flow.sender == self.own && self.test_flows.contains(&flow.tx.id)
    }

    /// Plans one transaction: build ([ROUTE-36], [ROUTE-88]), diff
    /// ([ROUTE-42] to [ROUTE-45]), test flows ([ROUTE-60]), pending map
    /// entries ([ROUTE-23]), limits ([ROUTE-46]) and the budget check
    /// ([NET-21]).
    ///
    /// When the transaction changes the host cycle size of a host-class
    /// main sender of a group, it raises the group's arm count and plans
    /// again, so that it puts every main RX half of the group ([ROUTE-89]).
    /// A new arm count changes only RX halves, so no cycle size changes
    /// again.
    pub(super) fn plan(&self, input: &PlanInput) -> Result<Plan, ErrorBody> {
        let plan = self.plan_with(input, &input.arms)?;
        let arms = self.raised_arms(input, &plan.changes);
        if arms == input.arms {
            Ok(plan)
        } else {
            self.plan_with(input, &arms)
        }
    }

    /// [ROUTE-89]: the arm counts of `input`, each raised by 1 (wrapping)
    /// for a group whose main sender is host class and whose cycle size
    /// `changes` change. The cycle size is the smallest packet time of the
    /// device's flows, or 12 (09 section 4.6).
    fn raised_arms(&self, input: &PlanInput, changes: &Changes) -> BTreeMap<GroupId, u16> {
        let cycle = |table: &DeviceTable| {
            table
                .tx
                .iter()
                .map(|t| t.packet_time)
                .chain(table.rx.iter().map(|r| r.packet_time))
                .min()
                .unwrap_or(PacketTime::N12)
        };
        let mut arms = input.arms.clone();
        for group in &input.protection {
            let Some(sender) = input.hosts.get(&group.main) else {
                continue;
            };
            let Some(entry) = self.devices.get(sender) else {
                continue;
            };
            let (Some(before), Some(change)) = (entry.table.as_ref(), changes.get(sender)) else {
                continue;
            };
            let mut after = before.clone();
            change.apply(&mut after);
            if entry.registration.capabilities.latency_class == LatencyClass::Host
                && cycle(before) != cycle(&after)
            {
                let arm = arms.entry(group.id).or_insert(0);
                *arm = arm.wrapping_add(1);
            }
        }
        arms
    }

    fn plan_with(
        &self,
        input: &PlanInput,
        arms: &BTreeMap<GroupId, u16>,
    ) -> Result<Plan, ErrorBody> {
        let topology = self.topology(input.hosts.clone());
        let current: Vec<CurrentFlow> = input
            .pairing
            .flows
            .iter()
            .filter(|f| !self.is_test_flow(f))
            .cloned()
            .collect();
        let (reserved_flow_ids, reserved_groups) = self.in_use();
        let mut allocator = Allocator {
            next_flow_id: input.next_flow_id,
            reserved_flow_ids,
            reserved_groups,
        };
        let range = &input.config.multicast_range;
        let protection = Protection {
            groups: input.protection.clone(),
            arms: arms.clone(),
        };
        let planned = build(&input.routes, &topology, &input.config, &protection)?;
        let flow_diff = diff(planned, &current, &topology, range, &allocator)?;
        let mut changes = flow_diff.changes;
        merge(&mut changes, input.extra.clone());
        allocator.next_flow_id = flow_diff.next_flow_id;
        for flow in &flow_diff.flows {
            allocator.reserved_flow_ids.insert(flow.id);
            if let Delivery::Multicast { group } = flow.delivery {
                allocator.reserved_groups.insert(group);
            }
        }

        let test_flows = match input.test_flows.clone() {
            TestFlows::Keep => self.test_flows.clone(),
            TestFlows::Start(planned) => {
                let tests = diff(planned, &[], &topology, range, &allocator)?;
                allocator.next_flow_id = tests.next_flow_id;
                merge(&mut changes, tests.changes);
                self.set_preflight_active(&mut changes, true);
                tests.flows.iter().map(|f| f.id).collect()
            }
            TestFlows::Stop => {
                self.remove_test_flows(&input.pairing, &mut changes);
                self.set_preflight_active(&mut changes, false);
                BTreeSet::new()
            }
        };
        self.strip_pending(&input.pairing, &input.routes, &mut changes);
        changes.retain(|_, c| !c.is_empty());

        let results = self.result_tables(&changes);
        check_limits(
            changes
                .keys()
                .filter_map(|d| results.get(d).map(|t| (*d, t.tx.len(), t.rx.len()))),
            &topology,
        )?;
        let largest = largest_budget(
            flow_diff
                .flows
                .iter()
                .filter(|f| flow_diff.updated.contains(&f.id)),
            &results,
            &input.config,
            self.rate,
        );
        Ok(Plan {
            changes,
            routes: input.routes.clone(),
            config: input.config,
            route_policy: input.route_policy.clone(),
            protection: protection.groups,
            arms: protection.arms,
            next_flow_id: allocator.next_flow_id,
            budget: reported_budget(largest, &input.config),
            test_flows,
            handover: None,
            run: None,
        })
    }

    /// Sets the preflight endpoint active or standby on the own device
    /// ([ROUTE-60]): the test flows' TX halves name it.
    fn set_preflight_active(&self, changes: &mut Changes, active: bool) {
        changes
            .entry(self.own)
            .or_default()
            .active
            .insert(self.preflight_endpoint.id, active);
    }

    /// Removes every running test flow, paired or not.
    fn remove_test_flows(&self, pairing: &Pairing, changes: &mut Changes) {
        for flow in pairing.flows.iter().filter(|f| self.is_test_flow(f)) {
            changes
                .entry(self.own)
                .or_default()
                .remove_tx
                .insert(flow.tx.id);
            for device in flow.receivers.keys() {
                changes
                    .entry(*device)
                    .or_default()
                    .remove_rx
                    .insert(flow.tx.id);
            }
        }
        for (device, flow) in pairing.pending_tx.iter().chain(&pairing.orphan_tx) {
            if *device == self.own && self.test_flows.contains(flow) {
                changes.entry(self.own).or_default().remove_tx.insert(*flow);
            }
        }
    }

    /// [ROUTE-23]: when a route goes to a sink that the map of a pending
    /// RX half uses, a put with the same generation removes that entry.
    fn strip_pending(&self, pairing: &Pairing, routes: &RouteSet, changes: &mut Changes) {
        for (device, flow) in &pairing.pending_rx {
            let Some(rx) = self
                .table_copy(*device)
                .and_then(|t| t.rx.iter().find(|r| r.id == *flow))
            else {
                continue;
            };
            if rx.map.iter().any(|m| routes.routes_sink(&m.sink)) {
                let mut rx = rx.clone();
                rx.map.retain(|m| !routes.routes_sink(&m.sink));
                changes.entry(*device).or_default().put_rx.insert(*flow, rx);
            }
        }
    }

    /// Returns every table copy with `changes` applied.
    fn result_tables(&self, changes: &Changes) -> BTreeMap<DeviceId, DeviceTable> {
        let mut results: BTreeMap<DeviceId, DeviceTable> = self
            .devices
            .iter()
            .filter_map(|(d, e)| Some((*d, e.table.clone()?)))
            .collect();
        for (device, change) in changes {
            if let Some(table) = results.get_mut(device) {
                change.apply(table);
            }
        }
        results
    }

    /// Flow IDs and groups in any table copy: current flows, pending and
    /// orphan halves, and test flows ([ROUTE-23], [ROUTE-27], [ROUTE-44],
    /// [ROUTE-45]).
    pub(super) fn in_use(&self) -> (BTreeSet<FlowId>, BTreeSet<Ipv4Addr>) {
        let mut ids = BTreeSet::new();
        let mut groups = BTreeSet::new();
        for table in self.devices.values().filter_map(|e| e.table.as_ref()) {
            for tx in &table.tx {
                ids.insert(tx.id);
                groups.extend(tx_group(tx));
            }
            for rx in &table.rx {
                ids.insert(rx.id);
                groups.extend(rx.group_a);
            }
        }
        (ids, groups)
    }
}
