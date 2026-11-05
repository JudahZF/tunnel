//! Protected groups on the master (05 section 8.8): `SetProtection` and its
//! checks, the side of each group, the switch command and its repair from
//! Status.
//!
//! `ProtectReport` and `ProtectSelect` are not client requests of the queue
//! ([ROUTE-03]): the master answers them at once, in every transaction
//! state, and its `ProtectSwitch` commands go out at once as
//! [`MasterAction::ProtectSwitch`], with no Stage and no commit time
//! ([ROUTE-90]). A switch changes no route, flow or table ([ROUTE-93]).

use alloc::collections::{BTreeMap, BTreeSet};

use tunnel_types::constants::PROTECT_HOLD_OFF;
use tunnel_types::{
    DeviceId, EndpointId, EndpointKind, ErrorBody, ErrorCode, GroupId, ProtectGroup, ProtectGroups,
    ProtectState, Side,
};

use super::{Master, MasterAction, Plan};
use crate::diff::Changes;
use crate::pairing::Pairing;
use crate::routes::RouteSet;
use crate::time::Now;

impl Master {
    /// Returns the protected groups ([ROUTE-85]).
    pub fn protection(&self) -> &ProtectGroups {
        &self.protection
    }

    /// Returns the master's side for a group: main until a report or an
    /// operator command moves it ([ROUTE-91]).
    pub fn side(&self, group: GroupId) -> Side {
        self.sides.get(&group).copied().unwrap_or(Side::Main)
    }

    /// Returns the arm count of a group ([ROUTE-89]).
    pub fn arm_count(&self, group: GroupId) -> u16 {
        self.arms.get(&group).copied().unwrap_or(0)
    }

    /// Handles `ProtectReport` from `device`: it cut `group` to the backup
    /// by itself (03 AB-27). Implements [ROUTE-90]: on side main, the
    /// master moves to the backup and sends `ProtectSwitch(group, backup)`
    /// at once to every receiver of the group and to both senders; on side
    /// backup, to the reporter only. It answers in every transaction state.
    ///
    /// # Errors
    ///
    /// `NOT_MASTER` after a handover, `BAD_REFERENCE` for a group that is
    /// not in the list, and `BUSY` during the rebuild for a group that is in
    /// no table that the master has read ([ROUTE-24]).
    pub fn on_protect_report(
        &mut self,
        now: Now,
        device: DeviceId,
        group: GroupId,
    ) -> Result<(), ErrorBody> {
        self.not_master()?;
        let group = self.known_group(group)?;
        self.on_report(now, device, &group);
        Ok(())
    }

    /// Handles `ProtectSelect`, an operator command ([ROUTE-92]): sets the
    /// side of `group` and sends `ProtectSwitch(group, side)` to the same
    /// devices as [ROUTE-90]. Side main returns the group to the main;
    /// side backup switches it by hand.
    ///
    /// # Errors
    ///
    /// As [`Self::on_protect_report`].
    pub fn protect_select(
        &mut self,
        now: Now,
        group: GroupId,
        side: Side,
    ) -> Result<(), ErrorBody> {
        self.not_master()?;
        let group = self.known_group(group)?;
        self.sides.insert(group.id, side);
        self.bump_protection();
        self.fan_out(now, &group, side);
        Ok(())
    }

    /// [ROUTE-91]: the Status repair. For each group in the protected state
    /// of `device`, when the master sent it no `ProtectSwitch` for the group
    /// in the last 2 s: a device on the backup while the master is on the
    /// main counts as a report; a device on the main while the master is on
    /// the backup gets `ProtectSwitch(group, backup)`.
    pub(super) fn repair_sides(&mut self, now: Now, device: DeviceId, states: &[ProtectState]) {
        for state in states {
            let Ok(group) = self.known_group(state.group) else {
                continue;
            };
            let recent = self
                .switched
                .get(&(device, group.id))
                .is_some_and(|at| now.mono.saturating_since(*at) < PROTECT_HOLD_OFF);
            if recent {
                continue;
            }
            match (self.side(group.id), state.side) {
                (Side::Main, Side::Backup) => self.on_report(now, device, &group),
                (Side::Backup, Side::Main) => self.switch(now, device, group.id, Side::Backup),
                _ => {}
            }
        }
    }

    /// Takes the groups and arm counts of a committed plan. A group that
    /// the plan adds starts on side main; a removed group loses its side
    /// ([ROUTE-91]).
    pub(super) fn take_protection(
        &mut self,
        groups: &ProtectGroups,
        arms: &BTreeMap<GroupId, u16>,
    ) {
        if self.protection != *groups {
            self.sides.retain(|group, _| groups.get(*group).is_some());
            self.bump_protection();
        }
        self.protection.clone_from(groups);
        self.arms.clone_from(arms);
        self.arms.retain(|group, _| groups.get(*group).is_some());
    }

    /// [ROUTE-86]: `SetProtection`. Checks every group in list order, then
    /// writes `[8, list]` to every device and runs the flow diff of the new
    /// groups in one transaction. A list equal to the current one changes
    /// nothing.
    pub(super) fn plan_protection(
        &self,
        pairing: Pairing,
        groups: ProtectGroups,
    ) -> Result<Plan, ErrorBody> {
        if !groups.within_limits() {
            return Err(ErrorBody::from(ErrorCode::TooLarge));
        }
        for group in &groups {
            self.check_group(group, &pairing.hosts, &self.routes)?;
        }
        if groups == self.protection {
            return Ok(self.unchanged());
        }
        let mut extra = Changes::new();
        for (device, entry) in &self.devices {
            if entry.table.is_some() {
                extra.entry(*device).or_default().protection = Some(groups.clone());
            }
        }
        let mut input = self.input(pairing, self.routes.clone(), extra);
        input.arms.retain(|group, _| groups.get(*group).is_some());
        input.protection = groups;
        self.plan(&input)
    }

    /// The checks of [ROUTE-86] for one group, in table order, with the
    /// active hosts `hosts` and the routes `routes`. Every endpoint of this
    /// library is audio.
    pub(super) fn check_group(
        &self,
        group: &ProtectGroup,
        hosts: &BTreeMap<EndpointId, DeviceId>,
        routes: &RouteSet,
    ) -> Result<(), ErrorBody> {
        let (main, main_decl) = self.active_decl(hosts, group.main)?;
        let (backup, backup_decl) = self.active_decl(hosts, group.backup)?;
        let sources = main_decl.kind == EndpointKind::Source
            && backup_decl.kind == EndpointKind::Source
            && main_decl.channel_count == backup_decl.channel_count;
        if !sources || main == backup {
            return Err(ErrorBody::from(ErrorCode::BadReference));
        }
        let capabilities = |device: DeviceId| {
            self.devices
                .get(&device)
                .map(|entry| &entry.registration.capabilities)
        };
        for host in [main, backup] {
            if capabilities(host).is_none_or(|caps| caps.master_capable) {
                return Err(ErrorBody::caused_by(ErrorCode::Capability, host));
            }
        }
        for host in [main, backup] {
            if capabilities(host).is_none_or(|caps| !caps.protected_send) {
                return Err(ErrorBody::caused_by(ErrorCode::Capability, host));
            }
        }
        for route in routes.iter().filter(|r| r.source.endpoint == group.main) {
            if let Some(host) = hosts.get(&route.sink.endpoint) {
                self.check_protected_receive(*host)?;
            }
        }
        Ok(())
    }

    /// `CAPABILITY` with key 2 = `device` unless it declares protected
    /// receive (capabilities key 12, [ROUTE-86], [ROUTE-87]).
    pub(super) fn check_protected_receive(&self, device: DeviceId) -> Result<(), ErrorBody> {
        let declares = self
            .devices
            .get(&device)
            .is_some_and(|entry| entry.registration.capabilities.protected_receive);
        if declares {
            Ok(())
        } else {
            Err(ErrorBody::caused_by(ErrorCode::Capability, device))
        }
    }

    /// The group with this ID: from the list, or during the rebuild from a
    /// table that the master has read ([ROUTE-24]).
    fn known_group(&self, group: GroupId) -> Result<ProtectGroup, ErrorBody> {
        if let Some(found) = self.protection.get(group) {
            return Ok(*found);
        }
        if !self.is_rebuilding() {
            return Err(ErrorBody::from(ErrorCode::BadReference));
        }
        self.devices
            .values()
            .filter_map(|entry| entry.table.as_ref())
            .find_map(|table| table.protection.get(group).copied())
            .ok_or(ErrorBody::from(ErrorCode::Busy))
    }

    /// [ROUTE-90] for a report of `group` from `device`.
    fn on_report(&mut self, now: Now, device: DeviceId, group: &ProtectGroup) {
        if self.side(group.id) == Side::Main {
            self.sides.insert(group.id, Side::Backup);
            self.bump_protection();
            self.fan_out(now, group, Side::Backup);
        } else {
            self.switch(now, device, group.id, Side::Backup);
        }
    }

    /// Sends `ProtectSwitch(group, side)` to every device that hosts a
    /// protected sink of the group and to the hosts of both its endpoints
    /// ([ROUTE-90]).
    fn fan_out(&mut self, now: Now, group: &ProtectGroup, side: Side) {
        for device in self.protect_targets(group) {
            self.switch(now, device, group.id, side);
        }
    }

    fn switch(&mut self, now: Now, device: DeviceId, group: GroupId, side: Side) {
        self.switched.insert((device, group), now.mono);
        self.actions.push_back(MasterAction::ProtectSwitch {
            device,
            group,
            side,
        });
    }

    /// The devices of [ROUTE-90] from the master's table copies: each one
    /// with an RX half of the group, and each active host of its main or
    /// backup endpoint.
    fn protect_targets(&self, group: &ProtectGroup) -> BTreeSet<DeviceId> {
        self.devices
            .iter()
            .filter(|(_, entry)| {
                entry.table.as_ref().is_some_and(|table| {
                    let hosts = |endpoint| table.active_endpoints.binary_search(&endpoint).is_ok();
                    hosts(group.main)
                        || hosts(group.backup)
                        || table
                            .rx
                            .iter()
                            .any(|rx| rx.protect.is_some_and(|p| p.group() == group.id))
                })
            })
            .map(|(device, _)| *device)
            .collect()
    }

    fn bump_protection(&mut self) {
        self.revisions.protection = self.revisions.protection.wrapping_add(1);
    }
}
