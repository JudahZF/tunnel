//! The transaction state machine of the master (05 section 9.1).

use alloc::collections::BTreeSet;

use tunnel_types::constants::{COMMIT_LEAD_HARDWARE, COMMIT_LEAD_HOST};
use tunnel_types::{DeviceId, ErrorBody, ErrorCode, LatencyClass, MediaTime, TxnId, TxnReply};

use super::{
    HANDOVER_GRACE, Handover, InFlight, Master, MasterAction, Origin, Phase, Plan, Rebuild,
    Reclaim, STAGE_TIMER, TEST_FLOWS_RETRY,
};
use crate::table::DeviceChanges;
use crate::time::{Now, samples};

impl Master {
    pub(super) fn involves(&self, device: DeviceId) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|f| f.plan.changes.contains_key(&device))
    }

    pub(super) fn is_current(&self, txn: TxnId) -> bool {
        self.in_flight.as_ref().is_some_and(|f| f.txn == txn)
    }

    /// IDLE → STAGING of [ROUTE-48]. Returns true when the transaction
    /// waits for devices.
    pub(super) fn start(&mut self, now: Now, origin: Origin, plan: Plan) -> bool {
        let txn = self.next_txn;
        let Some(next) = txn.checked_next() else {
            if let Origin::Client(ticket) | Origin::Release { ticket, .. } = origin {
                self.reply(ticket, Err(ErrorBody::from(ErrorCode::Internal)));
            }
            return false;
        };
        self.next_txn = next;
        let targets: BTreeSet<DeviceId> = plan
            .changes
            .keys()
            .copied()
            .filter(|d| self.is_online(*d))
            .collect();
        for device in &targets {
            if let Some(changes) = plan
                .changes
                .get(device)
                .and_then(DeviceChanges::to_stage_changes)
            {
                self.actions.push_back(MasterAction::Stage {
                    device: *device,
                    txn,
                    changes,
                });
            }
        }
        self.in_flight = Some(InFlight { txn, origin, plan });
        self.phase = Phase::Staging {
            deadline: now.mono.saturating_add(STAGE_TIMER),
            waiting: targets.clone(),
            targets,
        };
        if matches!(&self.phase, Phase::Staging { waiting, .. } if waiting.is_empty()) {
            self.commit(now);
        }
        self.in_flight.is_some()
    }

    /// STAGING → COMMITTING of [ROUTE-48]: computes T ([ROUTE-49]), sends
    /// Commit, updates the full table and replies to the client.
    ///
    /// A handover ([ROUTE-19]) holds from here: the master answers
    /// `NOT_MASTER` and starts no transaction ([ROUTE-20]). If the Commit
    /// to the target fails, or the master still has authority
    /// [`HANDOVER_GRACE`] after T, the master takes its role back
    /// ([`Master::on_commit_failed`], [`Master::poll`]).
    pub(super) fn commit(&mut self, now: Now) {
        let Phase::Staging { targets, .. } = core::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        let Some(flight) = self.in_flight.take() else {
            return;
        };
        let hardware = targets.iter().all(|d| {
            self.devices.get(d).is_some_and(|e| {
                e.registration.capabilities.latency_class == LatencyClass::Hardware
            })
        });
        let lead = if hardware {
            COMMIT_LEAD_HARDWARE
        } else {
            COMMIT_LEAD_HOST
        };
        let at = now
            .media
            .checked_add(samples(lead, self.rate))
            .and_then(MediaTime::commit_ceil)
            .unwrap_or(MediaTime(u64::MAX / 24 * 24));
        for device in &targets {
            self.actions.push_back(MasterAction::Commit {
                device: *device,
                txn: flight.txn,
                at,
            });
        }

        let plan = &flight.plan;
        for (device, changes) in &plan.changes {
            let lost = !targets.contains(device);
            if let Some(entry) = self.devices.get_mut(device) {
                if let Some(table) = entry.table.as_mut() {
                    changes.apply(table);
                }
                entry.unsynced |= lost;
            }
        }
        self.routes = plan.routes.clone();
        self.config = plan.config;
        self.route_policy.clone_from(&plan.route_policy);
        self.take_protection(&plan.protection, &plan.arms);
        self.next_flow_id = plan.next_flow_id;
        self.test_flows.clone_from(&plan.test_flows);
        if let Origin::Release { device, .. } = flight.origin {
            self.releasing = Some(device);
        }
        if let Some(devices) = &plan.run {
            // ROUTE-71: the run starts when its test flows commit.
            self.preflight
                .start(now.mono, devices.clone(), plan.test_flows.clone());
            self.revisions.preflight = self.revisions.preflight.wrapping_add(1);
        }
        if let Some(target) = plan.handover {
            self.handed_over = Some(Handover {
                target,
                txn: flight.txn,
                deadline: now.mono.saturating_add(lead).saturating_add(HANDOVER_GRACE),
            });
        }
        let r = &mut self.revisions;
        for counter in [
            &mut r.system,
            &mut r.devices,
            &mut r.endpoints,
            &mut r.routes,
            &mut r.flows,
            &mut r.route_policy,
            &mut r.protection,
        ] {
            *counter = counter.wrapping_add(1);
        }
        if let Origin::Client(ticket) = flight.origin {
            self.reply(
                ticket,
                Ok(TxnReply {
                    txn: flight.txn,
                    at,
                    budget: plan.budget,
                }),
            );
        }
        let done = targets.is_empty();
        self.phase = Phase::Committing { waiting: targets };
        self.in_flight = Some(flight);
        if done {
            self.finish_committed(now);
        }
    }

    /// One device answered the Commit, or its Commit failed.
    pub(super) fn commit_answered(&mut self, now: Now, device: DeviceId) {
        if let Phase::Committing { waiting } = &mut self.phase {
            waiting.remove(&device);
            if waiting.is_empty() {
                self.finish_committed(now);
            }
        }
    }

    /// COMMITTING → IDLE: every device answered or failed ([ROUTE-48]).
    /// A release goes on with step 3 of [DISC-34].
    pub(super) fn finish_committed(&mut self, now: Now) {
        let origin = self.in_flight.take().map(|f| f.origin);
        self.phase = Phase::Idle;
        match origin {
            Some(Origin::Rebuild) => self.rebuild = Rebuild::Done,
            Some(Origin::Release { ticket, device }) => self.release_device(ticket, device),
            _ => {}
        }
        self.drive(now);
    }

    /// STAGING → CANCELLING of [ROUTE-48]. The devices that have not sent
    /// their final `StageAck` sent an Error or did not answer.
    pub(super) fn cancel(&mut self, now: Now, failure: ErrorBody) {
        let Phase::Staging {
            targets, waiting, ..
        } = core::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        let Some(txn) = self.in_flight.as_ref().map(|f| f.txn) else {
            return;
        };
        for device in &targets {
            self.actions.push_back(MasterAction::Cancel {
                device: *device,
                txn,
            });
        }
        self.phase = Phase::Cancelling {
            waiting: targets,
            failure,
            failed: waiting,
        };
        if matches!(&self.phase, Phase::Cancelling { waiting, .. } if waiting.is_empty()) {
            self.finish_failed(now);
        }
    }

    /// CANCELLING → IDLE: reply the error to the client ([CTL-38]); a failed
    /// release keeps the device. A failed internal transaction marks each
    /// device that sent an Error or did not answer as unsynced, and the
    /// reconcile of that device pairs all copies again ([ROUTE-48]). The
    /// removal of the test flows is tried again a little later, and a
    /// failed reclaim again without the target.
    pub(super) fn finish_failed(&mut self, now: Now) {
        let Phase::Cancelling {
            failure, failed, ..
        } = core::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        let Some(flight) = self.in_flight.take() else {
            return;
        };
        match flight.origin {
            Origin::Client(ticket) | Origin::Release { ticket, .. } => {
                self.reply(ticket, Err(failure));
            }
            Origin::Rebuild
            | Origin::Reconcile
            | Origin::Cleanup
            | Origin::Maintenance
            | Origin::TestFlows
            | Origin::Reclaim(_) => {
                for device in failed.iter().chain(&failure.device) {
                    if let Some(entry) = self.devices.get_mut(device) {
                        entry.unsynced = true;
                        entry.repair = true;
                    }
                }
            }
        }
        if let Origin::Reclaim(Reclaim::WithTarget(_)) = flight.origin {
            self.reclaim = Some(Reclaim::OwnOnly);
        }
        if flight.origin == Origin::TestFlows {
            self.preflight.stop_test_flows = Some(now.mono.saturating_add(TEST_FLOWS_RETRY));
        }
        // A failed cleanup leaves its items due, so the next work loop runs
        // it again.
        if flight.origin == Origin::Rebuild {
            self.rebuild = Rebuild::Done;
        }
        self.drive(now);
    }
}
