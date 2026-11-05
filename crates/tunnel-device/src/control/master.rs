//! The master runtime of the control driver: authority start and stop, the
//! master requests of clients and devices, and the actions of
//! `tunnel_routing::master::Master`: Stage, Commit and Cancel to devices,
//! chunked reads, adoption steps, Release, and client replies.

use std::collections::BTreeMap;
use std::net::SocketAddrV4;

use tunnel_control::{
    AdoptRequest, AdoptingSystem, Cancel, ChunkedRead, Commit, InboundRequest, MasterAdoption,
    MasterStep, MatchedResponse, Message, ProtectSide, ReadProgress, ReadRequest, StageAck,
    StageWriter, StatusAck, WriteProgress, read_chunk,
};
use tunnel_host::media::packet::Discard;
use tunnel_host::ptp::messages::PtpCommand;
use tunnel_host::records;
use tunnel_routing::Now;
use tunnel_routing::device::CommitReply;
use tunnel_routing::master::{
    AdoptedDevice, ClientRequest, Master, MasterAction, MasterSetup, ReadKind, Ticket,
};
use tunnel_routing::status::STATUS_INTERVAL;
use tunnel_types::cbor;
use tunnel_types::{
    DeviceId, DeviceTable, EndpointDecl, EndpointId, Epoch, ErrorBody, ErrorCode, Instant,
    MediaTime, StageChanges, TxnId, TxnReply,
};

use super::agent::{TAI_UTC_OFFSET, chunk_reply, control_address};
use super::{ControlDriver, Purpose};

/// The longest value that the master reads from a device.
const MAX_READ: u32 = 1 << 20;

/// How often a chunked read starts again after a changed snapshot or a bad
/// chunk before it fails ([CTL-42]).
const MAX_READ_RESTARTS: u8 = 4;

/// A client request that waits in the master's queue for its reply
/// ([ROUTE-03]).
#[derive(Debug)]
enum Waiting {
    /// `RouteRequest`, `SetActive`, `SetRoles`, `SetSystemConfig` or
    /// `SetRoutePolicy`: answered with `TxnReply` ([ROUTE-35]).
    Txn(InboundRequest),
    /// `AdoptRequest`, `ReleaseRequest` or `RunPreflight`: answered with Ack
    /// ([DISC-18], [DISC-34], [ROUTE-71]).
    Ack(InboundRequest),
}

impl Waiting {
    fn into_client(self) -> InboundRequest {
        match self {
            Self::Txn(client) | Self::Ack(client) => client,
        }
    }
}

/// The master runtime: the routing master and what the control layer
/// keeps for it.
#[derive(Debug)]
pub(super) struct MasterRuntime {
    pub(super) master: Master,
    /// The epoch at the last settle: a change drops the Stage, Commit,
    /// Cancel and read requests of the old epoch ([ROUTE-12]).
    epoch: Epoch,
    /// The control address of each registered device.
    addresses: BTreeMap<DeviceId, SocketAddrV4>,
    waiting: BTreeMap<Ticket, Waiting>,
    next_ticket: u64,
    /// The own device's Commit that waits for T ([CTL-37]).
    pub(super) own_commit: Option<TxnId>,
    /// When to take the own Status values from PTP for telemetry
    /// ([ROUTE-69]).
    status_due: Instant,
    /// True while the own Status values are on their way.
    pub(super) taking_status: bool,
}

impl MasterRuntime {
    /// When the master next has timer work.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.master
            .next_deadline()
            .into_iter()
            .chain([self.status_due])
            .min()
    }

    /// Queues a state-changing client request ([ROUTE-03]). Returns the
    /// answer to send now: an Error when the master refuses it at once.
    fn submit(&mut self, now: Now, request: ClientRequest, waiting: Waiting) -> Option<Message> {
        let ticket = Ticket(self.next_ticket);
        self.next_ticket += 1;
        match self.master.submit(now, ticket, request) {
            Ok(()) => {
                self.waiting.insert(ticket, waiting);
                None
            }
            Err(error) => Some(Message::Error(error)),
        }
    }
}

/// A master command to one device, and its progress.
#[derive(Debug)]
pub(super) struct Command {
    device: DeviceId,
    /// The master's epoch when it was sent.
    epoch: Epoch,
    kind: CommandKind,
}

#[derive(Debug)]
enum CommandKind {
    /// Stage chunks, one at a time ([CTL-45]).
    Stage {
        txn: TxnId,
        writer: StageWriter,
    },
    Commit {
        txn: TxnId,
    },
    Cancel {
        txn: TxnId,
    },
    /// A chunked read ([CTL-40] to [CTL-43]).
    Read {
        kind: ReadKind,
        read: ChunkedRead,
        restarts: u8,
    },
}

/// One adoption in progress: steps 1 to 4 of [DISC-18] for a queued
/// `AdoptRequest`.
#[derive(Debug)]
pub(super) struct Adopting {
    adoption: Box<MasterAdoption>,
    ticket: Ticket,
    address: SocketAddrV4,
}

/// Release to a device: step 3 of [DISC-34] for a queued
/// `ReleaseRequest`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Releasing {
    ticket: Ticket,
    device: DeviceId,
}

fn read_message(kind: ReadKind, read: ReadRequest) -> Message {
    match kind {
        ReadKind::Endpoints => Message::ReadEndpoints(read),
        ReadKind::Table => Message::ReadTable(read),
    }
}

impl ControlDriver {
    /// Starts authority ([ROUTE-15]): the clock state machine stored the
    /// epoch as `E_s` and `E_acc`; the device stores `E_acc` too, sets TXT
    /// `m=1` (at the end of this poll) and starts the rebuild.
    pub(super) fn start_authority(&mut self, now: Instant, epoch: Epoch) {
        self.stop_authority(now);
        let routing_now = self.routing_now(now);
        let registration = self.registration_body();
        let preflight_endpoint = self.new_endpoint_id(now);
        let (Some(member), Some(agent)) = (&self.member, &mut self.agent) else {
            return;
        };
        agent.routing.take_master_role(epoch);
        let setup = MasterSetup {
            own: self.id,
            system: member.system,
            rate: member.rate,
            ptp_domain: member.ptp_domain,
            epoch,
            stored_epoch: epoch,
            registration,
            endpoints: self.config.endpoints.clone(),
            table: agent.routing.table().clone(),
            preflight_endpoint,
        };
        self.master = Some(MasterRuntime {
            master: Master::new(setup, routing_now),
            epoch,
            addresses: BTreeMap::new(),
            waiting: BTreeMap::new(),
            next_ticket: 0,
            own_commit: None,
            status_due: now.saturating_add(STATUS_INTERVAL),
            taking_status: false,
        });
        self.sync_rx(Discard::Authority);
        self.stop_registration();
    }

    /// Stops authority at once ([ROUTE-16]): no Commit after this point.
    /// Clients that wait get `NOT_MASTER`; adoptions and releases in
    /// progress stop.
    pub(super) fn stop_authority(&mut self, now: Instant) {
        let Some(runtime) = self.master.take() else {
            return;
        };
        self.take_purposes(|purpose| {
            matches!(
                purpose,
                Purpose::Command(_) | Purpose::Adopt(_) | Purpose::Release(_)
            )
        });
        let refusal = Message::Error(ErrorBody::not_master(None));
        for waiting in runtime.waiting.into_values() {
            self.respond(now, &waiting.into_client(), &refusal);
        }
    }

    /// A new endpoint ID, a UUID of version 7, for the preflight endpoint
    /// of this master ([ROUTE-60]).
    fn new_endpoint_id(&mut self, now: Instant) -> EndpointId {
        let tai_millis = self
            .clock
            .mapping()
            .ptp(now)
            .map_or(0, |time| time.as_nanos() / 1_000_000);
        let utc_millis =
            tai_millis.saturating_sub(u128::from(TAI_UTC_OFFSET.unsigned_abs()) * 1000);
        let millis = u64::try_from(utc_millis).unwrap_or(u64::MAX);
        let uuid =
            uuid::Builder::from_unix_timestamp_millis(millis, &self.random.array()).into_uuid();
        EndpointId(uuid.into_bytes())
    }

    /// A master request ([CTL-30]). Register and Status from devices;
    /// queries ([ROUTE-69]) and resolves ([ROUTE-68]) at once; every client
    /// request that changes state through the master's queue ([ROUTE-03]):
    /// routes, roles, system config, preflight ([ROUTE-71]), adoption
    /// ([DISC-18]) and release ([DISC-34]).
    pub(super) fn on_master_request(
        &mut self,
        now: Instant,
        request: &InboundRequest,
    ) -> Option<Message> {
        if self.master.is_none() {
            return Some(Message::Error(ErrorBody::not_master(self.known_master())));
        }
        match &request.message {
            Message::Register(_) | Message::Status(_) => Some(self.on_device_report(now, request)),
            Message::Query(_) | Message::ResolveEndpoint(_) => {
                Some(self.on_read_request(now, request))
            }
            Message::ProtectReport(_) | Message::ProtectSelect(_) => {
                Some(self.on_protect_request(now, request))
            }
            _ => self.submit_client_request(now, request),
        }
    }

    /// Register or Status from a device ([DISC-33], [ROUTE-64],
    /// [ROUTE-65]). An epoch above E moves the master up ([ROUTE-12]).
    fn on_device_report(&mut self, now: Instant, request: &InboundRequest) -> Message {
        let sender = DeviceId::from(request.header.sender);
        let epoch = request.header.epoch;
        self.note_device_epoch(now, epoch);
        let routing_now = self.routing_now(now);
        let Some(runtime) = self.master.as_mut() else {
            return Message::Error(ErrorBody::not_master(None));
        };
        let result = match &request.message {
            Message::Register(registration) => runtime
                .master
                .on_register(routing_now, sender, epoch, registration.clone())
                .map(|()| {
                    runtime
                        .addresses
                        .insert(sender, control_address(&registration.addresses));
                    Message::Ack
                }),
            Message::Status(status) => runtime
                .master
                .on_status(routing_now, sender, epoch, status.clone())
                .map(|registered| Message::StatusAck(StatusAck { registered })),
            _ => return Message::Error(ErrorCode::Internal.into()),
        };
        result.unwrap_or_else(Message::Error)
    }

    /// Query and `ResolveEndpoint`: reads of the master's state, answered
    /// at once, also during the rebuild ([ROUTE-24]).
    fn on_read_request(&mut self, now: Instant, request: &InboundRequest) -> Message {
        let routing_now = self.routing_now(now);
        let Some(runtime) = &self.master else {
            return Message::Error(ErrorBody::not_master(None));
        };
        let master = &runtime.master;
        let result = match &request.message {
            Message::Query(query) => {
                master
                    .query(routing_now, query.kind, query.device)
                    .map(|value| {
                        chunk_reply(read_chunk(
                            &value.encode(),
                            master.snapshot(query.kind),
                            query.read_request(),
                        ))
                    })
            }
            Message::ResolveEndpoint(resolve) => {
                master.resolve(resolve.endpoint).map(Message::ResolveReply)
            }
            _ => return Message::Error(ErrorCode::Internal.into()),
        };
        result.unwrap_or_else(Message::Error)
    }

    /// `ProtectReport` from a device and `ProtectSelect` from a client:
    /// answered at once, outside the client queue and any transaction
    /// ([ROUTE-90], [ROUTE-92]).
    fn on_protect_request(&mut self, now: Instant, request: &InboundRequest) -> Message {
        let routing_now = self.routing_now(now);
        let Some(runtime) = self.master.as_mut() else {
            return Message::Error(ErrorBody::not_master(None));
        };
        let result = match &request.message {
            Message::ProtectReport(report) => runtime.master.on_protect_report(
                routing_now,
                DeviceId::from(request.header.sender),
                report.group,
            ),
            Message::ProtectSelect(select) => {
                runtime
                    .master
                    .protect_select(routing_now, select.group, select.side)
            }
            _ => Err(ErrorCode::Internal.into()),
        };
        result.map_or_else(Message::Error, |()| Message::Ack)
    }

    /// A client request that changes state: the master queues it and
    /// replies when it ends ([ROUTE-03], [ROUTE-48]). `AdoptRequest` and
    /// `ReleaseRequest` are long requests: their Ack comes at the end
    /// ([DISC-18], [DISC-34]).
    fn submit_client_request(&mut self, now: Instant, request: &InboundRequest) -> Option<Message> {
        let routing_now = self.routing_now(now);
        let runtime = self.master.as_mut()?;
        let txn = Waiting::Txn(request.clone());
        let ack = Waiting::Ack(request.clone());
        let (client_request, waiting) = match &request.message {
            Message::RouteRequest(route) => (ClientRequest::Route(route.ops.clone()), txn),
            Message::SetActive(active) => (
                ClientRequest::SetActive {
                    endpoint: active.endpoint,
                    device: active.device,
                },
                txn,
            ),
            Message::SetRoles(roles) => (ClientRequest::SetRoles(roles.clone()), txn),
            Message::SetSystemConfig(config) => {
                (ClientRequest::SetSystemConfig(config.config), txn)
            }
            Message::SetRoutePolicy(set) => {
                (ClientRequest::SetRoutePolicy(set.policy.clone()), txn)
            }
            Message::SetProtection(set) => (ClientRequest::SetProtection(set.groups.clone()), txn),
            Message::AdoptRequest(AdoptRequest { device, address }) => (
                ClientRequest::Adopt {
                    device: *device,
                    address: *address,
                },
                ack,
            ),
            Message::ReleaseRequest(release) => (ClientRequest::Release(release.device), ack),
            Message::RunPreflight(preflight) => {
                (ClientRequest::RunPreflight(preflight.devices.clone()), ack)
            }
            _ => return None,
        };
        runtime.submit(routing_now, client_request, waiting)
    }

    /// Starts adoption step 1 for a queued `AdoptRequest` ([DISC-18]).
    fn start_adoption(&mut self, now: Instant, ticket: Ticket, adopt: AdoptRequest) {
        let Some(member) = &self.member else {
            let refusal = Err(ErrorBody::from(ErrorCode::BadState));
            return self.with_master(now, |master, now| master.on_adopted(now, ticket, refusal));
        };
        let system = AdoptingSystem {
            system: member.system,
            key: member.key.clone(),
            sample_rate: member.rate,
            ptp_domain: member.ptp_domain,
            master: self.id,
        };
        let step = MasterAdoption::start(&adopt, system, self.random.array());
        self.adoption_step(now, step, ticket, adopt.address);
    }

    /// Takes one step of an adoption: the next request, or the end that the
    /// routing master turns into the client's answer ([DISC-18],
    /// [CTL-38]).
    fn adoption_step(
        &mut self,
        now: Instant,
        step: MasterStep,
        ticket: Ticket,
        address: SocketAddrV4,
    ) {
        let result = match step {
            MasterStep::Continue(adoption, next) => {
                return self.request(
                    now,
                    next.destination,
                    next.to,
                    &next.message,
                    Purpose::Adopt(Adopting {
                        adoption,
                        ticket,
                        address,
                    }),
                );
            }
            MasterStep::Adopted(identified) => Ok(AdoptedDevice {
                device: identified.device,
                info: identified.info,
                capabilities: identified.capabilities,
                address,
            }),
            MasterStep::Failed(error) => Err(error),
        };
        self.with_master(now, |master, now| master.on_adopted(now, ticket, result));
    }

    /// The answer to an adoption request, or its failure (`None`).
    pub(super) fn on_adopt_response(
        &mut self,
        now: Instant,
        adopting: Adopting,
        response: Option<&MatchedResponse>,
    ) {
        let Adopting {
            adoption,
            ticket,
            address,
        } = adopting;
        let step = match response {
            Some(response) => adoption.on_response(response),
            None => adoption.on_no_response(),
        };
        self.adoption_step(now, step, ticket, address);
    }

    /// Step 3 of [DISC-34]: Release to the device at its registered address.
    fn send_release(&mut self, now: Instant, ticket: Ticket, device: DeviceId) {
        let address = self
            .master
            .as_ref()
            .and_then(|runtime| runtime.addresses.get(&device).copied());
        let releasing = Releasing { ticket, device };
        match address {
            Some(address) => self.request(
                now,
                address,
                Some(device.into()),
                &Message::Release,
                Purpose::Release(releasing),
            ),
            None => self.on_release_response(now, releasing, None),
        }
    }

    /// The answer to Release, or its failure: Ack, the device's Error, or
    /// `TIMEOUT` with the device ([DISC-34] step 5). The routing master
    /// removes the device and answers the client.
    pub(super) fn on_release_response(
        &mut self,
        now: Instant,
        releasing: Releasing,
        response: Option<&MatchedResponse>,
    ) {
        let Releasing { ticket, device } = releasing;
        let result = match response.map(|r| &r.message) {
            Some(Message::Ack) => Ok(()),
            Some(Message::Error(error)) => {
                Err(ErrorBody::caused_by(error.code.effective(), device))
            }
            _ => Err(ErrorBody::caused_by(ErrorCode::Timeout, device)),
        };
        if let Some(runtime) = &mut self.master {
            runtime.addresses.remove(&device);
        }
        self.with_master(now, |master, now| master.on_released(now, ticket, result));
    }

    /// One action of the routing master.
    pub(super) fn on_master_action(&mut self, now: Instant, action: MasterAction) {
        let own = self.id;
        match action {
            MasterAction::ReadEndpoints(device) => {
                self.read_device(now, device, ReadKind::Endpoints);
            }
            MasterAction::ReadTable(device) => self.read_device(now, device, ReadKind::Table),
            MasterAction::Stage {
                device,
                txn,
                changes,
            } if device == own => self.stage_locally(now, txn, &changes),
            MasterAction::Stage {
                device,
                txn,
                changes,
            } => match StageWriter::new(txn, &changes) {
                Ok(writer) => {
                    let chunk = writer.chunk();
                    self.send_command(
                        now,
                        device,
                        CommandKind::Stage { txn, writer },
                        &Message::Stage(chunk),
                    );
                }
                Err(_) => self.with_master(now, |master, now| {
                    master.on_stage_failed(now, device, txn, Some(ErrorCode::TooLarge));
                }),
            },
            MasterAction::Commit { device, txn, at } if device == own => {
                self.commit_locally(now, txn, at);
            }
            MasterAction::Commit { device, txn, at } => self.send_command(
                now,
                device,
                CommandKind::Commit { txn },
                &Message::Commit(Commit { txn, at }),
            ),
            MasterAction::Cancel { device, txn } if device == own => {
                if let Some(agent) = &mut self.agent {
                    agent.routing.on_cancel(txn);
                }
                self.sync_rx(Discard::Cancel);
                self.with_master(now, |master, now| master.on_cancel_done(now, own, txn));
            }
            MasterAction::Cancel { device, txn } => self.send_command(
                now,
                device,
                CommandKind::Cancel { txn },
                &Message::Cancel(Cancel { txn }),
            ),
            MasterAction::Adopt {
                ticket,
                device,
                address,
            } => self.start_adoption(now, ticket, AdoptRequest { device, address }),
            MasterAction::Release { ticket, device } => self.send_release(now, ticket, device),
            MasterAction::Reply { ticket, result } => self.on_master_reply(now, ticket, result),
            MasterAction::ProtectSwitch {
                device,
                group,
                side,
            } if device == own => {
                self.on_protect_switch(group, side);
            }
            MasterAction::ProtectSwitch {
                device,
                group,
                side,
            } => {
                let address = self
                    .master
                    .as_ref()
                    .and_then(|runtime| runtime.addresses.get(&device).copied());
                if let Some(address) = address {
                    self.request(
                        now,
                        address,
                        Some(device.into()),
                        &Message::ProtectSwitch(ProtectSide { group, side }),
                        Purpose::Protect,
                    );
                }
            }
            MasterAction::StoreEpoch(epoch) => {
                // ROUTE-12: E_s is the clock state machine's; E_acc is ours.
                let _ = records::raise_accepted_epoch(&*self.store, epoch);
                if let Some(agent) = &mut self.agent {
                    agent.routing.take_master_role(epoch);
                }
                self.sync_rx(Discard::Authority);
            }
        }
    }

    /// Calls the routing master with the routing time, when there is one.
    fn with_master(&mut self, now: Instant, call: impl FnOnce(&mut Master, Now)) {
        let now = self.routing_now(now);
        if let Some(runtime) = &mut self.master {
            call(&mut runtime.master, now);
        }
    }

    /// Reads a device's endpoints or table. The own device answers at once
    /// ([CTL-37]).
    fn read_device(&mut self, now: Instant, device: DeviceId, kind: ReadKind) {
        if device == self.id {
            let endpoints: Vec<EndpointDecl> = self.config.endpoints.clone();
            let table: Option<DeviceTable> = self
                .agent
                .as_ref()
                .map(|agent| agent.routing.table().clone());
            self.with_master(now, |master, now| match (kind, table) {
                (ReadKind::Endpoints, _) => master.on_endpoints(now, device, endpoints),
                (ReadKind::Table, Some(table)) => master.on_table(now, device, table),
                (ReadKind::Table, None) => master.on_read_failed(now, device, kind),
            });
            return;
        }
        let read = ChunkedRead::new(MAX_READ);
        let message = read_message(kind, read.request());
        self.send_command(
            now,
            device,
            CommandKind::Read {
                kind,
                read,
                restarts: 0,
            },
            &message,
        );
    }

    /// Sends a master command to a registered device ([CTL-09]: `to` is the
    /// device).
    fn send_command(
        &mut self,
        now: Instant,
        device: DeviceId,
        kind: CommandKind,
        message: &Message,
    ) {
        let Some(runtime) = &self.master else {
            return;
        };
        let command = Command {
            device,
            epoch: runtime.master.epoch(),
            kind,
        };
        match runtime.addresses.get(&device).copied() {
            Some(address) => self.request(
                now,
                address,
                Some(device.into()),
                message,
                Purpose::Command(command),
            ),
            None => self.fail(now, Purpose::Command(command)),
        }
    }

    /// The answer to a master command, or its failure (`None`).
    pub(super) fn on_command_response(
        &mut self,
        now: Instant,
        command: Command,
        response: Option<&MatchedResponse>,
    ) {
        let Command {
            device,
            epoch,
            kind,
        } = command;
        let message = response.map(|r| &r.message);
        if let Some(Message::Error(ErrorBody {
            accepted_epoch: Some(device_epoch),
            ..
        })) = message
        {
            // ROUTE-12: STALE_EPOCH key 4.
            self.note_device_epoch(now, *device_epoch);
        }
        // ROUTE-12: an answer of an old epoch counts for nothing. The
        // routing master sent its reads again under the new epoch.
        let current = self
            .master
            .as_ref()
            .is_some_and(|runtime| runtime.master.epoch() == epoch);
        let next = match kind {
            _ if !current => None,
            CommandKind::Read {
                kind,
                read,
                restarts,
            } => self.on_read_response(now, device, (kind, read, restarts), message),
            CommandKind::Stage { txn, writer } => {
                self.on_stage_response(now, device, txn, writer, message)
            }
            CommandKind::Commit { txn } => {
                self.with_master(now, |master, now| match message {
                    Some(Message::CommitAck(_)) => master.on_commit_ack(now, device, txn),
                    _ => master.on_commit_failed(now, device, txn),
                });
                None
            }
            CommandKind::Cancel { txn } => {
                self.with_master(now, |master, now| master.on_cancel_done(now, device, txn));
                None
            }
        };
        if let Some((kind, message)) = next {
            self.send_command(now, device, kind, &message);
        }
    }

    /// The answer to a Stage chunk: the next chunk, or the end of staging
    /// on this device ([CTL-45], [ROUTE-48]).
    fn on_stage_response(
        &mut self,
        now: Instant,
        device: DeviceId,
        txn: TxnId,
        mut writer: StageWriter,
        message: Option<&Message>,
    ) -> Option<(CommandKind, Message)> {
        let result = match message {
            Some(Message::StageAck(ack)) => match writer.on_ack(ack) {
                Ok(WriteProgress::Next(chunk)) => {
                    return Some((CommandKind::Stage { txn, writer }, Message::Stage(chunk)));
                }
                Ok(WriteProgress::Staged) => Ok(()),
                Err(_) => Err(Some(ErrorCode::BadChunk)),
            },
            Some(Message::Error(error)) => Err(Some(error.code.effective())),
            _ => Err(None),
        };
        self.with_master(now, |master, now| match result {
            Ok(()) => master.on_stage_ack(now, device, txn),
            Err(code) => master.on_stage_failed(now, device, txn, code),
        });
        None
    }

    /// The answer to a chunked read: the next read, or the whole value
    /// ([CTL-40] to [CTL-43]).
    fn on_read_response(
        &mut self,
        now: Instant,
        device: DeviceId,
        (kind, mut read, restarts): (ReadKind, ChunkedRead, u8),
        message: Option<&Message>,
    ) -> Option<(CommandKind, Message)> {
        let Some(Message::Chunk(chunk)) = message else {
            self.with_master(now, |master, now| master.on_read_failed(now, device, kind));
            return None;
        };
        let progress = read.on_chunk(chunk);
        let (request, restarts) = match progress {
            Ok(ReadProgress::Next(request)) => (request, restarts),
            Ok(ReadProgress::Done(value)) => {
                self.deliver_read(now, device, kind, &value);
                return None;
            }
            // CTL-42: the read starts again at offset 0.
            Err(_) if restarts < MAX_READ_RESTARTS => (read.request(), restarts + 1),
            Err(_) => {
                self.with_master(now, |master, now| master.on_read_failed(now, device, kind));
                return None;
            }
        };
        Some((
            CommandKind::Read {
                kind,
                read,
                restarts,
            },
            read_message(kind, request),
        ))
    }

    /// A complete read: the endpoint list or the table of a device.
    fn deliver_read(&mut self, now: Instant, device: DeviceId, kind: ReadKind, value: &[u8]) {
        self.with_master(now, |master, now| match kind {
            ReadKind::Endpoints => match cbor::decode::<Vec<EndpointDecl>>(value) {
                Ok(endpoints) => master.on_endpoints(now, device, endpoints),
                Err(_) => master.on_read_failed(now, device, kind),
            },
            ReadKind::Table => match cbor::decode::<DeviceTable>(value) {
                Ok(table) => master.on_table(now, device, table),
                Err(_) => master.on_read_failed(now, device, kind),
            },
        });
    }

    /// An epoch from a device: Register, Status or `STALE_EPOCH` key 4
    /// ([ROUTE-12]). The clock state machine and the routing master both
    /// move above it.
    fn note_device_epoch(&mut self, now: Instant, epoch: Epoch) {
        let Some(runtime) = &self.master else {
            return;
        };
        if epoch > runtime.master.epoch() {
            self.ptp.commands.send(PtpCommand::NoteDeviceEpoch(epoch));
            self.with_master(now, |master, now| master.on_device_epoch(now, epoch));
        }
    }

    /// Stages the own device's changes locally, chunk by chunk, through the
    /// same validation as a remote stage ([CTL-37]).
    fn stage_locally(&mut self, now: Instant, txn: TxnId, changes: &StageChanges) {
        let own = self.id;
        let epoch = self
            .master
            .as_ref()
            .map_or(Epoch(0), |runtime| runtime.master.epoch());
        let result = StageWriter::new(txn, changes)
            .map_err(|_| ErrorCode::TooLarge)
            .and_then(|mut writer| {
                loop {
                    let next = self.stage(now, epoch, &writer.chunk())?;
                    match writer.on_ack(&StageAck { txn, next }) {
                        Ok(WriteProgress::Next(_)) => {}
                        Ok(WriteProgress::Staged) => break Ok(()),
                        Err(_) => break Err(ErrorCode::Internal),
                    }
                }
            });
        self.with_master(now, |master, now| match result {
            Ok(()) => master.on_stage_ack(now, own, txn),
            Err(code) => master.on_stage_failed(now, own, txn, Some(code)),
        });
    }

    /// Commits the own device's transaction locally ([CTL-37]).
    fn commit_locally(&mut self, now: Instant, txn: TxnId, at: MediaTime) {
        let own = self.id;
        match self.commit(now, txn, at) {
            CommitReply::Ack { .. } => {
                self.with_master(now, |master, now| master.on_commit_ack(now, own, txn));
            }
            CommitReply::Wait => {
                if let Some(runtime) = &mut self.master {
                    runtime.own_commit = Some(txn);
                }
            }
            CommitReply::UnknownTxn => {
                self.with_master(now, |master, now| master.on_commit_failed(now, own, txn));
            }
        }
    }

    /// The master's reply to a client request ([ROUTE-35], [CTL-38]).
    fn on_master_reply(
        &mut self,
        now: Instant,
        ticket: Ticket,
        result: Result<TxnReply, ErrorBody>,
    ) {
        let Some(waiting) = self
            .master
            .as_mut()
            .and_then(|runtime| runtime.waiting.remove(&ticket))
        else {
            return;
        };
        let (client, reply) = match (waiting, result) {
            (Waiting::Txn(client), Ok(reply)) => (client, Message::TxnReply(reply)),
            (Waiting::Ack(client), Ok(_)) => (client, Message::Ack),
            (waiting, Err(error)) => (waiting.into_client(), Message::Error(error)),
        };
        self.respond(now, &client, &reply);
    }

    /// The timers of the master: device loss, the stage timer, the rebuild
    /// window, the pending cleanup, the preflight timers ([ROUTE-22],
    /// [ROUTE-48], [ROUTE-65], [ROUTE-71]), and the own Status values for
    /// telemetry every second ([ROUTE-69]).
    pub(super) fn run_master_timers(&mut self, now: Instant) {
        let routing_now = self.routing_now(now);
        let Some(runtime) = &mut self.master else {
            return;
        };
        runtime.master.poll(routing_now);
        if runtime.status_due <= now {
            runtime.status_due = now.saturating_add(STATUS_INTERVAL);
            runtime.taking_status = true;
            self.ptp.commands.send(PtpCommand::TakeStatus);
        }
    }

    /// Drops the Stage, Commit, Cancel and read requests of an old epoch
    /// when the master moves to a new one ([ROUTE-12]): transaction IDs
    /// restart at 1, and the routing master sends its reads again.
    pub(super) fn sync_master_epoch(&mut self) {
        let Some(runtime) = &mut self.master else {
            return;
        };
        let epoch = runtime.master.epoch();
        if epoch == runtime.epoch {
            return;
        }
        runtime.epoch = epoch;
        self.take_purposes(|purpose| {
            matches!(purpose, Purpose::Command(Command { epoch: sent, .. }) if *sent != epoch)
        });
    }
}
