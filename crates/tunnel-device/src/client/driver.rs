//! The client's driver: one control socket on path A and one on loopback,
//! the request tracker, master discovery, `NOT_MASTER` following and
//! chunked reads.

use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::num::NonZeroU8;
use std::sync::mpsc;
use std::time::Duration;

use tunnel_control::{
    AuthorityView, ChunkedRead, Control, DuplicateCache, Local, MatchedResponse, Membership,
    Message, MessageType, Query, ReadProgress, Received, RequestError, RequestEvent, Role,
    Transmit, TxtAdoption,
};
use tunnel_host::driver::Driver;
use tunnel_host::net::{BindAt, BindSpec, MAX_DATAGRAM, Net, NetError, SocketId};
use tunnel_host::random::Random;
use tunnel_types::{
    ClientId, DeviceId, Dscp, Epoch, ErrorCode, Instant, Path, QueryKind, RequestId, SenderId,
};

use super::{ClientConfig, ClientError, ClientIdentity, Credentials};
use crate::discovery::{Discovery, DiscoveryEvent};

/// How long a request waits for mDNS to find the master ([DISC-05]).
const MASTER_SEARCH: Duration = Duration::from_secs(3);
/// How often the driver reads browse results while it searches.
const BROWSE_POLL: Duration = Duration::from_millis(100);
/// How many `NOT_MASTER` redirections one request follows ([CTL-30]).
const MAX_FOLLOWS: u8 = 3;
/// How often a chunked read starts again before it fails ([CTL-42]).
const MAX_READ_RESTARTS: u8 = 4;
/// The longest query value that the client reads.
const MAX_READ: u32 = 1 << 24;

/// Where a request goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// The master of the client's system.
    Master,
    /// A fixed address: Identify, or `CreateSystem` on loopback.
    Address(SocketAddrV4),
}

/// What the client asks.
#[derive(Clone, Debug)]
pub(super) enum Request {
    /// One request and one response.
    Single(Message),
    /// A Query, read in chunks to the end ([CTL-40] to [CTL-44]).
    Query {
        kind: QueryKind,
        device: Option<DeviceId>,
    },
}

/// A successful answer.
#[derive(Debug)]
pub(super) enum Answer {
    /// The response of a single request.
    Message(Message),
    /// The whole value of a chunked read.
    Value(Vec<u8>),
}

/// One request from the [`super::Client`], with the way to answer it.
pub(super) struct Call {
    pub(super) target: Target,
    pub(super) request: Request,
    pub(super) reply: Box<dyn FnOnce(Result<Answer, ClientError>) + Send>,
}

/// A call on the network.
struct Active {
    call: Call,
    destination: SocketAddrV4,
    read: Option<ChunkedRead>,
    follows: u8,
    restarts: u8,
}

impl Request {
    fn message_type(&self) -> MessageType {
        match self {
            Self::Single(message) => message.message_type(),
            Self::Query { .. } => MessageType::Query,
        }
    }
}

impl Active {
    /// The request to send now: for a chunked read, the next read.
    fn message(&self) -> Message {
        match &self.call.request {
            Request::Single(message) => message.clone(),
            Request::Query { kind, device } => {
                let next = self
                    .read
                    .as_ref()
                    .map(ChunkedRead::request)
                    .unwrap_or_default();
                Message::Query(Query {
                    offset: next.offset,
                    snapshot: next.snapshot,
                    kind: *kind,
                    device: *device,
                })
            }
        }
    }
}

/// The [`Local`] of a client: its ID, its system, and the epoch of the last
/// master response.
fn local(id: SenderId, credentials: Option<&Credentials>, epoch: Epoch) -> Local<'_> {
    Local {
        id,
        membership: match credentials {
            Some(credentials) => Membership::Member {
                system: credentials.system,
                key: &credentials.key,
            },
            None => Membership::Unadopted,
        },
        epoch,
    }
}

#[derive(Clone, Copy, Debug)]
struct Sockets {
    path_a: SocketId,
    loopback: SocketId,
}

/// The driver of one [`super::Client`].
pub(super) struct ClientDriver {
    /// `None` once the client has gone.
    sockets: Option<Sockets>,
    calls: mpsc::Receiver<Call>,
    control: Control,
    id: SenderId,
    credentials: Option<Credentials>,
    /// The epoch of the last master response ([CTL-10]).
    epoch: Epoch,
    master: Option<SocketAddrV4>,
    /// The master's ID once it answered ([CTL-09]).
    master_id: Option<SenderId>,
    discovery: Option<Box<dyn Discovery>>,
    /// Calls that wait for a master address, with the time they give up.
    searching: Vec<(Instant, Call)>,
    active: BTreeMap<RequestId, Active>,
    outbox: Vec<Transmit>,
}

impl ClientDriver {
    /// Binds the client's sockets on any free port ([CTL-03]).
    pub(super) fn new(
        net: &mut dyn Net,
        config: ClientConfig,
        discovery: Option<Box<dyn Discovery>>,
        calls: mpsc::Receiver<Call>,
        mut random: Box<dyn Random>,
    ) -> Result<Self, NetError> {
        let bind = |at| BindSpec {
            at,
            port: 0,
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
        let id = match config.identity {
            ClientIdentity::Random => ClientId::from_random(random.array()).into(),
            ClientIdentity::Device(device) => device.into(),
        };
        let initial = RequestId(u32::from_le_bytes(random.array()));
        Ok(Self {
            sockets: Some(sockets),
            calls,
            control: Control::new(initial, DuplicateCache::DEVICE_ENTRIES),
            id,
            credentials: config.credentials,
            epoch: Epoch(0),
            master: config.master,
            master_id: None,
            discovery,
            searching: Vec::new(),
            active: BTreeMap::new(),
            outbox: Vec::new(),
        })
    }

    /// Starts a new call.
    fn start(&mut self, now: Instant, call: Call) {
        let pre_adoption = matches!(
            call.request.message_type(),
            MessageType::Identify | MessageType::CreateSystem
        );
        if !pre_adoption && self.credentials.is_none() {
            (call.reply)(Err(ClientError::NoCredentials));
            return;
        }
        match (call.target, self.master) {
            (Target::Address(destination), _) | (Target::Master, Some(destination)) => {
                self.send(
                    now,
                    Active {
                        call,
                        destination,
                        read: None,
                        follows: 0,
                        restarts: 0,
                    },
                );
            }
            (Target::Master, None) => {
                let browsing = self
                    .discovery
                    .as_mut()
                    .is_some_and(|discovery| discovery.browse().is_ok());
                if browsing {
                    self.searching
                        .push((now.saturating_add(MASTER_SEARCH), call));
                } else {
                    (call.reply)(Err(ClientError::NoMaster));
                }
            }
        }
    }

    /// Sends the next request of a call.
    fn send(&mut self, now: Instant, mut active: Active) {
        if matches!(active.call.request, Request::Query { .. }) && active.read.is_none() {
            active.read = Some(ChunkedRead::new(MAX_READ));
        }
        let to = match active.call.target {
            Target::Master => self.master_id,
            Target::Address(_) => None,
        };
        let message = active.message();
        let local = local(self.id, self.credentials.as_ref(), self.epoch);
        match self
            .control
            .requests
            .send(now, &local, active.destination, to, &message)
        {
            Ok((id, transmit)) => {
                self.outbox.push(transmit);
                self.active.insert(id, active);
            }
            Err(RequestError::NotAMember) => (active.call.reply)(Err(ClientError::NoCredentials)),
            // The other request errors cannot happen for client requests:
            // only a body longer than one datagram is left ([CTL-04]).
            Err(_) => (active.call.reply)(Err(ClientError::BadReply(
                "the request does not fit in one datagram",
            ))),
        }
    }

    /// A response to a call ([CTL-26]).
    fn on_response(&mut self, now: Instant, response: MatchedResponse) {
        let header = response.header;
        let Some(mut active) = self.active.remove(&header.request) else {
            return;
        };
        if active.call.target == Target::Master && header.system.is_some() {
            self.epoch = header.epoch;
            self.master_id = Some(header.sender);
        }
        match response.message {
            Message::Error(error) => {
                let redirect = error.master.filter(|_| {
                    error.code.effective() == ErrorCode::NotMaster
                        && active.call.target == Target::Master
                        && active.follows < MAX_FOLLOWS
                });
                if let Some(master) = redirect {
                    // CTL-30: the master is elsewhere now.
                    self.master = Some(master);
                    self.master_id = None;
                    active.destination = master;
                    active.follows += 1;
                    active.read = None;
                    self.send(now, active);
                } else {
                    (active.call.reply)(Err(ClientError::Rejected(error)));
                }
            }
            Message::Chunk(chunk) => {
                let Some(read) = &mut active.read else {
                    (active.call.reply)(Err(ClientError::BadReply("unexpected chunk")));
                    return;
                };
                match read.on_chunk(&chunk) {
                    Ok(ReadProgress::Next(_)) => self.send(now, active),
                    Ok(ReadProgress::Done(value)) => (active.call.reply)(Ok(Answer::Value(value))),
                    // CTL-42: the read has started again at offset 0.
                    Err(_) if active.restarts < MAX_READ_RESTARTS => {
                        active.restarts += 1;
                        self.send(now, active);
                    }
                    Err(_) => (active.call.reply)(Err(ClientError::BadReply("chunked read fails"))),
                }
            }
            message => (active.call.reply)(Ok(Answer::Message(message))),
        }
    }

    /// Reads browse results, and gives up searches that took too long.
    fn search(&mut self, now: Instant) {
        if let Some(discovery) = &mut self.discovery {
            let system = self.credentials.as_ref().map(|c| c.system);
            while let Some(event) = discovery.poll_event() {
                if let DiscoveryEvent::Found(instance) = event
                    && matches!(
                        instance.txt.adoption,
                        TxtAdoption::Adopted { system: found, master: true } if Some(found) == system
                    )
                {
                    self.master = Some(SocketAddrV4::new(instance.address, instance.port));
                    self.master_id = Some(instance.txt.device.into());
                }
            }
        }
        let calls = std::mem::take(&mut self.searching);
        for (until, call) in calls {
            match self.master {
                Some(destination) => self.send(
                    now,
                    Active {
                        call,
                        destination,
                        read: None,
                        follows: 0,
                        restarts: 0,
                    },
                ),
                None if until <= now => (call.reply)(Err(ClientError::NoMaster)),
                None => self.searching.push((until, call)),
            }
        }
    }

    /// The client has gone: close the sockets, and drop every call.
    fn close(&mut self, net: &mut dyn Net) {
        if let Some(sockets) = self.sockets.take() {
            net.close(sockets.path_a);
            net.close(sockets.loopback);
        }
        self.searching.clear();
        self.active.clear();
        self.outbox.clear();
    }
}

impl Driver for ClientDriver {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let sockets = self.sockets?;
        loop {
            match self.calls.try_recv() {
                Ok(call) => self.start(now, call),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.close(net);
                    return None;
                }
            }
        }
        self.search(now);
        let view = AuthorityView {
            accepted_epoch: Epoch(0),
            grandmaster: None,
            role: Role::NotMaster { master: None },
        };
        let mut buf = [0; MAX_DATAGRAM];
        // The loopback socket gets the answer to `CreateSystem` ([CTL-01]).
        for socket in [sockets.path_a, sockets.loopback] {
            while let Ok(Some(received)) = net.recv(socket, &mut buf) {
                let datagram = buf.get(..received.len).unwrap_or_default();
                let local = local(self.id, self.credentials.as_ref(), self.epoch);
                // A client serves no requests: only responses count.
                if let Received::Response(response) =
                    self.control
                        .receive(now, &local, &view, received.from, datagram)
                {
                    self.on_response(now, response);
                }
            }
        }
        while let Some(event) = self.control.requests.poll(now) {
            match event {
                RequestEvent::Retransmit(transmit) => self.outbox.push(transmit),
                RequestEvent::Failed(failed) => {
                    let Some(active) = self.active.remove(&failed.id) else {
                        continue;
                    };
                    // The master may be lost: the next call searches again.
                    if active.call.target == Target::Master && self.discovery.is_some() {
                        self.master = None;
                        self.master_id = None;
                    }
                    (active.call.reply)(Err(ClientError::NoResponse));
                }
            }
        }
        for transmit in self.outbox.drain(..) {
            let socket = if transmit.destination.ip().is_loopback() {
                sockets.loopback
            } else {
                sockets.path_a
            };
            // The tracker retries a request whose datagram did not go.
            let _ = net.send(socket, transmit.destination, &transmit.datagram);
        }
        let search = self
            .searching
            .iter()
            .map(|(until, _)| (*until).min(now.saturating_add(BROWSE_POLL)))
            .min();
        self.control
            .requests
            .next_deadline()
            .into_iter()
            .chain(search)
            .min()
    }
}
