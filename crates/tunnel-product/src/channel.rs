//! The per-device product channel state machine (07 section 11).

use alloc::collections::btree_map::Entry;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::fmt;
use core::mem;
use core::net::SocketAddrV4;

use tunnel_types::constants::MAX_PRODUCT_MESSAGE;
use tunnel_types::{DeviceId, EndpointId, Instant, SystemId, SystemKey};

use crate::receiver::{Accept, ReceiveLane};
use crate::sender::{Expiry, LaneState, Message, Origin, SendLane};
use crate::time::{LOCATION_IDLE_TIMEOUT, MIN_RECEIVE_LANES};
use crate::wire::{
    AckBody, Body, BodyError, BrokenData, DataBody, Datagram, DropReason, Envelope, ErrorBody,
    LaneKey, Namespace, ProductError, SessionId, open,
};

// ------------------------------------------------------------------ public types

/// Identifies one product message at the sender. Handle *n* belongs to the
/// *n*-th call of [`ProductChannel::send`], counted from 0. A rejected send
/// also uses up its number, so handles follow the order of send events
/// (vectors/README.md section 3.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageHandle(pub u64);

/// Why [`ProductChannel::send`] rejects a message at once, with no datagram
/// ([PROD-21]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum SendError {
    /// `too-large`: the message is longer than 65 536 bytes.
    #[error("message is longer than 65536 bytes")]
    TooLarge,
    /// `not-active`: the source endpoint is not active on this device. After
    /// [`ProductChannel::release`] no endpoint is active.
    #[error("source endpoint is not active on this device")]
    NotActive,
    /// `queue-full`: the lane queue holds [`Config::queue_limit`] messages.
    #[error("lane queue is full")]
    QueueFull,
    /// `reserved-namespace`: the namespace is 0, which a device never sends
    /// ([PROD-43]).
    #[error("namespace 0 is reserved")]
    ReservedNamespace,
}

impl SendError {
    /// The reason name of the [PROD-21] table, as the `rejected` output of
    /// the product trace vectors gives it (vectors/README.md section 3.7).
    pub const fn reason(self) -> &'static str {
        match self {
            Self::ReservedNamespace => "reserved-namespace",
            Self::TooLarge => "too-large",
            Self::NotActive => "not-active",
            Self::QueueFull => "queue-full",
        }
    }
}

/// Why the sender fails a message (07 section 7.6). `Display` gives the
/// spec name, such as `not-found`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureReason {
    /// No progress at the 7th timeout.
    Timeout,
    /// The registry has no active host for the destination endpoint.
    NotFound,
    /// The lookup failed.
    NoRegistry,
    /// Error `no-handler` from the receiver.
    NoHandler,
    /// Error `malformed`, or an unknown code, from the receiver.
    Malformed,
    /// The source endpoint is no longer active on this device.
    EndpointMoved,
    /// The device was released from the system.
    Released,
}

impl fmt::Display for FailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "timeout",
            Self::NotFound => "not-found",
            Self::NoRegistry => "no-registry",
            Self::NoHandler => "no-handler",
            Self::Malformed => "malformed",
            Self::EndpointMoved => "endpoint-moved",
            Self::Released => "released",
        })
    }
}

/// Why [`ProductChannel::register_handler`] refuses a handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum HandlerError {
    /// Namespace 0 is never sent, so it has no handler ([PROD-43]).
    #[error("namespace 0 is reserved")]
    ReservedNamespace,
    /// The pair already has a handler ([PROD-44]).
    #[error("endpoint and namespace already have a handler")]
    AlreadyRegistered,
}

/// The device that hosts an endpoint as active, and its path A product
/// channel address (07 section 9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    /// `ResolveReply` key 1: the active host.
    pub host: DeviceId,
    /// `ResolveReply` key 2: the path A product channel address.
    pub addr: SocketAddrV4,
}

/// The answer to a [`Output::Lookup`] ([PROD-40]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LookupResult {
    /// `ResolveReply`.
    Found(Location),
    /// Error `UNKNOWN_ENDPOINT`.
    NotFound,
    /// Any other error, or no response by the end of the deadline class.
    Failed,
}

/// One output of the state machine ([PROD-46]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Send `datagram` as one UDP payload from the product socket.
    Transmit {
        /// The destination address.
        to: SocketAddrV4,
        /// The UDP payload, tag included.
        datagram: Vec<u8>,
    },
    /// Send `ResolveEndpoint` for `endpoint` and give the answer to
    /// [`ProductChannel::handle_lookup`].
    Lookup {
        /// The endpoint to resolve.
        endpoint: EndpointId,
    },
    /// The receiving product took the message.
    Delivered {
        /// The message.
        handle: MessageHandle,
    },
    /// The message cannot be delivered.
    Failed {
        /// The message.
        handle: MessageHandle,
        /// Why.
        reason: FailureReason,
    },
    /// The next message of a lane is ready for its handler. The product
    /// takes it with [`ProductChannel::take`], with the same lane, session
    /// and sequence ([PROD-36]).
    Ready {
        /// The lane.
        lane: LaneKey,
        /// The sender's session of the message.
        session: SessionId,
        /// The sequence number of the message.
        sequence: u64,
        /// True for the first message delivered in a session, and after a
        /// gap ([PROD-33] step 2).
        session_start: bool,
        /// The message bytes.
        message: Vec<u8>,
    },
}

/// Datagrams dropped per receive step, for diagnostics ([PROD-11]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DropCounters {
    /// Step 1: shorter than 17 bytes.
    pub short: u64,
    /// Step 2: bad tag.
    pub tag: u64,
    /// Step 3: bad envelope.
    pub envelope: u64,
    /// Step 4: unknown version.
    pub version: u64,
    /// Step 5: another system.
    pub system: u64,
    /// Step 7: an ack or error body that breaks its CDDL.
    pub body: u64,
}

impl DropCounters {
    fn record(&mut self, reason: DropReason) {
        let counter = match reason {
            DropReason::Short => &mut self.short,
            DropReason::Tag => &mut self.tag,
            DropReason::Envelope => &mut self.envelope,
            DropReason::Version => &mut self.version,
            DropReason::System => &mut self.system,
        };
        *counter = counter.saturating_add(1);
    }
}

/// The identity of the device in the system and its implementation limits.
#[derive(Clone, Debug)]
pub struct Config {
    /// The system key, for the tags.
    pub key: SystemKey,
    /// The system ID ([PROD-10] step 5).
    pub system: SystemId,
    /// This device, envelope key 2 of every datagram it sends.
    pub device: DeviceId,
    /// Messages that one lane queue holds before [`SendError::QueueFull`]
    /// ([PROD-21]). Messages in flight do not count. Use at least 1.
    pub queue_limit: usize,
    /// Receive lanes at the same time. A new lane above this limit gets
    /// error `no-resources`. Values below [`MIN_RECEIVE_LANES`] count as 4
    /// ([PROD-20]).
    pub receive_lanes: usize,
}

impl Config {
    /// The default [`Config::queue_limit`].
    pub const DEFAULT_QUEUE_LIMIT: usize = 64;
    /// The default [`Config::receive_lanes`].
    pub const DEFAULT_RECEIVE_LANES: usize = 16;

    /// Returns a configuration with the default limits.
    pub fn new(key: SystemKey, system: SystemId, device: DeviceId) -> Self {
        Self {
            key,
            system,
            device,
            queue_limit: Self::DEFAULT_QUEUE_LIMIT,
            receive_lanes: Self::DEFAULT_RECEIVE_LANES,
        }
    }
}

// ------------------------------------------------------------------ outbox

/// Seals datagrams and queues outputs.
#[derive(Debug)]
pub(crate) struct Outbox {
    key: SystemKey,
    system: SystemId,
    device: DeviceId,
    outputs: VecDeque<Output>,
}

impl Outbox {
    pub(crate) fn transmit(&mut self, to: SocketAddrV4, lane: LaneKey, body: Body<'_>) {
        let envelope = Envelope {
            system: self.system,
            sender: self.device,
            lane,
        };
        let datagram = Datagram { envelope, body }.seal(&self.key);
        self.outputs.push_back(Output::Transmit { to, datagram });
    }

    pub(crate) fn delivered(&mut self, origin: Origin) {
        if let Origin::Product(handle) = origin {
            self.outputs.push_back(Output::Delivered { handle });
        }
    }

    pub(crate) fn failed(&mut self, origin: Origin, reason: FailureReason) {
        if let Origin::Product(handle) = origin {
            self.outputs.push_back(Output::Failed { handle, reason });
        }
    }

    /// Sends an error to the source of the datagram that caused it
    /// ([PROD-04], [PROD-15]).
    fn error(
        &mut self,
        to: SocketAddrV4,
        lane: LaneKey,
        cause: (Option<SessionId>, u64),
        error: ProductError,
    ) {
        let (session, sequence) = cause;
        let body = ErrorBody {
            session,
            sequence,
            code: error.code(),
        };
        self.transmit(to, lane, Body::Error(body));
    }
}

/// A location cache entry (07 section 9.1).
#[derive(Clone, Copy, Debug)]
struct CacheEntry {
    location: Location,
    last_use: Instant,
}

// ------------------------------------------------------------------ machine

/// The product channel of one device: every sender lane, receiver lane and
/// the location cache, as one sans-IO state machine ([PROD-46]).
///
/// Inputs are the methods that take `&mut self`. Each one queues its
/// outputs; read them with [`Self::poll_output`] before the next input. For
/// the same inputs and random values, the outputs are the same and in the
/// same order ([PROD-47]).
///
/// `R` gives a new random session ID each time a lane leaves `Closed`
/// ([PROD-23]). It should come from a cryptographically secure source.
///
/// Namespace 1 has a built-in echo handler on every active endpoint
/// ([PROD-45]). It takes each message at once. For a message on lane number
/// n below 32 768 it sends the same bytes back on [`LaneKey::echo_reply`]
/// (lane number n + 32 768), and drops the echo if that send fails. A
/// message on lane number 32 768 or above is an echo reply: it gets no echo,
/// so two devices never echo one message back and forth. A product can
/// register its own namespace 1 handler on an endpoint to replace the echo,
/// for example a test tool that reads echo replies.
pub struct ProductChannel<R> {
    random: R,
    queue_limit: usize,
    receive_lane_limit: usize,
    released: bool,
    next_handle: u64,
    active: BTreeSet<EndpointId>,
    handlers: BTreeSet<(EndpointId, Namespace)>,
    send_lanes: BTreeMap<LaneKey, SendLane>,
    receive_lanes: BTreeMap<LaneKey, ReceiveLane>,
    cache: BTreeMap<EndpointId, CacheEntry>,
    lookups: BTreeSet<EndpointId>,
    outbox: Outbox,
    drops: DropCounters,
}

impl<R> fmt::Debug for ProductChannel<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProductChannel")
            .field("released", &self.released)
            .field("active", &self.active)
            .field("handlers", &self.handlers)
            .field("send_lanes", &self.send_lanes)
            .field("receive_lanes", &self.receive_lanes)
            .field("lookups", &self.lookups)
            .field("drops", &self.drops)
            .finish_non_exhaustive()
    }
}

impl<R: FnMut() -> SessionId> ProductChannel<R> {
    /// Makes the product channel of an adopted device, with no active
    /// endpoints and no product handlers.
    pub fn new(config: Config, random: R) -> Self {
        Self {
            random,
            queue_limit: config.queue_limit,
            receive_lane_limit: config.receive_lanes.max(MIN_RECEIVE_LANES),
            released: false,
            next_handle: 0,
            active: BTreeSet::new(),
            handlers: BTreeSet::new(),
            send_lanes: BTreeMap::new(),
            receive_lanes: BTreeMap::new(),
            cache: BTreeMap::new(),
            lookups: BTreeSet::new(),
            outbox: Outbox {
                key: config.key,
                system: config.system,
                device: config.device,
                outputs: VecDeque::new(),
            },
            drops: DropCounters::default(),
        }
    }

    /// Returns the next queued output.
    pub fn poll_output(&mut self) -> Option<Output> {
        self.outbox.outputs.pop_front()
    }

    /// The earliest instant at which the caller must call
    /// [`Self::handle_timer`], or `None` ([PROD-46]). It covers the
    /// retransmission timers and the idle timeouts of lanes and cache
    /// entries.
    pub fn next_deadline(&self) -> Option<Instant> {
        let send = self
            .send_lanes
            .values()
            .flat_map(|lane| [lane.deadline, lane.idle_deadline()])
            .flatten();
        let receive = self.receive_lanes.values().map(ReceiveLane::idle_deadline);
        let cache = self
            .cache
            .values()
            .map(|entry| entry.last_use.saturating_add(LOCATION_IDLE_TIMEOUT));
        send.chain(receive).chain(cache).min()
    }

    /// The dropped-datagram counters ([PROD-11]).
    pub fn drops(&self) -> &DropCounters {
        &self.drops
    }

    /// Registers the product handler for `(endpoint, namespace)`
    /// ([PROD-44]). Its messages come out as [`Output::Ready`]. For
    /// namespace 1 it replaces the built-in echo on that endpoint.
    ///
    /// # Errors
    ///
    /// [`HandlerError`] for namespace 0 or a pair that has a handler.
    pub fn register_handler(
        &mut self,
        endpoint: EndpointId,
        namespace: Namespace,
    ) -> Result<(), HandlerError> {
        if namespace == Namespace::RESERVED {
            return Err(HandlerError::ReservedNamespace);
        }
        if self.handlers.insert((endpoint, namespace)) {
            Ok(())
        } else {
            Err(HandlerError::AlreadyRegistered)
        }
    }

    /// Removes the product handler for `(endpoint, namespace)`. Returns
    /// false when there was none. Later data for the pair gets error
    /// `no-handler`, except namespace 1, which goes back to the echo.
    pub fn unregister_handler(&mut self, endpoint: EndpointId, namespace: Namespace) -> bool {
        self.handlers.remove(&(endpoint, namespace))
    }

    // -------------------------------------------------------------- inputs

    /// Input "Send": queues `message` on `lane` ([PROD-21], [PROD-32]). A
    /// lane that leaves `Closed` takes a new session from the random source.
    ///
    /// [PROD-46] gives Send no time, but a send can start the
    /// retransmission timer, so it takes `now`.
    ///
    /// # Errors
    ///
    /// [`SendError`] when the message is rejected. Nothing is sent then.
    pub fn send(
        &mut self,
        lane: LaneKey,
        message: Vec<u8>,
        now: Instant,
    ) -> Result<MessageHandle, SendError> {
        let handle = MessageHandle(self.next_handle);
        self.next_handle = self.next_handle.wrapping_add(1);
        self.check_send(lane, message.len())?;
        let message = Message {
            origin: Origin::Product(handle),
            bytes: message,
        };
        self.enqueue(lane, message, now);
        Ok(handle)
    }

    /// Input "Datagram": one UDP payload that arrived on the product port
    /// from `from`. Implements the receive steps of [PROD-10].
    pub fn handle_datagram(&mut self, from: SocketAddrV4, payload: &[u8], now: Instant) {
        if self.released {
            return;
        }
        let opened = match open(payload, &self.outbox.key, self.outbox.system) {
            Ok(opened) => opened,
            Err(reason) => {
                self.drops.record(reason);
                return;
            }
        };
        let lane = opened.envelope.lane;
        match opened.body() {
            // Step 6.
            Err(BodyError::UnknownType(_)) => {
                self.outbox
                    .error(from, lane, (None, 0), ProductError::Malformed);
            }
            // Step 7. A broken ack or error gets no reply ([PROD-11]).
            Ok(Body::Ack(ack)) => self.on_ack(lane, &ack, now),
            Ok(Body::Error(error)) => self.on_error(lane, error, now),
            Err(BodyError::Ack | BodyError::Error) => {
                self.drops.body = self.drops.body.saturating_add(1);
            }
            // Steps 8 to 10.
            Ok(Body::Data(data)) => self.on_data(from, lane, Ok(data), now),
            Err(BodyError::Data(broken)) => self.on_data(from, lane, Err(broken), now),
        }
    }

    /// Input "Lookup result" for a lookup that this machine requested
    /// ([PROD-40]). A result for an endpoint with no lookup in progress is
    /// ignored. `now` is for the datagrams and timers that a found location
    /// starts.
    pub fn handle_lookup(&mut self, endpoint: EndpointId, result: LookupResult, now: Instant) {
        if self.released || !self.lookups.remove(&endpoint) {
            return;
        }
        let lanes: Vec<LaneKey> = self
            .send_lanes
            .keys()
            .filter(|lane| lane.destination == endpoint)
            .copied()
            .collect();
        let reason = match result {
            LookupResult::Found(location) => {
                self.cache.insert(
                    endpoint,
                    CacheEntry {
                        location,
                        last_use: now,
                    },
                );
                for lane in lanes {
                    self.relocate(lane, location, now);
                }
                return;
            }
            LookupResult::NotFound => FailureReason::NotFound,
            LookupResult::Failed => FailureReason::NoRegistry,
        };
        // [PROD-32]: `Resolving` gives up; `Open` does nothing.
        for lane in lanes {
            if self
                .send_lanes
                .get(&lane)
                .is_some_and(|state| matches!(state.state, LaneState::Resolving { .. }))
            {
                self.give_up(lane, reason);
            }
        }
    }

    /// Input "Endpoint state": `endpoint` becomes active or inactive on this
    /// device. Give it at the commit media time of the transaction. When an
    /// endpoint becomes inactive, every lane from it gives up with
    /// `endpoint-moved` ([PROD-31]) and every receive lane to it is deleted
    /// ([PROD-35]).
    pub fn set_endpoint_active(&mut self, endpoint: EndpointId, active: bool) {
        if self.released {
            return;
        }
        if active {
            self.active.insert(endpoint);
            return;
        }
        self.active.remove(&endpoint);
        let moved: Vec<LaneKey> = self
            .send_lanes
            .keys()
            .filter(|lane| lane.source == endpoint)
            .copied()
            .collect();
        for lane in moved {
            self.give_up(lane, FailureReason::EndpointMoved);
        }
        self.receive_lanes
            .retain(|lane, _| lane.destination != endpoint);
    }

    /// Input "Take": the product takes the message `sequence` of `session`
    /// that an [`Output::Ready`] of `lane` gave out ([PROD-36]). Then the
    /// next complete message comes out, and an ack goes to the sender.
    ///
    /// Does nothing unless that message is still the given-out message at
    /// `next` of that session: for example, a late Take after a session
    /// change or a base jump deleted the message.
    ///
    /// `now` is for an echo that the take can start, when a namespace 1
    /// product handler was removed ([PROD-45]).
    pub fn take(&mut self, lane: LaneKey, session: SessionId, sequence: u64, now: Instant) {
        if self.released {
            return;
        }
        if self
            .receive_lanes
            .get_mut(&lane)
            .is_some_and(|state| state.take_front(session, sequence))
        {
            self.deliver(lane, now);
        }
    }

    /// Input "Timer": runs every timer that is due at `now`. Retransmission
    /// timers first ([PROD-26]), in lane order, then the idle timeouts of
    /// sender lanes ([PROD-32]), receive lanes ([PROD-34]) and the location
    /// cache ([PROD-41]).
    pub fn handle_timer(&mut self, now: Instant) {
        if self.released {
            return;
        }
        let due: Vec<LaneKey> = self
            .send_lanes
            .iter()
            .filter(|(_, lane)| lane.deadline.is_some_and(|deadline| deadline <= now))
            .map(|(key, _)| *key)
            .collect();
        for lane in due {
            self.expire(lane, now);
        }
        self.send_lanes
            .retain(|_, lane| lane.idle_deadline().is_none_or(|deadline| now < deadline));
        self.receive_lanes
            .retain(|_, lane| now < lane.idle_deadline());
        self.cache
            .retain(|_, entry| now < entry.last_use.saturating_add(LOCATION_IDLE_TIMEOUT));
    }

    /// Input "Release": the device leaves the system. Reports `released` for
    /// every message in flight or queued, lane by lane in lane order, and
    /// deletes all state. After this the machine sends and accepts nothing
    /// ([PROD-05]).
    pub fn release(&mut self) {
        if mem::replace(&mut self.released, true) {
            return;
        }
        for (_, lane) in mem::take(&mut self.send_lanes) {
            lane.give_up(FailureReason::Released, &mut self.outbox);
        }
        self.receive_lanes.clear();
        self.cache.clear();
        self.lookups.clear();
        self.active.clear();
        self.handlers.clear();
    }

    // -------------------------------------------------------------- sender side

    /// The reject checks of [PROD-21], and [PROD-43] for namespace 0.
    fn check_send(&self, lane: LaneKey, length: usize) -> Result<(), SendError> {
        if lane.namespace == Namespace::RESERVED {
            Err(SendError::ReservedNamespace)
        } else if length > MAX_PRODUCT_MESSAGE {
            Err(SendError::TooLarge)
        } else if !self.active.contains(&lane.source) {
            Err(SendError::NotActive)
        } else if self
            .send_lanes
            .get(&lane)
            .is_some_and(|state| state.queue.len() >= self.queue_limit)
        {
            Err(SendError::QueueFull)
        } else {
            Ok(())
        }
    }

    /// Queues a message that passed [`Self::check_send`] ([PROD-32], "Product
    /// sends a message").
    fn enqueue(&mut self, lane: LaneKey, message: Message, now: Instant) {
        if let Some(state) = self.send_lanes.get_mut(&lane) {
            state.queue.push_back(message);
            if state.pump(lane, &mut self.outbox, now) {
                self.touch_location(lane.destination, now);
            }
            return;
        }
        // `Closed`: a new session, next sequence 0, base 0.
        let session = (self.random)();
        let cached = self.cache.get_mut(&lane.destination).map(|entry| {
            entry.last_use = now;
            entry.location
        });
        let state = cached.map_or(LaneState::Resolving { invalidated: None }, LaneState::Open);
        let mut state = SendLane::new(session, state, now);
        state.queue.push_back(message);
        state.pump(lane, &mut self.outbox, now);
        self.send_lanes.insert(lane, state);
        if cached.is_none() {
            self.request_lookup(lane.destination);
        }
    }

    /// Asks for a lookup unless one is in progress for the endpoint
    /// ([PROD-40]).
    fn request_lookup(&mut self, endpoint: EndpointId) {
        if self.lookups.insert(endpoint) {
            self.outbox.outputs.push_back(Output::Lookup { endpoint });
        }
    }

    /// Marks the cached location of `endpoint` as used now ([PROD-41]).
    fn touch_location(&mut self, endpoint: EndpointId, now: Instant) {
        if let Some(entry) = self.cache.get_mut(&endpoint) {
            entry.last_use = now;
        }
    }

    /// A lookup found `location` for the destination of `lane` ([PROD-29],
    /// [PROD-32], [PROD-42]).
    fn relocate(&mut self, lane: LaneKey, location: Location, now: Instant) {
        let Some(state) = self.send_lanes.get_mut(&lane) else {
            return;
        };
        let retransmit = match state.state {
            LaneState::Resolving { invalidated } => invalidated != Some(location.host),
            LaneState::Open(current) if current == location => return,
            LaneState::Open(current) => current.host != location.host,
        };
        state.state = LaneState::Open(location);
        let retransmitted = retransmit && state.retransmit(lane, &mut self.outbox, now);
        let pumped = state.pump(lane, &mut self.outbox, now);
        if retransmitted || pumped {
            self.touch_location(lane.destination, now);
        }
    }

    /// [PROD-24] and [PROD-25] for an ack.
    fn on_ack(&mut self, lane: LaneKey, ack: &AckBody, now: Instant) {
        let Some(state) = self.send_lanes.get_mut(&lane) else {
            return;
        };
        if ack.session != state.session || ack.next > state.next_sequence() {
            return;
        }
        state.on_ack(ack, &mut self.outbox, now);
        if state.pump(lane, &mut self.outbox, now) {
            self.touch_location(lane.destination, now);
        }
    }

    /// [PROD-25], [PROD-28] and [PROD-32] for an error. An unknown code is
    /// `malformed` ([PROD-16]). A `Resolving` lane ignores errors.
    fn on_error(&mut self, lane: LaneKey, error: ErrorBody, now: Instant) {
        let Some(state) = self.send_lanes.get_mut(&lane) else {
            return;
        };
        let LaneState::Open(location) = state.state else {
            return;
        };
        if error.session != Some(state.session) {
            return;
        }
        state.last_activity = now;
        match ProductError::from_code(error.code).unwrap_or(ProductError::Malformed) {
            ProductError::NotHere => {
                // Keep the messages in flight, their bit maps, the timeout
                // count and the timer.
                state.state = LaneState::Resolving {
                    invalidated: Some(location.host),
                };
                self.cache.remove(&lane.destination);
                self.request_lookup(lane.destination);
            }
            ProductError::NoHandler => self.give_up(lane, FailureReason::NoHandler),
            ProductError::Malformed => self.give_up(lane, FailureReason::Malformed),
            ProductError::NoResources => {}
        }
    }

    /// A retransmission timer expired ([PROD-26], [PROD-32]).
    fn expire(&mut self, lane: LaneKey, now: Instant) {
        let Some(state) = self.send_lanes.get_mut(&lane) else {
            return;
        };
        match state.expire(now) {
            Expiry::GiveUp => self.give_up(lane, FailureReason::Timeout),
            Expiry::Retry { relookup } => {
                if state.retransmit(lane, &mut self.outbox, now) {
                    self.touch_location(lane.destination, now);
                }
                if relookup {
                    // [PROD-42]: keep the current location until the answer.
                    self.request_lookup(lane.destination);
                }
            }
        }
    }

    /// Gives up the lane ([PROD-30]). A timeout also invalidates the location
    /// of the destination ([PROD-41]).
    fn give_up(&mut self, lane: LaneKey, reason: FailureReason) {
        if let Some(state) = self.send_lanes.remove(&lane) {
            state.give_up(reason, &mut self.outbox);
            if reason == FailureReason::Timeout {
                self.cache.remove(&lane.destination);
            }
        }
    }

    // -------------------------------------------------------------- receiver side

    /// Steps 8 to 10 of [PROD-10] for a data datagram.
    fn on_data(
        &mut self,
        from: SocketAddrV4,
        lane: LaneKey,
        data: Result<DataBody<'_>, BrokenData>,
        now: Instant,
    ) {
        let cause = match &data {
            Ok(data) => (Some(data.session), data.sequence),
            Err(broken) => (broken.session, broken.sequence),
        };
        let error = if !self.active.contains(&lane.destination) {
            Some(ProductError::NotHere)
        } else if !self.has_handler(lane) {
            Some(ProductError::NoHandler)
        } else {
            data.as_ref().err().map(|_| ProductError::Malformed)
        };
        match (error, data) {
            (Some(error), _) => self.outbox.error(from, lane, cause, error),
            (None, Ok(data)) => self.receive(from, lane, &data, now),
            (None, Err(_)) => {}
        }
    }

    /// True when a handler exists for the destination and namespace of
    /// `lane`: a product handler, or the echo of namespace 1 ([PROD-44],
    /// [PROD-45]).
    fn has_handler(&self, lane: LaneKey) -> bool {
        lane.namespace == Namespace::TEST
            || self.handlers.contains(&(lane.destination, lane.namespace))
    }

    /// True when the lane's messages go to the built-in echo ([PROD-45]).
    fn is_echo(&self, lane: LaneKey) -> bool {
        lane.namespace == Namespace::TEST
            && !self.handlers.contains(&(lane.destination, lane.namespace))
    }

    /// [PROD-33] for a data body that passed [PROD-10].
    fn receive(&mut self, from: SocketAddrV4, lane: LaneKey, data: &DataBody<'_>, now: Instant) {
        let cause = (Some(data.session), data.sequence);
        // Step 1: lane.
        let lanes_full = self.receive_lanes.len() >= self.receive_lane_limit;
        let state = match self.receive_lanes.entry(lane) {
            Entry::Occupied(entry) => {
                let state = entry.into_mut();
                if state.has_ended(data.session) {
                    return;
                }
                if state.session != data.session {
                    state.restart(data.session, data.base);
                }
                state
            }
            Entry::Vacant(_) if lanes_full => {
                self.outbox
                    .error(from, lane, cause, ProductError::NoResources);
                return;
            }
            Entry::Vacant(entry) => {
                entry.insert(ReceiveLane::new(data.session, data.base, now, from))
            }
        };
        state.last_receive = now;
        state.peer = from;
        // Steps 2 to 7, and 9.
        let error = match state.accept(data) {
            Accept::Ack | Accept::Stored => None,
            Accept::Malformed => Some(ProductError::Malformed),
            Accept::NoResources => Some(ProductError::NoResources),
        };
        if let Some(error) = error {
            self.outbox.error(from, lane, cause, error);
            return;
        }
        // Step 8. It also runs after steps 3 and 4, because the base jump of
        // step 2 can make the message at the new `next` complete.
        self.deliver(lane, now);
    }

    /// Step 8 of [PROD-33] and [PROD-36]: gives the complete message at
    /// `next` to its handler, then sends the pending ack ([PROD-38]). The
    /// echo handler takes each message at once and, for an echo request,
    /// sends it back after the ack ([PROD-45]).
    fn deliver(&mut self, lane: LaneKey, now: Instant) {
        let echo = self.is_echo(lane);
        let Some(state) = self.receive_lanes.get_mut(&lane) else {
            return;
        };
        let mut echoes = Vec::new();
        while let Some(given) = state.give_front() {
            if echo {
                state.take_front(given.session, given.sequence);
                echoes.push(given.message);
            } else {
                self.outbox.outputs.push_back(Output::Ready {
                    lane,
                    session: given.session,
                    sequence: given.sequence,
                    session_start: given.session_start,
                    message: given.message,
                });
                break;
            }
        }
        if let Some(ack) = state.take_ack() {
            self.outbox.transmit(state.peer, lane, Body::Ack(ack));
        }
        // An echo reply lane gets no echo.
        let Some(reply) = lane.echo_reply() else {
            return;
        };
        for bytes in echoes {
            // If the echo cannot be sent, it is dropped.
            if self.check_send(reply, bytes.len()).is_ok() {
                let message = Message {
                    origin: Origin::Echo,
                    bytes,
                };
                self.enqueue(reply, message, now);
            }
        }
    }
}
