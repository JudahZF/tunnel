//! The control driver: device agent and master runtime.
//!
//! One driver per device runs, on its control sockets (path A and
//! loopback, [CTL-01]):
//!
//! - the envelope, request tracker and duplicate cache of tunnel-control
//!   (`tunnel_control::Control`), with the authority checks of [CTL-29] and
//!   [CTL-30];
//! - adoption: `DeviceAdoption` on the device side, `CreateSystem` (06),
//!   and on the master side `MasterAdoption` when the routing master's
//!   client queue reaches an `AdoptRequest` ([ROUTE-03], [DISC-18]);
//! - routing: `DeviceRouting` always; `tunnel_routing::master::Master`
//!   while the PTP driver reports authority ([ROUTE-14] to [ROUTE-16]). The
//!   master's own Stage, Commit and Cancel go to its own `DeviceRouting`
//!   directly ([CTL-37]). Every client request that changes state goes
//!   through the routing master's queue; the driver carries out its
//!   actions: commands to devices, adoption steps, Release ([DISC-34]);
//! - registration, Status every second, and on the master its own Status
//!   values for telemetry (`StatusAssembler`, [ROUTE-61] to [ROUTE-63],
//!   [ROUTE-69]);
//! - preflight: the routing master runs the runs; this driver gives it the
//!   foreign Announce sources of the PTP driver for PF-2 ([NET-24]);
//! - persistence through `tunnel_host::records` ([ROUTE-30]);
//! - mDNS advertising ([DISC-01] to [DISC-04]);
//! - the wiring to the data plane: PTP commands and events, media commits
//!   and joins, product starts, endpoint changes and lookups;
//! - with a packet backend ([`ControlDriver::with_packet_rx`]), its checked
//!   participant in Stage and Commit (`rx`): it chooses the owner of each
//!   staged table before the final `StageAck`, and arms it when the device
//!   accepts the Commit.
//!
//! The work is split by side: `agent` is the device side (06 sections 3 to
//! 8 on the device, 05 sections 9.2 to 11), `master` is the master runtime
//! (05 sections 4 to 12 on the master, 06 sections 6.2 and 8).

mod agent;
mod master;
mod rx;

use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::num::NonZeroU8;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tunnel_control::{
    AuthorityView, Control, DuplicateCache, FailedRequest, InboundRequest, Local, MatchedResponse,
    Membership, Message, Received, RequestEvent, Role, Transmit, TxtAdoption, TxtRecord,
    register_destinations,
};
use tunnel_host::driver::Driver;
use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::packet::{Discard, RxControl};
use tunnel_host::media::types::MediaStats;
use tunnel_host::net::{BindAt, BindSpec, MAX_DATAGRAM, Net, SocketId};
use tunnel_host::product::messages::ProductControlEnds;
use tunnel_host::ptp::messages::PtpControlEnds;
use tunnel_host::ptp_clock::PtpClock;
use tunnel_host::random::Random;
use tunnel_host::store::Store;
use tunnel_routing::Now;
use tunnel_types::{
    ClockState, DeviceId, Dscp, Epoch, Grandmaster, Instant, LinkState, MediaTime, Path,
    ProtectState, RequestId, SampleRate, SenderId, SystemId, SystemKey, TableVersion,
};

use crate::config::DeviceConfig;
use crate::device::{Adoption, DeviceError, DeviceStatus, ProtectSwitch};
use crate::discovery::{Discovery, ServiceInstance};

use self::agent::{Agent, Registration};
use self::master::MasterRuntime;

/// The longest wait between two polls: the media stats and the published
/// status stay fresh with it.
const HOUSEKEEPING: Duration = Duration::from_secs(1);

/// A media-time deadline is converted with the clock mapping of now. The
/// mapping can change before it (a step, a new frequency), so the driver
/// wakes at least this often while it waits for one.
const MEDIA_WAKE_CAP: Duration = Duration::from_millis(50);

/// What the control driver needs.
pub struct ControlSetup {
    /// The device configuration.
    pub config: DeviceConfig,
    /// The device ID, loaded or made by the assembly.
    pub device_id: DeviceId,
    /// The device's store.
    pub store: Arc<dyn Store>,
    /// The PTP driver's channels.
    pub ptp: PtpControlEnds,
    /// The media driver's handle.
    pub media: MediaHandle,
    /// The product driver's channels.
    pub product: ProductControlEnds,
    /// The software PTP clock, for media time.
    pub clock: PtpClock,
    /// mDNS.
    pub discovery: Box<dyn Discovery>,
    /// Random values: request IDs, system IDs and keys, ephemeral keys.
    pub random: Box<dyn Random>,
    /// Where accepted `ProtectSwitch` commands for the groups that this
    /// device sends go to the app (03 AB-32).
    pub switches: Sender<ProtectSwitch>,
}

/// What the control driver publishes to the owner of the device (the
/// `Device` handle or the simulated system).
#[derive(Clone, Debug)]
pub(crate) struct Published {
    /// The state of the device.
    pub(crate) status: DeviceStatus,
    /// The control address of the master, when the device knows it.
    pub(crate) master: Option<SocketAddrV4>,
}

/// The shared cell of [`Published`]. The control thread is not real time,
/// so a mutex is fine.
pub(crate) type StatusCell = Arc<Mutex<Published>>;

/// Reads a [`StatusCell`].
pub(crate) fn read_cell(cell: &StatusCell) -> Published {
    cell.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// System membership: what adoption or system creation gave.
#[derive(Clone, Debug)]
struct Member {
    system: SystemId,
    key: SystemKey,
    rate: SampleRate,
    ptp_domain: u8,
}

/// An owned copy of what [`Local`] borrows, so the caller can borrow the
/// driver mutably while it sends.
struct Identity {
    id: SenderId,
    system: Option<(SystemId, SystemKey)>,
    epoch: Epoch,
}

impl Identity {
    fn local(&self) -> Local<'_> {
        Local {
            id: self.id,
            membership: match &self.system {
                Some((system, key)) => Membership::Member {
                    system: *system,
                    key,
                },
                None => Membership::Unadopted,
            },
            epoch: self.epoch,
        }
    }
}

/// Why the driver sent a request: what to do with its response or its
/// failure.
enum Purpose {
    /// Agent: Register ([DISC-29]).
    Register,
    /// Agent: Status ([ROUTE-61]).
    Status,
    /// Agent: `ResolveEndpoint` for a product lookup ([PROD-40]).
    Resolve(tunnel_types::EndpointId),
    /// Master: one command to a device of the system.
    Command(master::Command),
    /// Master: one step of an adoption ([DISC-18]).
    Adopt(master::Adopting),
    /// Master: Release, step 3 of [DISC-34].
    Release(master::Releasing),
    /// Master: `ProtectSwitch` to a device ([ROUTE-90]); agent:
    /// `ProtectReport` for a self-made cut (03 AB-27). Their answers change
    /// nothing: the Status repair catches a device that missed a command
    /// ([ROUTE-91]), and a report with no answer leads to the split-mix
    /// alarm (AB-33).
    Protect,
}

/// The control sockets ([CTL-01]).
#[derive(Clone, Copy, Debug)]
struct Sockets {
    path_a: SocketId,
    loopback: SocketId,
}

/// The device agent and master runtime of one device.
pub struct ControlDriver {
    config: DeviceConfig,
    id: DeviceId,
    store: Arc<dyn Store>,
    ptp: PtpControlEnds,
    media: MediaHandle,
    product: ProductControlEnds,
    clock: PtpClock,
    discovery: Box<dyn Discovery>,
    random: Box<dyn Random>,
    sockets: Sockets,
    control: Control,
    /// Datagrams to send at the end of the poll.
    outbox: Vec<Transmit>,
    purposes: BTreeMap<RequestId, Purpose>,
    adoption: tunnel_control::DeviceAdoption,
    member: Option<Member>,
    agent: Option<Agent>,
    master: Option<MasterRuntime>,
    /// G of the clock state machine ([ROUTE-09]).
    grandmaster: Option<Grandmaster>,
    clock_state: Option<ClockState>,
    /// [`DeviceStatus::clock_offset_ns`].
    clock_offset: Option<i32>,
    links: LinkState,
    media_stats: Option<MediaStats>,
    /// The config version: random at boot ([DISC-31]).
    config_version: u32,
    /// The last accepted master ([DISC-13]).
    last_master: Option<SocketAddrV4>,
    /// The configured master addresses ([DISC-12]).
    configured_masters: Vec<SocketAddrV4>,
    /// The control DSCP that the sockets use (`system-config` key 5,
    /// [CTL-02]).
    socket_dscp: Dscp,
    advertised: Option<ServiceInstance>,
    published: StatusCell,
    /// The packet backend's participant in Stage and Commit.
    rx: Option<rx::Participant>,
    /// [`ControlSetup::switches`].
    switches: Sender<ProtectSwitch>,
    /// The newest state of each protected group with RX halves here
    /// (`status` key 7, 03 AB-34).
    protection: Vec<ProtectState>,
}

impl std::fmt::Debug for ControlDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlDriver")
            .field("id", &self.id)
            .field("adopted", &self.member.is_some())
            .field("master", &self.master.is_some())
            .field("rx", &self.rx)
            .finish_non_exhaustive()
    }
}

impl ControlDriver {
    /// Binds the control sockets and restores the stored state: an adopted
    /// device restores its table into media, starts PTP listening and the
    /// product channel ([ROUTE-32]); an unadopted one only answers
    /// pre-adoption requests ([DISC-07]).
    ///
    /// # Errors
    ///
    /// [`DeviceError::Net`] when the control port cannot be bound
    /// ([PROF-29]), and [`DeviceError::Store`].
    pub fn new(net: &mut dyn Net, setup: ControlSetup) -> Result<Self, DeviceError> {
        Self::build(net, setup, None)
    }

    /// As [`Self::new`], with the control half of a packet backend: it
    /// chooses the owner of each table at Stage and arms it at Commit
    /// (`tunnel_host::media::packet`). The media handle must belong to a
    /// media driver with the packet half.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub fn with_packet_rx(
        net: &mut dyn Net,
        setup: ControlSetup,
        control: Box<dyn RxControl>,
    ) -> Result<Self, DeviceError> {
        Self::build(net, setup, Some(rx::Participant::new(control)))
    }

    fn build(
        net: &mut dyn Net,
        setup: ControlSetup,
        rx: Option<rx::Participant>,
    ) -> Result<Self, DeviceError> {
        let ControlSetup {
            config,
            device_id,
            store,
            ptp,
            media,
            product,
            clock,
            discovery,
            mut random,
            switches,
        } = setup;
        let bind = |at| BindSpec {
            at,
            port: config.ports.control,
            dscp: Dscp::CS0,
            multicast_ttl: NonZeroU8::MIN,
            dont_fragment: false,
            wake: true,
            precise: false,
            batch: None,
        };
        let sockets = Sockets {
            path_a: net.bind(&bind(BindAt::Path(Path::A)))?,
            loopback: net.bind(&bind(BindAt::Loopback))?,
        };
        let cache = if config.capabilities.master_capable {
            DuplicateCache::MASTER_ENTRIES
        } else {
            DuplicateCache::DEVICE_ENTRIES
        };
        let control = Control::new(RequestId(u32::from_le_bytes(random.array())), cache);
        let config_version = u32::from_le_bytes(random.array());
        let links = LinkState {
            a: net.link_up(Path::A),
            b: config.interfaces.b.map(|_| net.link_up(Path::B)),
        };
        let published = Arc::new(Mutex::new(Published {
            status: DeviceStatus {
                device: device_id,
                adoption: Adoption::Unadopted,
                clock: None,
                clock_offset_ns: None,
                grandmaster: None,
                master: false,
                accepted_epoch: Epoch(0),
                table_version: TableVersion::default(),
                registered: false,
                links,
                media: None,
                protection: Vec::new(),
            },
            master: None,
        }));
        let mut driver = Self {
            config,
            id: device_id,
            store,
            ptp,
            media,
            product,
            clock,
            discovery,
            random,
            sockets,
            control,
            outbox: Vec::new(),
            purposes: BTreeMap::new(),
            adoption: tunnel_control::DeviceAdoption::unadopted(),
            member: None,
            agent: None,
            master: None,
            grandmaster: None,
            clock_state: None,
            clock_offset: None,
            links,
            media_stats: None,
            config_version,
            last_master: None,
            configured_masters: Vec::new(),
            socket_dscp: Dscp::CS0,
            advertised: None,
            published,
            rx,
            switches,
            protection: Vec::new(),
        };
        driver.restore()?;
        driver.publish();
        Ok(driver)
    }

    /// The cell where the driver publishes the device's state.
    pub(crate) fn published(&self) -> StatusCell {
        Arc::clone(&self.published)
    }

    /// The owned identity of this device for the next send ([CTL-10]): the
    /// master's epoch E while master, else `E_acc`.
    fn identity(&self) -> Identity {
        let epoch = match (&self.master, &self.agent) {
            (Some(runtime), _) => runtime.master.epoch(),
            (None, Some(agent)) => agent.routing.accepted_epoch(),
            (None, None) => Epoch(0),
        };
        Identity {
            id: self.id.into(),
            system: self
                .member
                .as_ref()
                .map(|member| (member.system, member.key.clone())),
            epoch,
        }
    }

    /// The input of step 12 of the receive procedure ([CTL-29], [CTL-30]).
    fn authority_view(&self) -> AuthorityView {
        AuthorityView {
            accepted_epoch: self
                .agent
                .as_ref()
                .map_or(Epoch(0), |agent| agent.routing.accepted_epoch()),
            grandmaster: self.grandmaster,
            role: if self.master.is_some() {
                Role::Master
            } else {
                Role::NotMaster {
                    master: self.known_master(),
                }
            },
        }
    }

    /// The control address of the current master, when this device knows
    /// it: where it registered, else G's address in the path A subnet
    /// ([DISC-14], [DISC-15]).
    fn known_master(&self) -> Option<SocketAddrV4> {
        if self.master.is_some() {
            return Some(SocketAddrV4::new(
                self.config.interfaces.a.address,
                self.config.ports.control,
            ));
        }
        if let Some(Registration::Registered { master, .. }) =
            self.agent.as_ref().map(|agent| &agent.registration)
        {
            return Some(*master);
        }
        let grandmaster = self.grandmaster.filter(|g| g.established)?;
        register_destinations(
            Some(grandmaster.control),
            &self.config.interfaces.a,
            None,
            &[],
        )
        .first()
        .copied()
    }

    /// The routing time inputs: the monotonic time and the media time of
    /// the local PTP clock.
    fn routing_now(&self, mono: Instant) -> Now {
        let media = self
            .member
            .as_ref()
            .and_then(|member| self.clock.mapping().media(mono, member.rate))
            .unwrap_or_default();
        Now { mono, media }
    }

    /// Sends a request and remembers its purpose. A request that cannot be
    /// sealed fails at once.
    fn request(
        &mut self,
        now: Instant,
        destination: SocketAddrV4,
        to: Option<SenderId>,
        message: &Message,
        purpose: Purpose,
    ) {
        let me = self.identity();
        match self
            .control
            .requests
            .send(now, &me.local(), destination, to, message)
        {
            Ok((id, transmit)) => {
                self.outbox.push(transmit);
                self.purposes.insert(id, purpose);
            }
            Err(_) => self.fail(now, purpose),
        }
    }

    /// Answers a request ([CTL-03]) and caches the answer ([CTL-33]).
    fn respond(&mut self, now: Instant, request: &InboundRequest, response: &Message) {
        let me = self.identity();
        // An answer that cannot be sealed is not sent: the requester then
        // reports no response. Every answer here fits in a datagram.
        if let Ok(transmit) = self.control.respond(now, &me.local(), request, response) {
            self.outbox.push(transmit);
        }
    }

    /// Runs the receive procedure on one datagram ([CTL-20]).
    fn on_datagram(&mut self, now: Instant, source: SocketAddrV4, datagram: &[u8]) {
        let me = self.identity();
        let view = self.authority_view();
        match self
            .control
            .receive(now, &me.local(), &view, source, datagram)
        {
            Received::Request(request) => {
                if let Some(reply) = self.on_request(now, &request) {
                    self.respond(now, &request, &reply);
                }
            }
            Received::Response(response) => self.on_response(now, &response),
            Received::Duplicate(transmit)
            | Received::Rejected {
                reply: transmit, ..
            } => {
                self.outbox.push(transmit);
            }
            Received::Dropped(_) => {}
        }
        self.settle(now);
    }

    /// Step 13 of [CTL-20]: processes a request that passed every check.
    /// Returns the answer to send now; `None` when the handler answered
    /// itself or holds the request for later (a long request).
    fn on_request(&mut self, now: Instant, request: &InboundRequest) -> Option<Message> {
        match &request.message {
            Message::Identify => Some(Message::IdentifyReply(self.identify_reply())),
            Message::CreateSystem(body) => Some(self.on_create_system(*body)),
            Message::AdoptOffer(offer) => Some(self.on_adopt_offer(now, request, offer)),
            Message::AdoptKey(key) => Some(self.on_adopt_key(now, key)),
            Message::Release => {
                self.respond(now, request, &Message::Ack);
                self.leave_system(now);
                None
            }
            Message::ReadEndpoints(read) => Some(self.on_read_endpoints(*read)),
            Message::ReadTable(read) => Some(self.on_read_table(*read)),
            Message::Stage(stage) => Some(self.on_stage(now, request.header.epoch, stage)),
            Message::Commit(commit) => self.on_commit(now, request, *commit),
            Message::Cancel(cancel) => {
                if let Some(agent) = &mut self.agent {
                    agent.routing.on_cancel(cancel.txn);
                }
                self.sync_rx(Discard::Cancel);
                Some(Message::Ack)
            }
            // CTL-49: in every staging state, never BUSY.
            Message::ProtectSwitch(switch) => {
                Some(self.on_protect_switch(switch.group, switch.side))
            }
            Message::Register(_)
            | Message::Status(_)
            | Message::AdoptRequest(_)
            | Message::ReleaseRequest(_)
            | Message::RouteRequest(_)
            | Message::SetActive(_)
            | Message::SetRoles(_)
            | Message::SetSystemConfig(_)
            | Message::SetRoutePolicy(_)
            | Message::Query(_)
            | Message::ResolveEndpoint(_)
            | Message::RunPreflight(_)
            | Message::ProtectReport(_)
            | Message::ProtectSelect(_)
            | Message::SetProtection(_) => self.on_master_request(now, request),
            // Responses never reach step 13.
            Message::Ack
            | Message::Error(_)
            | Message::Chunk(_)
            | Message::IdentifyReply(_)
            | Message::CreateSystemReply(_)
            | Message::AdoptAccept(_)
            | Message::AdoptDone
            | Message::StatusAck(_)
            | Message::StageAck(_)
            | Message::CommitAck(_)
            | Message::TxnReply(_)
            | Message::ResolveReply(_) => None,
        }
    }

    /// A response to one of this driver's requests ([CTL-26]).
    fn on_response(&mut self, now: Instant, response: &MatchedResponse) {
        let Some(purpose) = self.purposes.remove(&response.header.request) else {
            return;
        };
        match purpose {
            Purpose::Register => self.on_register_response(now, response),
            Purpose::Status => self.on_status_response(now, response),
            Purpose::Resolve(endpoint) => self.on_resolve_response(endpoint, Some(response)),
            Purpose::Command(command) => self.on_command_response(now, command, Some(response)),
            Purpose::Adopt(adopting) => self.on_adopt_response(now, adopting, Some(response)),
            Purpose::Release(releasing) => {
                self.on_release_response(now, releasing, Some(response));
            }
            Purpose::Protect => {}
        }
    }

    /// A request got no response by its deadline ([CTL-24]).
    fn on_failed(&mut self, now: Instant, failed: FailedRequest) {
        if let Some(purpose) = self.purposes.remove(&failed.id) {
            self.fail(now, purpose);
        }
    }

    /// Ends a request with no response.
    fn fail(&mut self, now: Instant, purpose: Purpose) {
        match purpose {
            Purpose::Register => self.on_register_failed(now),
            Purpose::Status | Purpose::Protect => {}
            Purpose::Resolve(endpoint) => self.on_resolve_response(endpoint, None),
            Purpose::Command(command) => self.on_command_response(now, command, None),
            Purpose::Adopt(adopting) => self.on_adopt_response(now, adopting, None),
            Purpose::Release(releasing) => self.on_release_response(now, releasing, None),
        }
    }

    /// Cancels the pending requests whose purpose matches `drop`, and
    /// returns their purposes.
    fn take_purposes(&mut self, mut drop: impl FnMut(&Purpose) -> bool) -> Vec<Purpose> {
        let ids: Vec<RequestId> = self
            .purposes
            .iter()
            .filter(|(_, purpose)| drop(purpose))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                self.control.requests.cancel(id);
                self.purposes.remove(&id)
            })
            .collect()
    }

    /// Runs the outputs of the device routing and the actions of the master
    /// until both are empty: each can make work for the other on the
    /// master's own device ([CTL-37]).
    fn settle(&mut self, now: Instant) {
        loop {
            if let Some(output) = self
                .agent
                .as_mut()
                .and_then(|agent| agent.routing.poll_output())
            {
                self.on_device_output(now, output);
                continue;
            }
            if let Some(action) = self
                .master
                .as_mut()
                .and_then(|runtime| runtime.master.poll_action())
            {
                self.on_master_action(now, action);
                continue;
            }
            break;
        }
        self.sync_master_epoch();
    }

    /// The TXT record of now ([DISC-03]).
    fn service(&self) -> ServiceInstance {
        let adoption = match &self.member {
            Some(member) => TxtAdoption::Adopted {
                system: member.system,
                master: self.master.is_some(),
            },
            None => TxtAdoption::Unadopted,
        };
        ServiceInstance {
            name: self.config.info.name.clone(),
            address: self.config.interfaces.a.address,
            port: self.config.ports.control,
            txt: TxtRecord {
                device: self.id,
                adoption,
                class: self.config.capabilities.latency_class,
                master_capable: self.config.capabilities.master_capable,
                model: self.config.info.model.clone(),
            },
        }
    }

    /// Advertises the service, and again whenever the TXT record changes
    /// ([DISC-01], [DISC-04]).
    fn advertise(&mut self) {
        let service = self.service();
        if self.advertised.as_ref() != Some(&service) {
            // A failed advertisement is not tried again in a loop: mDNS is a
            // help for operators, the control protocol does not need it.
            let _ = self.discovery.advertise(&service);
            self.advertised = Some(service);
        }
    }

    /// Applies a new control DSCP to both sockets ([CTL-02], [NET-04]).
    fn apply_dscp(&mut self, net: &mut dyn Net) {
        let wanted = self.agent.as_ref().map_or(Dscp::CS0, |agent| {
            agent.routing.table().system_config.dscp_control
        });
        if wanted != self.socket_dscp {
            for socket in [self.sockets.path_a, self.sockets.loopback] {
                // The socket keeps its old mark when the OS refuses.
                let _ = net.set_dscp(socket, wanted);
            }
            self.socket_dscp = wanted;
        }
    }

    /// Sends every queued datagram: to a loopback address from the loopback
    /// socket, else from path A ([CTL-05]).
    fn flush(&mut self, net: &mut dyn Net) {
        for transmit in self.outbox.drain(..) {
            let socket = if transmit.destination.ip().is_loopback() {
                self.sockets.loopback
            } else {
                self.sockets.path_a
            };
            // A send error is per datagram: the tracker retries requests.
            let _ = net.send(socket, transmit.destination, &transmit.datagram);
        }
    }

    /// Publishes the device's state.
    fn publish(&self) {
        let status = DeviceStatus {
            device: self.id,
            adoption: self.member.as_ref().map_or(Adoption::Unadopted, |member| {
                Adoption::Adopted {
                    system: member.system,
                    sample_rate: member.rate,
                    ptp_domain: member.ptp_domain,
                }
            }),
            clock: self.clock_state,
            clock_offset_ns: self.clock_offset,
            grandmaster: self.grandmaster,
            master: self.master.is_some(),
            accepted_epoch: self
                .agent
                .as_ref()
                .map_or(Epoch(0), |agent| agent.routing.accepted_epoch()),
            table_version: self
                .agent
                .as_ref()
                .map_or_else(TableVersion::default, |agent| agent.routing.table().version),
            registered: self
                .agent
                .as_ref()
                .is_some_and(|agent| matches!(agent.registration, Registration::Registered { .. })),
            links: self.links,
            media: self.media_stats.clone(),
            protection: self.protection.clone(),
        };
        let master = self.member.as_ref().and_then(|_| self.known_master());
        *self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Published { status, master };
    }

    /// The next poll time: the earliest timer of every part.
    fn next_deadline(&self, now: Instant) -> Instant {
        let mut deadline = now.saturating_add(HOUSEKEEPING);
        let mut consider = |at: Option<Instant>| {
            if let Some(at) = at {
                deadline = deadline.min(at);
            }
        };
        consider(self.control.requests.next_deadline());
        consider(self.adoption.next_deadline());
        if let (Some(agent), Some(member)) = (&self.agent, &self.member) {
            let routing = agent.routing.next_deadline();
            consider(routing.mono);
            consider(
                routing
                    .media
                    .map(|media| self.media_wake(now, media, member.rate)),
            );
            consider(agent.registration.next_deadline());
        }
        if let Some(runtime) = &self.master {
            consider(runtime.next_deadline());
        }
        consider(self.rx.as_ref().and_then(rx::Participant::next_deadline));
        deadline.max(now)
    }

    /// Tells the packet backend when the device routing has discarded the
    /// staged transaction that the backend accepted.
    fn sync_rx(&mut self, why: Discard) {
        if let (Some(rx), Some(agent)) = (&mut self.rx, &self.agent) {
            rx.sync(agent.routing.staged(), why);
        }
    }

    /// When to wake for media time `media`.
    fn media_wake(&self, now: Instant, media: MediaTime, rate: SampleRate) -> Instant {
        let cap = now.saturating_add(MEDIA_WAKE_CAP);
        self.clock
            .mapping()
            .mono_at(media, rate)
            .map_or(cap, |at| at.min(cap))
    }
}

impl Driver for ControlDriver {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        while let Some(event) = self.ptp.events.try_recv() {
            self.on_ptp_event(now, &event);
            self.settle(now);
        }
        while let Some(lookup) = self.product.lookups.try_recv() {
            self.on_lookup(now, lookup.endpoint);
        }
        let mut buf = [0; MAX_DATAGRAM];
        for socket in [self.sockets.path_a, self.sockets.loopback] {
            while let Ok(Some(received)) = net.recv(socket, &mut buf) {
                let datagram = buf.get(..received.len).unwrap_or_default();
                self.on_datagram(now, received.from, datagram);
            }
        }
        while let Some(event) = self.control.requests.poll(now) {
            match event {
                RequestEvent::Retransmit(transmit) => self.outbox.push(transmit),
                RequestEvent::Failed(failed) => self.on_failed(now, failed),
            }
            self.settle(now);
        }
        self.adoption.on_timeout(now);
        self.run_agent_timers(now);
        self.run_master_timers(now);
        self.report_cuts(now);
        self.settle(now);
        if let Some(stats) = self.media.stats() {
            self.media_stats = Some(stats);
        }
        self.protection = self.media.protect_states().to_vec();
        self.links = LinkState {
            a: net.link_up(Path::A),
            b: self.config.interfaces.b.map(|_| net.link_up(Path::B)),
        };
        self.apply_dscp(net);
        self.advertise();
        self.flush(net);
        self.publish();
        Some(self.next_deadline(now))
    }
}
