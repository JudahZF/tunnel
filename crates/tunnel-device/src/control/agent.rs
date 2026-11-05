//! The device side of the control driver: boot and restore, system
//! creation, adoption and release on the device, registration and Status,
//! master commands (Stage, Commit, Cancel, reads), the swap at T and its
//! effects on PTP, media and product, and product lookups.

use std::net::SocketAddrV4;

use tunnel_control::{
    AdoptKey, AdoptOffer, Commit, CommitAck, CreateSystem, CreateSystemReply, IdentifyReply,
    InboundRequest, MatchedResponse, Message, ProtectReport, ReadRequest, StageAck, StatusAck,
    SystemSeed, read_chunk, register_destinations,
};
use tunnel_host::media::packet::Discard;
use tunnel_host::product::messages::ProductCommand;
use tunnel_host::ptp::messages::{PtpCommand, PtpEvent, PtpStatus};
use tunnel_host::records::{self, AcceptedEpoch, LastMaster, MasterList};
use tunnel_host::store::{StoreError, StoreKey};
use tunnel_product::{Location, LookupResult};
use tunnel_ptp::{Authority, ClockConfig, Profile, StoredClock};
use tunnel_routing::device::{CommitReply, DeviceOutput, DeviceRouting, StagedTxn};
use tunnel_routing::preflight::ForeignSource;
use tunnel_routing::status::{STATUS_INTERVAL, StatusAssembler};
use tunnel_routing::table::{DeviceContext, empty_table, required_rx_buffer, restore_table};
use tunnel_types::cbor;
use tunnel_types::constants::{MAX_CONTROL_DATAGRAM, TAG_LEN};
use tunnel_types::{
    ClockRole, ControlAddresses, DeviceAddresses, DeviceId, DeviceTable, EndpointDecl, EndpointId,
    Epoch, ErrorBody, ErrorCode, GroupId, Instant, MediaTime, Registration as RegisterBody,
    SenderId, Side, Status, SystemKey, TxnId,
};

use super::{ControlDriver, Member, Purpose};
use crate::device::DeviceError;
use crate::device::ProtectSwitch;

/// The largest `stage-changes` value and the largest `device-table` that
/// the device holds ([CTL-47], [ROUTE-52] row 8). It is far above a full
/// table at the host profile's limits of 64 TX and 64 RX flows.
pub(super) const MAX_TABLE_BYTES: usize = 1 << 20;

/// The largest Status body: the 1400-byte datagram less the tag and an
/// envelope of at most 64 bytes ([CTL-04], [ROUTE-63]).
const STATUS_BODY_LIMIT: usize = MAX_CONTROL_DATAGRAM - TAG_LEN - 64;

/// TAI − UTC in seconds, for `currentUtcOffset` ([TIME-21]).
pub(super) const TAI_UTC_OFFSET: i16 = 37;

/// Where the device is with its master (06 section 7, 05 section 11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Registration {
    /// No master to register with.
    Idle,
    /// Register is pending, or waits `retry_at` ([DISC-32]).
    Registering {
        /// The destinations of [DISC-14], with the receiver's ID when it is
        /// known ([CTL-09]).
        destinations: Vec<(SocketAddrV4, Option<DeviceId>)>,
        /// The destination of the next Register.
        next: usize,
        /// When to send the next Register; `None` while one is pending.
        retry_at: Option<Instant>,
        /// True after a `NOT_MASTER` redirection ([DISC-15]). The device
        /// follows one redirection per attempt: a second `NOT_MASTER` counts
        /// as a failed Register and waits for the retry ([DISC-32]), so two
        /// devices that name each other cannot make a storm.
        redirected: bool,
    },
    /// The master acknowledged Register: Status every second
    /// ([ROUTE-61]).
    Registered {
        /// The master's control address.
        master: SocketAddrV4,
        /// The master's device ID.
        master_id: SenderId,
        /// When to take the next Status values from PTP.
        status_due: Instant,
        /// True while the PTP Status values are on their way.
        taking: bool,
    },
}

impl Registration {
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        match self {
            Self::Idle => None,
            Self::Registering { retry_at, .. } => *retry_at,
            Self::Registered { status_due, .. } => Some(*status_due),
        }
    }
}

/// The state of an adopted device.
#[derive(Debug)]
pub(super) struct Agent {
    pub(super) routing: DeviceRouting,
    /// The committed table at the last swap: the old values of active
    /// endpoints and system config for the next swap.
    committed: DeviceTable,
    /// The clock role that the PTP driver stored last.
    ptp_role: Option<ClockRole>,
    /// The snapshot of `ReadTable` ([CTL-41]): it changes with the table.
    table_snapshot: u32,
    pub(super) registration: Registration,
    assembler: StatusAssembler,
    /// A Commit that waits for T ([ROUTE-51], [CTL-32]).
    held_commit: Option<(TxnId, InboundRequest)>,
}

/// How the clock state machine starts with a system.
#[derive(Clone, Copy, Debug)]
enum ClockStart {
    /// Listening, with the stored clock role and `E_s` (02 section 7.4 rows
    /// 1 and 4).
    Listen(StoredClock),
    /// Master with epoch 1 (row 2, [DISC-10] step 7).
    Create { priority2: u8 },
}

/// The control address of a device in its registration.
pub(super) fn control_address(addresses: &DeviceAddresses) -> SocketAddrV4 {
    SocketAddrV4::new(addresses.a.address, addresses.control_port)
}

impl ControlDriver {
    /// Boot ([ROUTE-32]): loads the stored items. A missing or damaged
    /// membership or key means unadopted ([PROF-24]).
    pub(super) fn restore(&mut self) -> Result<(), DeviceError> {
        self.configured_masters = if self.config.master_addresses.is_empty() {
            records::load::<MasterList>(&*self.store)
                .ok()
                .flatten()
                .unwrap_or_default()
                .0
        } else {
            let list: Vec<SocketAddrV4> = self
                .config
                .master_addresses
                .iter()
                .take(MasterList::MAX)
                .copied()
                .collect();
            records::save(&*self.store, &MasterList(list.clone()))?;
            list
        };
        let membership = usable(records::load::<records::Membership>(&*self.store))?;
        let key = usable(records::load::<SystemKey>(&*self.store))?;
        let (Some(membership), Some(key)) = (membership, key) else {
            return Ok(());
        };
        let master_capable = self.config.capabilities.master_capable;
        let stored_table = self.store.load(StoreKey::Table).ok().flatten();
        let table = restore_table(
            stored_table.as_deref(),
            membership.sample_rate,
            master_capable,
        );
        let restored = cbor::encode(&table);
        if stored_table.as_deref() != Some(restored.as_slice()) {
            self.store.save(StoreKey::Table, &restored)?;
        }
        let accepted_epoch = usable(records::load::<AcceptedEpoch>(&*self.store))?
            .map_or(Epoch(0), |AcceptedEpoch(epoch)| epoch);
        let stored = usable(records::load::<StoredClock>(&*self.store))?.unwrap_or(StoredClock {
            role: table.clock_role,
            epoch: Epoch(0),
        });
        self.last_master =
            usable(records::load::<LastMaster>(&*self.store))?.map(|LastMaster(address)| address);
        self.adoption = tunnel_control::DeviceAdoption::adopted();
        let member = Member {
            system: membership.system,
            key,
            rate: membership.sample_rate,
            ptp_domain: membership.ptp_domain,
        };
        self.join_system(member, table, accepted_epoch, ClockStart::Listen(stored));
        Ok(())
    }

    /// Starts the data plane with a system: media at the system rate with
    /// the committed table from media time 0 ([ROUTE-32] step 2), the clock
    /// state machine, the product channel and its active endpoints
    /// ([PROD-05]), and the device routing.
    fn join_system(
        &mut self,
        member: Member,
        table: DeviceTable,
        accepted_epoch: Epoch,
        start: ClockStart,
    ) {
        let config = self.clock_config(&member, &table);
        // The media handle refuses only when the network thread is stalled;
        // the next commit then carries the table again.
        let _ = self.media.start(member.rate);
        match &mut self.rx {
            Some(rx) => {
                if self.agent.is_some() {
                    // A new system replaces every table of the old one.
                    rx.stop();
                }
                let backend = rx.start(&table, member.rate);
                if self
                    .media
                    .commit_with(&table, MediaTime(0), backend)
                    .is_err()
                {
                    rx.start_failed(&table);
                }
            }
            None => {
                let _ = self.media.commit(&table, MediaTime(0));
            }
        }
        self.ptp.commands.send(match start {
            ClockStart::Listen(stored) => PtpCommand::Start { config, stored },
            ClockStart::Create { priority2 } => PtpCommand::CreateSystem { config, priority2 },
        });
        // The PTP DSCP and multicast TTL of the committed config.
        self.ptp
            .commands
            .send(PtpCommand::SetSystemConfig(table.system_config));
        self.product.commands.send(ProductCommand::Start {
            config: tunnel_product::Config::new(member.key.clone(), member.system, self.id),
            dscp: table.system_config.dscp_control,
            rate: member.rate,
        });
        for endpoint in &table.active_endpoints {
            self.product
                .commands
                .send(ProductCommand::SetEndpointActive {
                    endpoint: *endpoint,
                    active: true,
                    at: MediaTime(0),
                });
        }
        self.agent = Some(Agent {
            routing: DeviceRouting::new(table.clone(), accepted_epoch, MAX_TABLE_BYTES),
            committed: table,
            ptp_role: None,
            table_snapshot: 0,
            registration: Registration::Idle,
            assembler: StatusAssembler::new(),
            held_commit: None,
        });
        self.member = Some(member);
    }

    /// The configuration of the clock state machine.
    fn clock_config(&mut self, member: &Member, table: &DeviceTable) -> ClockConfig {
        let control = |address| SocketAddrV4::new(address, self.config.ports.control);
        ClockConfig {
            device_id: self.id,
            profile: Profile::Tunnel {
                system_id: member.system,
                key: member.key.clone(),
                master_capable: self.config.capabilities.master_capable,
                control: ControlAddresses {
                    a: control(self.config.interfaces.a.address),
                    b: self.config.interfaces.b.map(|b| control(b.address)),
                },
            },
            domain: member.ptp_domain,
            latency_class: self.config.capabilities.latency_class,
            transparent_clocks: table.system_config.transparent_clocks,
            utc_offset: Some(TAI_UTC_OFFSET),
            seed: u64::from_le_bytes(self.random.array()),
        }
    }

    /// Stores the system state before the device answers ([DISC-10] step 5,
    /// [DISC-23], [PROF-22]).
    fn store_system(
        &self,
        member: &Member,
        table: &DeviceTable,
        stored: StoredClock,
        master: Option<SocketAddrV4>,
    ) -> Result<(), StoreError> {
        let store = &*self.store;
        records::save(store, &member.key)?;
        records::save(
            store,
            &records::Membership {
                system: member.system,
                sample_rate: member.rate,
                ptp_domain: member.ptp_domain,
            },
        )?;
        records::save(store, &stored)?;
        records::save(store, &AcceptedEpoch(Epoch(0)))?;
        records::save(store, table)?;
        match master {
            Some(address) => records::save(store, &LastMaster(address)),
            None => Ok(()),
        }
    }

    /// `IdentifyReply` ([DISC-06]).
    pub(super) fn identify_reply(&self) -> IdentifyReply {
        IdentifyReply {
            info: self.config.info.clone(),
            capabilities: self.config.capabilities.clone(),
            state: self.adoption.state(),
            system: self.member.as_ref().map(|member| member.system),
        }
    }

    /// `CreateSystem` ([DISC-10]): checks, makes the system, stores it,
    /// replies, and starts the clock state machine as master with epoch 1.
    pub(super) fn on_create_system(&mut self, request: CreateSystem) -> Message {
        let seed = SystemSeed {
            system_id: self.random.array(),
            system_key: self.random.array(),
        };
        let new = match self
            .adoption
            .on_create_system(&request, &self.config.capabilities, seed)
        {
            Ok(new) => new,
            Err(code) => return Message::Error(code.into()),
        };
        let member = Member {
            system: new.system,
            key: new.system_key,
            rate: new.sample_rate,
            ptp_domain: new.ptp_domain,
        };
        let mut table = empty_table(new.sample_rate, self.config.capabilities.master_capable);
        table.clock_role = new.clock_role;
        table.system_config = new.system_config;
        let stored = StoredClock {
            role: new.clock_role,
            epoch: new.epoch,
        };
        if self.store_system(&member, &table, stored, None).is_err() {
            self.adoption.release();
            return Message::Error(ErrorCode::Internal.into());
        }
        let system = member.system;
        self.join_system(
            member,
            table,
            Epoch(0),
            ClockStart::Create {
                priority2: new.clock_role.priority2,
            },
        );
        Message::CreateSystemReply(CreateSystemReply { system })
    }

    /// `AdoptOffer` ([DISC-22]).
    pub(super) fn on_adopt_offer(
        &mut self,
        now: Instant,
        request: &InboundRequest,
        offer: &AdoptOffer,
    ) -> Message {
        let ephemeral = self.random.array();
        match self.adoption.on_offer(now, request, offer, ephemeral) {
            Ok(accept) => Message::AdoptAccept(accept),
            Err(code) => Message::Error(code.into()),
        }
    }

    /// `AdoptKey` ([DISC-22] to [DISC-25]): stores the system before the
    /// reply, which then goes out tagged with the new key, and enters the
    /// listening state with priority1 128 (255 when not master-capable).
    pub(super) fn on_adopt_key(&mut self, now: Instant, key: &AdoptKey) -> Message {
        let adopted =
            match self
                .adoption
                .on_key(now, self.id, key, &self.config.capabilities.sample_rates)
            {
                Ok(adopted) => adopted,
                Err(code) => return Message::Error(code.into()),
            };
        let member = Member {
            system: adopted.system,
            key: adopted.system_key,
            rate: adopted.sample_rate,
            ptp_domain: adopted.ptp_domain,
        };
        let mut table = empty_table(adopted.sample_rate, self.config.capabilities.master_capable);
        table.clock_role.priority2 = adopted.priority2;
        let stored = StoredClock {
            role: table.clock_role,
            epoch: Epoch(0),
        };
        if self
            .store_system(&member, &table, stored, Some(adopted.master_address))
            .is_err()
        {
            self.adoption.release();
            return Message::Error(ErrorCode::Internal.into());
        }
        self.last_master = Some(adopted.master_address);
        self.join_system(member, table, Epoch(0), ClockStart::Listen(stored));
        Message::AdoptDone
    }

    /// Release ([DISC-35]), after the Ack: wipes the system state, stops PTP,
    /// media and the product channel, and becomes unadopted. The device ID
    /// and the configured master addresses stay.
    pub(super) fn leave_system(&mut self, now: Instant) {
        // The erase goes on with every key when one fails.
        let _ = records::wipe_membership(&*self.store);
        self.stop_authority(now);
        self.take_purposes(|purpose| {
            matches!(
                purpose,
                Purpose::Register | Purpose::Status | Purpose::Resolve(_)
            )
        });
        self.ptp.commands.send(PtpCommand::Stop);
        self.media.stop();
        if let Some(rx) = &mut self.rx {
            rx.stop();
        }
        self.product.commands.send(ProductCommand::Stop);
        self.adoption.release();
        self.agent = None;
        self.member = None;
        self.grandmaster = None;
        self.clock_state = None;
        self.clock_offset = None;
        self.last_master = None;
    }

    /// `ReadEndpoints` ([ROUTE-55]). The endpoints are fixed while the
    /// device runs, so the config version is the snapshot ([CTL-41]).
    pub(super) fn on_read_endpoints(&self, read: ReadRequest) -> Message {
        let value = cbor::encode(&self.config.endpoints);
        chunk_reply(read_chunk(&value, self.config_version, read))
    }

    /// `ReadTable` ([ROUTE-22], [ROUTE-28]).
    pub(super) fn on_read_table(&self, read: ReadRequest) -> Message {
        let Some(agent) = &self.agent else {
            return Message::Error(ErrorCode::BadState.into());
        };
        let value = cbor::encode(agent.routing.table());
        chunk_reply(read_chunk(&value, agent.table_snapshot, read))
    }

    /// The endpoints that Stage validation sees: the configured ones, and
    /// the preflight endpoint while master ([ROUTE-60]).
    pub(super) fn declared_endpoints(&self) -> Vec<EndpointDecl> {
        let mut endpoints = self.config.endpoints.clone();
        if let Some(runtime) = &self.master {
            endpoints.push(runtime.master.preflight_endpoint().clone());
        }
        endpoints
    }

    /// One Stage chunk with the master's `epoch` ([ROUTE-51], [ROUTE-52]).
    /// Also the master's own stage, chunk by chunk ([CTL-37]). With a
    /// packet backend, the validated table of the last chunk goes to it
    /// before the device stages it, so the `StageAck` follows its answer.
    pub(super) fn stage(
        &mut self,
        now: Instant,
        epoch: Epoch,
        chunk: &tunnel_types::Stage,
    ) -> Result<u32, ErrorCode> {
        let mono = now;
        let now = self.routing_now(now);
        let endpoints = self.declared_endpoints();
        let (Some(agent), Some(member)) = (self.agent.as_mut(), self.member.as_ref()) else {
            return Err(ErrorCode::BadState);
        };
        let context = DeviceContext {
            capabilities: &self.config.capabilities,
            has_path_b: self.config.interfaces.b.is_some(),
            endpoints: &endpoints,
            rx_buffer_samples: required_rx_buffer(member.rate),
            max_table_bytes: MAX_TABLE_BYTES,
        };
        let rate = member.rate;
        let rx = &mut self.rx;
        let result = agent
            .routing
            .on_stage_checked(now, epoch, chunk, &context, |candidate| {
                rx.as_mut()
                    .map_or(Ok(()), |rx| rx.stage(mono, rate, candidate))
            });
        if let Some(rx) = rx {
            rx.sync(agent.routing.staged(), Discard::Superseded);
        }
        result
    }

    /// Stage from the master: `StageAck` with the next offset, or Error.
    pub(super) fn on_stage(
        &mut self,
        now: Instant,
        epoch: Epoch,
        chunk: &tunnel_types::Stage,
    ) -> Message {
        match self.stage(now, epoch, chunk) {
            Ok(next) => Message::StageAck(StageAck {
                txn: chunk.txn,
                next,
            }),
            Err(code) => Message::Error(code.into()),
        }
    }

    /// Accepts Commit(`txn`, T) ([ROUTE-51], [ROUTE-53]). Media gets the new
    /// table now, with activation T, because it selects RX maps by
    /// timestamp. A Commit before T waits: its answer goes at T.
    pub(super) fn commit(&mut self, now: Instant, txn: TxnId, at: MediaTime) -> CommitReply {
        let now = self.routing_now(now);
        let Some(agent) = self.agent.as_mut() else {
            return CommitReply::UnknownTxn;
        };
        let reply = agent.routing.on_commit(now, txn, at);
        let waiting = agent
            .held_commit
            .as_ref()
            .is_some_and(|(held, _)| *held == txn);
        let table = match reply {
            CommitReply::Ack { .. } => Some(agent.routing.table()),
            CommitReply::Wait if !waiting => agent.routing.pending_commit().map(|(table, _)| table),
            CommitReply::Wait | CommitReply::UnknownTxn => None,
        };
        if let Some(table) = table {
            match &mut self.rx {
                // The participant hands the table to media and arms its
                // owner; it reports every failure to the backend.
                Some(rx) => {
                    let target = match agent.routing.staged() {
                        Some(StagedTxn::CommitWait(target, _)) => target,
                        // A late commit swapped at once.
                        _ => table.version,
                    };
                    rx.commit(now, target, at, table, &mut self.media);
                }
                // Stage validation has checked the layout ([ROUTE-52]).
                None => {
                    let _ = self.media.commit(table, at);
                }
            }
        }
        reply
    }

    /// Commit from the master: `CommitAck` now, at T, or Error.
    pub(super) fn on_commit(
        &mut self,
        now: Instant,
        request: &InboundRequest,
        body: Commit,
    ) -> Option<Message> {
        match self.commit(now, body.txn, body.at) {
            CommitReply::Ack { late } => Some(Message::CommitAck(CommitAck {
                txn: body.txn,
                late,
            })),
            CommitReply::Wait => {
                if let Some(agent) = &mut self.agent {
                    agent.held_commit = Some((body.txn, request.clone()));
                }
                None
            }
            CommitReply::UnknownTxn => Some(Message::Error(ErrorCode::UnknownTxn.into())),
        }
    }

    /// An output of the device routing.
    /// `ProtectSwitch` from the master, or from the master's own routing
    /// ([CTL-49], 03 AB-31, AB-32): accepted in every staging state, never
    /// `BUSY`, answered with Ack. The receiver cuts at its next group slot;
    /// a device that hosts the group's main or backup endpoint gives the
    /// group and the side to its app. Nothing else in Tunnel changes.
    pub(super) fn on_protect_switch(&mut self, group: GroupId, side: Side) -> Message {
        // A media that has not started has no protected RX half; one that
        // does not take changes is stalled. The Status repair sends the
        // command again ([ROUTE-91]).
        let _ = self.media.protect_switch(group, side);
        let sends = self.agent.as_ref().is_some_and(|agent| {
            let table = agent.routing.table();
            table.protection.get(group).is_some_and(|g| {
                [g.main, g.backup]
                    .iter()
                    .any(|e| table.active_endpoints.binary_search(e).is_ok())
            })
        });
        if sends {
            // The app may have dropped its end: it does not want them.
            let _ = self.switches.send(ProtectSwitch { group, side });
        }
        Message::Ack
    }

    /// AB-27: each group that the receiver cut to the backup by itself goes
    /// to the master at once as `ProtectReport`; on the master's own device,
    /// to its routing master ([CTL-37]). Unregistered, the device cannot
    /// report: the split-mix alarm follows (AB-33).
    pub(super) fn report_cuts(&mut self, now: Instant) {
        let cuts: Vec<(GroupId, MediaTime)> = self.media.cuts().collect();
        for (group, at) in cuts {
            if self.master.is_some() {
                let own = self.id;
                let routing_now = self.routing_now(now);
                if let Some(runtime) = &mut self.master {
                    // A group that the master does not know yet waits for
                    // the Status repair ([ROUTE-91]).
                    let _ = runtime.master.on_protect_report(routing_now, own, group);
                }
                continue;
            }
            let destination = self
                .agent
                .as_ref()
                .and_then(|agent| match agent.registration {
                    Registration::Registered {
                        master, master_id, ..
                    } => Some((master, master_id)),
                    _ => None,
                });
            if let Some((master, master_id)) = destination {
                self.request(
                    now,
                    master,
                    Some(master_id),
                    &Message::ProtectReport(ProtectReport { group, at }),
                    Purpose::Protect,
                );
            }
        }
    }

    pub(super) fn on_device_output(&mut self, now: Instant, output: DeviceOutput) {
        match output {
            // Group changes follow the table. They run on this thread; a
            // join that the OS refuses is tried again by the handle. The
            // only error is media not started, before adoption.
            DeviceOutput::Join { path, group } => {
                let _ = self.media.join(path, group);
            }
            DeviceOutput::Leave { path, group } => {
                let _ = self.media.leave(path, group);
            }
            DeviceOutput::Commit { table, at } => self.on_swap(table, at),
            DeviceOutput::CommitAck { txn, late } => self.on_commit_done(now, txn, late),
            DeviceOutput::StoreAcceptedEpoch(epoch) => {
                // ROUTE-09: stored before any answer of this epoch. An I/O
                // error leaves the old value, which only makes the device
                // stricter.
                let _ = records::raise_accepted_epoch(&*self.store, epoch);
            }
            DeviceOutput::Register(master) => self.start_registration(now, master),
        }
    }

    /// The swap at T ([ROUTE-53]): stores the table ([ROUTE-30]), and
    /// applies the clock role, the system config and the active endpoints
    /// to PTP and the product channel from T.
    fn on_swap(&mut self, table: DeviceTable, at: MediaTime) {
        let Some(agent) = self.agent.as_mut() else {
            return;
        };
        if let Some(rx) = &mut self.rx {
            rx.swapped(table.version, at);
        }
        let old = std::mem::replace(&mut agent.committed, table);
        let table = &agent.committed;
        agent.table_snapshot = agent.table_snapshot.wrapping_add(1);
        // A failed write keeps the old table; the next commit or clock role
        // change writes it again.
        let _ = records::save(&*self.store, table);
        if table.clock_role != agent.ptp_role.unwrap_or(old.clock_role) {
            self.ptp
                .commands
                .send(PtpCommand::SetClockRole(table.clock_role));
        }
        if table.system_config != old.system_config {
            self.ptp
                .commands
                .send(PtpCommand::SetSystemConfig(table.system_config));
            self.product.commands.send(ProductCommand::SetDscp {
                dscp: table.system_config.dscp_control,
                at,
            });
        }
        let changed = |from: &DeviceTable, to: &DeviceTable| -> Vec<EndpointId> {
            from.active_endpoints
                .iter()
                .filter(|e| !to.active_endpoints.contains(e))
                .copied()
                .collect()
        };
        for (endpoints, active) in [(changed(table, &old), true), (changed(&old, table), false)] {
            for endpoint in endpoints {
                self.product
                    .commands
                    .send(ProductCommand::SetEndpointActive {
                        endpoint,
                        active,
                        at,
                    });
            }
        }
    }

    /// A Commit that waited for T is done: answer the master, or tell the
    /// own master ([CTL-37]).
    fn on_commit_done(&mut self, now: Instant, txn: TxnId, late: bool) {
        let routing_now = self.routing_now(now);
        if let Some(runtime) = &mut self.master
            && runtime.own_commit == Some(txn)
        {
            runtime.own_commit = None;
            runtime.master.on_commit_ack(routing_now, self.id, txn);
            return;
        }
        let held = self.agent.as_mut().and_then(|agent| {
            agent
                .held_commit
                .take_if(|(held, _)| *held == txn)
                .map(|(_, request)| request)
        });
        if let Some(request) = held {
            self.respond(now, &request, &Message::CommitAck(CommitAck { txn, late }));
        }
    }

    /// An event of the PTP driver.
    pub(super) fn on_ptp_event(&mut self, now: Instant, event: &PtpEvent) {
        let routing_now = self.routing_now(now);
        match *event {
            PtpEvent::Authority(Authority::Start { epoch }) => self.start_authority(now, epoch),
            PtpEvent::Authority(Authority::Stop) => self.stop_authority(now),
            PtpEvent::Authority(Authority::NewEpoch { epoch }) => {
                if let Some(runtime) = &mut self.master {
                    runtime.master.raise_epoch(routing_now, epoch);
                }
            }
            PtpEvent::Grandmaster(grandmaster) => {
                self.grandmaster = grandmaster;
                if let Some(agent) = &mut self.agent {
                    agent.routing.on_grandmaster(grandmaster);
                    let accepted = agent.routing.accepted_master();
                    self.sync_rx(Discard::Authority);
                    // With no accepted master, the device stops talking to
                    // the old one. A Register output (ROUTE-09 last row)
                    // starts again in the settle that follows.
                    if accepted.is_none() {
                        self.stop_registration();
                    }
                }
            }
            PtpEvent::State(state) => self.clock_state = Some(state),
            PtpEvent::Stored(stored) => {
                if let Some(agent) = &mut self.agent {
                    agent.routing.set_clock_role(stored.role);
                    agent.ptp_role = Some(stored.role);
                    agent.committed.clock_role = stored.role;
                    agent.table_snapshot = agent.table_snapshot.wrapping_add(1);
                    // ROUTE-30: the clock role is stored with the table.
                    let _ = records::save(&*self.store, agent.routing.table());
                }
            }
            PtpEvent::Status(status) => self.on_ptp_status(now, status),
            // PF-2 runs on the master at all times ([NET-24]).
            PtpEvent::ForeignAnnounce(foreign) => {
                if let Some(runtime) = &mut self.master {
                    let source = ForeignSource {
                        clock: foreign.source.clock,
                        address: foreign.address,
                    };
                    runtime.master.on_foreign_announce(routing_now, source);
                }
            }
            // A refused role or system creation needs no action: Stage
            // validation checks roles first ([TIME-17]).
            PtpEvent::NotMasterCapable | PtpEvent::RoleRejected(_) => {}
        }
    }

    /// The Status values of PTP: send Status to the master when it is due
    /// ([ROUTE-61], [ROUTE-62]), or, on the master, give its own values to
    /// the routing master for telemetry ([ROUTE-69]).
    fn on_ptp_status(&mut self, now: Instant, status: Option<PtpStatus>) {
        let Some(status) = status else {
            self.clock_state = None;
            self.clock_offset = None;
            return;
        };
        self.clock_state = Some(status.state);
        self.clock_offset = Some(status.offset_ns);
        let own = self
            .master
            .as_mut()
            .is_some_and(|runtime| std::mem::take(&mut runtime.taking_status));
        let Some(agent) = &mut self.agent else {
            return;
        };
        let destination = match &mut agent.registration {
            Registration::Registered {
                master,
                master_id,
                taking: taking @ true,
                ..
            } => {
                *taking = false;
                Some((*master, *master_id))
            }
            _ => None,
        };
        if !own && destination.is_none() {
            return;
        }
        let base = Status {
            config_version: self.config_version,
            table_version: agent.routing.table().version,
            clock_state: status.state,
            offset_ns: status.offset_ns,
            rx_stats: Vec::new(),
            links: status.links,
            counters: self.media_stats.as_ref().map(|stats| stats.counters),
            protection: self.protection.clone(),
        };
        let rx = self
            .media_stats
            .as_ref()
            .map(|stats| stats.rx.as_slice())
            .unwrap_or_default();
        let body = agent.assembler.assemble(base, rx, STATUS_BODY_LIMIT);
        if own {
            let routing_now = self.routing_now(now);
            if let Some(runtime) = &mut self.master {
                runtime.master.on_own_status(routing_now, body);
            }
        } else if let Some((master, master_id)) = destination {
            self.request(
                now,
                master,
                Some(master_id),
                &Message::Status(body),
                Purpose::Status,
            );
        }
    }

    /// The Register body ([DISC-30]).
    pub(super) fn registration_body(&self) -> RegisterBody {
        let interfaces = &self.config.interfaces;
        let ports = &self.config.ports;
        RegisterBody {
            info: self.config.info.clone(),
            capabilities: self.config.capabilities.clone(),
            addresses: DeviceAddresses {
                a: interfaces.a,
                b: interfaces.b,
                control_port: ports.control,
                media_port: ports.media,
                product_port: ports.product,
            },
            config_version: self.config_version,
            endpoint_count: u16::try_from(self.config.endpoints.len()).unwrap_or(u16::MAX),
            table_version: self
                .agent
                .as_ref()
                .map(|agent| agent.routing.table().version)
                .unwrap_or_default(),
        }
    }

    /// Starts to register with `master` ([DISC-14], [DISC-29]).
    fn start_registration(&mut self, now: Instant, master: DeviceId) {
        self.stop_registration();
        let grandmaster = self.grandmaster.filter(|g| g.device == master);
        let destinations = register_destinations(
            grandmaster.map(|g| g.control),
            &self.config.interfaces.a,
            self.last_master,
            &self.configured_masters,
        )
        .into_iter()
        .map(|address| (address, grandmaster.map(|g| g.device)))
        .collect();
        if let Some(agent) = &mut self.agent {
            agent.registration = Registration::Registering {
                destinations,
                next: 0,
                retry_at: Some(now),
                redirected: false,
            };
        }
        self.send_register(now);
    }

    /// Registers again with the current master: after `StatusAck` key 0 =
    /// false ([ROUTE-64]) or an Error to Status.
    fn reregister(&mut self, now: Instant) {
        let master = self
            .agent
            .as_ref()
            .and_then(|agent| agent.routing.accepted_master())
            .map(|(device, _)| device)
            .or_else(|| self.grandmaster.filter(|g| g.established).map(|g| g.device));
        match master {
            Some(master) => self.start_registration(now, master),
            None => self.stop_registration(),
        }
    }

    /// Stops registration and Status: with no accepted master, and while
    /// the device is master itself.
    pub(super) fn stop_registration(&mut self) {
        self.take_purposes(|purpose| matches!(purpose, Purpose::Register | Purpose::Status));
        if let Some(agent) = &mut self.agent {
            agent.registration = Registration::Idle;
        }
    }

    /// Sends Register to the next destination, when it is due.
    fn send_register(&mut self, now: Instant) {
        let body = self.registration_body();
        let Some(agent) = &mut self.agent else {
            return;
        };
        let Registration::Registering {
            destinations,
            next,
            retry_at,
            ..
        } = &mut agent.registration
        else {
            return;
        };
        if retry_at.is_none_or(|at| at > now) {
            return;
        }
        let Some(&(destination, to)) = destinations.get(*next % destinations.len().max(1)) else {
            // No destination yet: wait for G or a configured address.
            *retry_at = Some(now.saturating_add(tunnel_control::REGISTER_RETRY));
            return;
        };
        *retry_at = None;
        self.request(
            now,
            destination,
            to.map(SenderId::from),
            &Message::Register(body),
            Purpose::Register,
        );
    }

    /// The answer to Register ([DISC-15], [DISC-32], [DISC-13]).
    ///
    /// [DISC-15]: on `NOT_MASTER` with key 3 the next Register goes to that
    /// address at once. This runtime follows one redirection per attempt;
    /// a second `NOT_MASTER` before an Ack is a failed Register, and the
    /// device tries the next destination 1 s later ([DISC-32]).
    pub(super) fn on_register_response(&mut self, now: Instant, response: &MatchedResponse) {
        match &response.message {
            Message::Ack => {
                if let Some(agent) = &mut self.agent {
                    agent.registration = Registration::Registered {
                        master: response.source,
                        master_id: response.header.sender,
                        status_due: now.saturating_add(STATUS_INTERVAL),
                        taking: false,
                    };
                }
                if self.last_master != Some(response.source) {
                    self.last_master = Some(response.source);
                    // DISC-13: a lost write only costs a slower Register
                    // after the next boot.
                    let _ = records::save(&*self.store, &LastMaster(response.source));
                }
            }
            Message::Error(ErrorBody {
                code,
                master: Some(master),
                ..
            }) if code.effective() == ErrorCode::NotMaster => {
                let Some(agent) = &mut self.agent else {
                    return;
                };
                if let Registration::Registering {
                    redirected: false, ..
                } = agent.registration
                {
                    agent.registration = Registration::Registering {
                        destinations: vec![(*master, None)],
                        next: 0,
                        retry_at: Some(now),
                        redirected: true,
                    };
                    self.send_register(now);
                } else {
                    self.on_register_failed(now);
                }
            }
            _ => self.on_register_failed(now),
        }
    }

    /// Register failed: a new one 1 s later, to the next destination
    /// ([DISC-32]).
    pub(super) fn on_register_failed(&mut self, now: Instant) {
        if let Some(Agent {
            registration: Registration::Registering { next, retry_at, .. },
            ..
        }) = &mut self.agent
        {
            *next += 1;
            *retry_at = Some(now.saturating_add(tunnel_control::REGISTER_RETRY));
        }
    }

    /// The answer to Status ([ROUTE-64]).
    pub(super) fn on_status_response(&mut self, now: Instant, response: &MatchedResponse) {
        match &response.message {
            Message::StatusAck(StatusAck { registered: true }) => {}
            _ => self.reregister(now),
        }
    }

    /// The timers of the device side: staged expiry and the swap at T
    /// ([ROUTE-51]), Register retries, and Status every second.
    pub(super) fn run_agent_timers(&mut self, now: Instant) {
        let routing_now = self.routing_now(now);
        let Some(agent) = &mut self.agent else {
            return;
        };
        // An arming that reaches T fails before the swap at T.
        if let Some(rx) = &mut self.rx {
            rx.run(routing_now, &mut self.media);
        }
        agent.routing.poll(routing_now);
        if let Some(rx) = &mut self.rx {
            rx.sync(agent.routing.staged(), Discard::Expired);
        }
        match &mut agent.registration {
            Registration::Registering { .. } => self.send_register(now),
            Registration::Registered {
                status_due, taking, ..
            } if *status_due <= now => {
                *status_due = now.saturating_add(STATUS_INTERVAL);
                *taking = true;
                self.ptp.commands.send(PtpCommand::TakeStatus);
            }
            Registration::Registered { .. } | Registration::Idle => {}
        }
    }

    /// A product lookup ([PROD-40], [ROUTE-68]): the master answers it
    /// itself; another device asks its master.
    pub(super) fn on_lookup(&mut self, now: Instant, endpoint: EndpointId) {
        if let Some(runtime) = &self.master {
            let result = lookup_result(runtime.master.resolve(endpoint).map_err(|e| e.code));
            self.product
                .commands
                .send(ProductCommand::LookupResult { endpoint, result });
            return;
        }
        let master = match self.agent.as_ref().map(|agent| &agent.registration) {
            Some(Registration::Registered {
                master, master_id, ..
            }) => Some((*master, *master_id)),
            _ => None,
        };
        let Some((master, master_id)) = master else {
            self.product.commands.send(ProductCommand::LookupResult {
                endpoint,
                result: LookupResult::Failed,
            });
            return;
        };
        self.request(
            now,
            master,
            Some(master_id),
            &Message::ResolveEndpoint(tunnel_control::ResolveEndpoint { endpoint }),
            Purpose::Resolve(endpoint),
        );
    }

    /// The answer to `ResolveEndpoint`, or its failure (`None`).
    pub(super) fn on_resolve_response(
        &mut self,
        endpoint: EndpointId,
        response: Option<&MatchedResponse>,
    ) {
        let result = match response.map(|r| &r.message) {
            Some(Message::ResolveReply(reply)) => lookup_result(Ok(*reply)),
            Some(Message::Error(error)) => lookup_result(Err(error.code)),
            _ => LookupResult::Failed,
        };
        self.product
            .commands
            .send(ProductCommand::LookupResult { endpoint, result });
    }
}

/// The product channel's view of a resolve ([PROD-40]): `ResolveReply`
/// gives `Found`, `UNKNOWN_ENDPOINT` gives `NotFound`, anything else
/// `Failed`.
fn lookup_result(
    result: Result<tunnel_types::ResolveReply, tunnel_types::ErrorBodyCode>,
) -> LookupResult {
    match result {
        Ok(reply) => LookupResult::Found(Location {
            host: reply.host,
            addr: reply.a,
        }),
        Err(code) if code.effective() == ErrorCode::UnknownEndpoint => LookupResult::NotFound,
        Err(_) => LookupResult::Failed,
    }
}

/// The answer to a chunked read ([CTL-40] to [CTL-43]).
pub(super) fn chunk_reply(chunk: Result<tunnel_control::Chunk, ErrorCode>) -> Message {
    match chunk {
        Ok(chunk) => Message::Chunk(chunk),
        Err(code) => Message::Error(code.into()),
    }
}

/// A stored record that may be damaged: a damaged one counts as none
/// ([PROF-24]); only I/O errors stop the boot.
fn usable<R>(record: Result<Option<R>, StoreError>) -> Result<Option<R>, StoreError> {
    match record {
        Err(StoreError::Corrupt(_)) => Ok(None),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tunnel_types::{ErrorBodyCode, ResolveReply};

    use super::*;

    /// [PROD-40]: `ResolveReply` gives `Found` with the path A product
    /// address, `UNKNOWN_ENDPOINT` gives `NotFound`, every other error
    /// (also an unlisted code, [CTL-48]) gives `Failed`.
    #[test]
    fn lookup_results_follow_prod_40() {
        let host = DeviceId([2, 0, 0, 0, 0, 0, 0, 9]);
        let a = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 9), 5142);
        let reply = ResolveReply {
            endpoint: EndpointId([1; 16]),
            host,
            a,
            b: None,
        };
        assert_eq!(
            lookup_result(Ok(reply)),
            LookupResult::Found(Location { host, addr: a })
        );
        assert_eq!(
            lookup_result(Err(ErrorCode::UnknownEndpoint.into())),
            LookupResult::NotFound
        );
        for code in [
            ErrorBodyCode::Listed(ErrorCode::NotMaster),
            ErrorBodyCode::Unlisted(900),
        ] {
            assert_eq!(lookup_result(Err(code)), LookupResult::Failed);
        }
    }
}
