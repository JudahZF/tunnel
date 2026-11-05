//! Client requests that change state (05 sections 5, 8.1, 10 and 12).

use alloc::collections::BTreeMap;

use tunnel_types::{
    BackupChange, ChannelRef, ClockRole, ClockState, DeviceId, EndpointDecl, EndpointId, ErrorBody,
    ErrorCode, RoleChanges, Route, RouteOp, RouteOpKind, RoutePolicy, TxnReply,
};

use super::{
    ClientRequest, MIN_LATENCY_HARDWARE, MIN_LATENCY_HOST, Master, MasterAction, Origin, Outside,
    Plan, TestFlows, Ticket,
};
use crate::build::PlanError;
use crate::diff::Changes;
use crate::pairing::Pairing;
use crate::preflight;
use crate::routes::check_routes;
use crate::time::Now;

impl Master {
    /// Returns the active host and its declaration of an endpoint that a
    /// client names: `UNKNOWN_ENDPOINT` when it is the preflight endpoint,
    /// has no active host, or its host does not declare it.
    pub(super) fn active_decl(
        &self,
        hosts: &BTreeMap<EndpointId, DeviceId>,
        endpoint: EndpointId,
    ) -> Result<(DeviceId, &EndpointDecl), ErrorBody> {
        if endpoint == self.preflight_endpoint.id {
            return Err(ErrorBody::from(ErrorCode::UnknownEndpoint));
        }
        hosts
            .get(&endpoint)
            .and_then(|host| Some((*host, self.devices.get(host)?.declares(endpoint)?)))
            .ok_or(ErrorBody::from(ErrorCode::UnknownEndpoint))
    }

    /// Runs one queued client request ([ROUTE-03]): an error reply, a
    /// `TxnReply` `{0, 0}` when nothing changes ([ROUTE-35] step 4), a
    /// transaction, or an adoption that runs outside the master
    /// ([DISC-18]).
    pub(super) fn run_request(&mut self, now: Now, ticket: Ticket, request: ClientRequest) {
        let request = match request {
            ClientRequest::Adopt { device, address } => {
                self.outside = Some(Outside::Adopt(ticket));
                self.actions.push_back(MasterAction::Adopt {
                    ticket,
                    device,
                    address,
                });
                return;
            }
            ClientRequest::Release(device) => return self.run_release(now, ticket, device),
            request => request,
        };
        match self.plan_request(request) {
            Ok(plan) if plan.changes.is_empty() => {
                self.adopt_without_txn(plan);
                self.reply(ticket, Ok(TxnReply::NO_CHANGE));
            }
            Ok(plan) => {
                self.start(now, Origin::Client(ticket), plan);
            }
            Err(rejection) => self.reply(ticket, Err(rejection)),
        }
    }

    /// Steps 1 and 2 of [DISC-34]: `BAD_STATE` for the master itself,
    /// `UNKNOWN_DEVICE` for a device that is not in the registry, then one
    /// transaction on the other devices. A device in state `adopting` is
    /// not online: it only leaves the registry.
    fn run_release(&mut self, now: Now, ticket: Ticket, device: DeviceId) {
        if device == self.own {
            return self.reply(
                ticket,
                Err(ErrorBody::caused_by(ErrorCode::BadState, device)),
            );
        }
        if !self.devices.contains_key(&device) {
            let reply = match self.adopting.remove(&device) {
                Some(_) => {
                    self.revisions.devices = self.revisions.devices.wrapping_add(1);
                    Ok(TxnReply::NO_CHANGE)
                }
                None => Err(ErrorBody::caused_by(ErrorCode::UnknownDevice, device)),
            };
            return self.reply(ticket, reply);
        }
        match self.plan_release(device) {
            Ok(plan) if plan.changes.is_empty() => {
                self.adopt_without_txn(plan);
                self.release_device(ticket, device);
            }
            Ok(plan) => {
                self.start(now, Origin::Release { ticket, device }, plan);
            }
            Err(rejection) => self.reply(ticket, Err(rejection)),
        }
    }

    /// Step 1 of [DISC-34]: the flows without `device`. Each endpoint that
    /// it hosts moves to another device that declares it ([ROUTE-56]);
    /// routes to an endpoint with no other host go, and so do routes that
    /// the route policy refuses on the new host ([ROUTE-80]). The changes
    /// leave the released device out.
    fn plan_release(&self, device: DeviceId) -> Result<Plan, ErrorBody> {
        let pairing = self.pairing();
        let mut hosts = pairing.hosts.clone();
        hosts.retain(|_, host| *host != device);
        let mut extra = Changes::new();
        self.activate_unhosted(&mut hosts, &mut extra, Some(device));
        let mut routes = self.fitting_routes(&hosts);
        routes.retain_allowed(&self.route_policy, &hosts);
        let mut input = self.input(pairing, routes, extra);
        input.hosts = hosts;
        let mut plan = self.plan(&input)?;
        plan.changes.remove(&device);
        Ok(plan)
    }

    /// Steps 3 to 5 of [DISC-34]: Release to a device that is online (its
    /// answer comes to [`Master::on_released`]); a device that is not
    /// online leaves the registry at once.
    pub(super) fn release_device(&mut self, ticket: Ticket, device: DeviceId) {
        self.releasing = Some(device);
        if self.is_online(device) {
            self.outside = Some(Outside::Release(ticket, device));
            self.actions
                .push_back(MasterAction::Release { ticket, device });
        } else {
            self.forget(device);
            self.reply(ticket, Ok(TxnReply::NO_CHANGE));
        }
    }

    /// Step 4 of [DISC-34]: removes the device from the registry.
    pub(super) fn forget(&mut self, device: DeviceId) {
        self.devices.remove(&device);
        self.adopting.remove(&device);
        self.releasing = None;
        let r = &mut self.revisions;
        for counter in [&mut r.devices, &mut r.endpoints, &mut r.telemetry] {
            *counter = counter.wrapping_add(1);
        }
    }

    /// Checks a client request and plans its transaction: `RouteRequest`
    /// ([ROUTE-35], [ROUTE-79]), `SetActive` ([ROUTE-58], [ROUTE-79]),
    /// `SetRoles` ([ROUTE-17] to [ROUTE-19]), `SetSystemConfig`
    /// ([ROUTE-67]), `SetRoutePolicy` ([ROUTE-82]) and the test flows of a
    /// preflight run ([ROUTE-71]). Adoption and release have their own
    /// steps.
    pub(super) fn plan_request(&self, request: ClientRequest) -> Result<Plan, ErrorBody> {
        let pairing = self.pairing();
        match request {
            ClientRequest::Route(ops) => self.plan_route(pairing, &ops),
            ClientRequest::SetActive { endpoint, device } => {
                self.plan_set_active(pairing, endpoint, device)
            }
            ClientRequest::SetRoles(roles) => self.plan_roles(pairing, &roles),
            ClientRequest::SetSystemConfig(config) => {
                let range = config.multicast_range;
                let inside_239 = u32::from(range.base) >> 24 == 239 && range.prefix >= 8;
                if config.latency_hardware < MIN_LATENCY_HARDWARE
                    || config.latency_host < MIN_LATENCY_HOST
                    || !inside_239
                    || range.prefix > 30
                {
                    return Err(ErrorBody::from(ErrorCode::BadReference));
                }
                let mut extra = Changes::new();
                for (device, entry) in &self.devices {
                    if entry.table.is_some() {
                        extra.entry(*device).or_default().system_config = Some(config);
                    }
                }
                let mut input = self.input(pairing, self.routes.clone(), extra);
                input.config = config;
                self.plan(&input)
            }
            ClientRequest::SetRoutePolicy(policy) => self.plan_route_policy(pairing, policy),
            ClientRequest::SetProtection(groups) => self.plan_protection(pairing, groups),
            ClientRequest::RunPreflight(receivers) => {
                if self.is_preflight_running() || !self.test_flows.is_empty() {
                    return Err(ErrorBody::from(ErrorCode::Busy));
                }
                let receivers = match receivers {
                    Some(list) => {
                        if let Some(unknown) = list.iter().find(|d| !self.devices.contains_key(d)) {
                            return Err(ErrorBody::caused_by(ErrorCode::UnknownDevice, *unknown));
                        }
                        list
                    }
                    None => self
                        .devices
                        .iter()
                        .filter(|(d, e)| **d != self.own && e.online)
                        .map(|(d, _)| *d)
                        .collect(),
                };
                let topology = self.topology(pairing.hosts.clone());
                let planned = preflight::plan_test_flows(
                    &topology,
                    &receivers,
                    self.preflight_endpoint.id,
                    &self.config,
                    false,
                )?;
                let mut input = self.input(pairing, self.routes.clone(), Changes::new());
                input.test_flows = TestFlows::Start(planned);
                let mut plan = self.plan(&input)?;
                plan.run = Some(receivers);
                Ok(plan)
            }
            // Handled by `run_request`.
            ClientRequest::Adopt { .. } | ClientRequest::Release(_) => Ok(self.unchanged()),
        }
    }

    /// [ROUTE-35]: `RouteRequest`. Step 1 checks every op, then the route
    /// policy checks each add op ([ROUTE-79]).
    fn plan_route(&self, pairing: Pairing, ops: &[RouteOp]) -> Result<Plan, ErrorBody> {
        let active: BTreeMap<EndpointId, EndpointDecl> = pairing
            .hosts
            .keys()
            .filter_map(|e| Some((*e, self.active_decl(&pairing.hosts, *e).ok()?.1.clone())))
            .collect();
        for op in ops {
            let range = &op.range;
            let route = |offset: u16| {
                Some(Route {
                    source: ChannelRef {
                        endpoint: range.source,
                        channel: range.source_first.checked_add(offset)?,
                    },
                    sink: ChannelRef {
                        endpoint: range.sink,
                        channel: range.sink_first.checked_add(offset)?,
                    },
                })
            };
            check_routes(route(0), &active)?;
            let last = route(range.count.get() - 1).ok_or(PlanError::BadReference)?;
            check_routes([last], &active)?;
        }
        // ROUTE-79: the policy is per endpoint, so one check covers
        // each add op. Step 1 found an active host for each sink.
        let denied =
            ops.iter()
                .filter(|op| op.kind == RouteOpKind::Add)
                .any(|op| {
                    let range = &op.range;
                    pairing.hosts.get(&range.sink).is_some_and(|host| {
                        !self.route_policy.allows(range.source, range.sink, *host)
                    })
                });
        if denied {
            return Err(ErrorBody::from(ErrorCode::Denied));
        }
        // ROUTE-87: a protected route needs protected receive at its sink.
        for op in ops.iter().filter(|op| op.kind == RouteOpKind::Add) {
            if self.protection.with_main(op.range.source).is_some()
                && let Some(host) = pairing.hosts.get(&op.range.sink)
            {
                self.check_protected_receive(*host)?;
            }
        }
        let mut routes = self.routes.clone();
        for op in ops {
            routes.apply(op);
        }
        self.plan(&self.input(pairing, routes, Changes::new()))
    }

    /// [ROUTE-58]: move an endpoint to another host.
    pub(super) fn plan_set_active(
        &self,
        pairing: Pairing,
        endpoint: EndpointId,
        device: DeviceId,
    ) -> Result<Plan, ErrorBody> {
        if endpoint == self.preflight_endpoint.id {
            return Err(ErrorBody::from(ErrorCode::UnknownEndpoint));
        }
        let entry = self
            .devices
            .get(&device)
            .ok_or(ErrorBody::from(ErrorCode::UnknownEndpoint))?;
        let target = entry
            .declares(endpoint)
            .ok_or(ErrorBody::from(ErrorCode::UnknownEndpoint))?;
        if !entry.online || entry.table.is_none() {
            return Err(ErrorBody::caused_by(ErrorCode::BadState, device));
        }
        let old = pairing.hosts.get(&endpoint).copied();
        if old == Some(device) {
            return Ok(self.unchanged());
        }
        let mut extra = Changes::new();
        if let Some(old) = old {
            // ENDPOINT_MISMATCH only while the old host still declares `e`.
            // `[4, e, false]` goes to it either way (ROUTE-52 row 2).
            if let Some(decl) = self.devices.get(&old).and_then(|e| e.declares(endpoint))
                && (decl.kind != target.kind || decl.channel_count != target.channel_count)
            {
                return Err(ErrorBody::caused_by(ErrorCode::EndpointMismatch, device));
            }
            extra.entry(old).or_default().active.insert(endpoint, false);
        }
        // ROUTE-79: a sink keeps its routes only where the policy allows
        // them. Rules use the source endpoint, so a source always may move.
        let refused = self.routes.iter().any(|route| {
            route.sink.endpoint == endpoint
                && !self
                    .route_policy
                    .allows(route.source.endpoint, endpoint, device)
        });
        if refused {
            return Err(ErrorBody::from(ErrorCode::Denied));
        }
        let mut hosts = pairing.hosts.clone();
        hosts.insert(endpoint, device);
        // ROUTE-87: a sink with a protected route needs protected receive
        // on its new host, and a group's endpoints must still pass ROUTE-86.
        let protected_sink = self.routes.iter().any(|route| {
            route.sink.endpoint == endpoint
                && self.protection.with_main(route.source.endpoint).is_some()
        });
        if protected_sink {
            self.check_protected_receive(device)?;
        }
        if let Some(group) = self.protection.with_endpoint(endpoint) {
            self.check_group(group, &hosts, &self.routes)?;
        }
        extra
            .entry(device)
            .or_default()
            .active
            .insert(endpoint, true);
        let mut input = self.input(pairing, self.routes.clone(), extra);
        input.hosts = hosts;
        self.plan(&input)
    }

    /// [ROUTE-82]: `SetRoutePolicy`. One transaction writes the policy to
    /// every device and removes the flows of the routes that it refuses
    /// ([ROUTE-80]).
    fn plan_route_policy(&self, pairing: Pairing, policy: RoutePolicy) -> Result<Plan, ErrorBody> {
        if let RoutePolicy::Rules(rules) = &policy
            && !rules.within_limits()
        {
            return Err(ErrorBody::from(ErrorCode::TooLarge));
        }
        if policy == self.route_policy {
            return Ok(self.unchanged());
        }
        let mut routes = self.routes.clone();
        routes.retain_allowed(&policy, &pairing.hosts);
        let mut extra = Changes::new();
        for (device, entry) in &self.devices {
            if entry.table.is_some() {
                extra.entry(*device).or_default().route_policy = Some(policy.clone());
            }
        }
        let mut input = self.input(pairing, routes, extra);
        input.route_policy = policy;
        self.plan(&input)
    }

    /// [ROUTE-17] to [ROUTE-19]: `SetRoles`. Key 2 (priority2) applies first,
    /// then key 1 (backup), then key 0 (handover). A handover makes the old
    /// master the backup, so it overrides a backup named in the same
    /// request.
    pub(super) fn plan_roles(
        &self,
        pairing: Pairing,
        request: &RoleChanges,
    ) -> Result<Plan, ErrorBody> {
        let mut roles: BTreeMap<DeviceId, ClockRole> = self
            .devices
            .iter()
            .filter_map(|(d, e)| Some((*d, e.table.as_ref()?.clock_role)))
            .collect();
        let demote_backups = |roles: &mut BTreeMap<DeviceId, ClockRole>, keep: &[DeviceId]| {
            for (device, role) in roles.iter_mut() {
                if role.priority1 == ClockRole::PRIORITY1_BACKUP && !keep.contains(device) {
                    role.priority1 = ClockRole::PRIORITY1_MASTER_CAPABLE;
                }
            }
        };
        for (device, priority2) in request.priority2.iter().flatten() {
            let role = roles
                .get_mut(device)
                .ok_or(ErrorBody::caused_by(ErrorCode::UnknownDevice, *device))?;
            role.priority2 = *priority2;
        }
        match request.backup {
            None => {}
            Some(BackupChange::Clear) => demote_backups(&mut roles, &[]),
            Some(BackupChange::Name(backup)) => {
                let entry = self
                    .devices
                    .get(&backup)
                    .filter(|e| e.table.is_some())
                    .ok_or(ErrorBody::caused_by(ErrorCode::UnknownDevice, backup))?;
                if !entry.online || backup == self.own {
                    return Err(ErrorBody::caused_by(ErrorCode::BadState, backup));
                }
                if !entry.registration.capabilities.master_capable {
                    return Err(ErrorBody::caused_by(ErrorCode::Capability, backup));
                }
                demote_backups(&mut roles, &[backup]);
                if let Some(role) = roles.get_mut(&backup) {
                    role.priority1 = ClockRole::PRIORITY1_BACKUP;
                }
            }
        }
        if let Some(target) = request.master {
            let entry = self
                .devices
                .get(&target)
                .filter(|e| e.table.is_some())
                .ok_or(ErrorBody::caused_by(ErrorCode::UnknownDevice, target))?;
            if !entry.registration.capabilities.master_capable {
                return Err(ErrorBody::caused_by(ErrorCode::Capability, target));
            }
            let locked = entry
                .status
                .as_ref()
                .is_some_and(|(s, _)| s.clock_state == ClockState::Locked);
            if target == self.own || !entry.online || !locked {
                return Err(ErrorBody::caused_by(ErrorCode::BadState, target));
            }
            demote_backups(&mut roles, &[]);
            if let Some(role) = roles.get_mut(&target) {
                role.priority1 = ClockRole::PRIORITY1_MASTER;
            }
            if let Some(role) = roles.get_mut(&self.own) {
                role.priority1 = ClockRole::PRIORITY1_BACKUP;
            }
        }
        let mut extra = Changes::new();
        for (device, role) in roles {
            let current = self.table_copy(device).map(|t| t.clock_role);
            if current != Some(role) {
                extra.entry(device).or_default().clock_role = Some(role);
            }
        }
        let mut plan = self.plan(&self.input(pairing, self.routes.clone(), extra))?;
        plan.handover = request.master;
        Ok(plan)
    }

    pub(super) fn unchanged(&self) -> Plan {
        Plan {
            changes: Changes::new(),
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
        }
    }
}
