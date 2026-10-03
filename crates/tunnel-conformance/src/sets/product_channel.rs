//! Set `product-channel` (vectors/README.md section 3.7): the product
//! channel datagrams (07 sections 4 and 5) and traces of the state machine
//! (07 sections 6 to 11, [PROD-46], [PROD-47]).

use core::net::{Ipv4Addr, SocketAddrV4};

use serde::Serialize;
use tunnel_core::product::{
    AckBody, Body, Config, DataBody, Datagram, Envelope, ErrorBody, LaneKey, Location,
    LookupResult, Namespace, Output, Partial, ProductChannel, ProductError, SessionId,
    seal_message,
};
use tunnel_core::types::{DeviceId, EndpointId, Instant, SystemId, SystemKey, cbor};

use super::{DEVICE, MASTER, SYSTEM, Seeded, system_key};
use crate::format::{Hex, Of, Operation, Rendered, Vector, VectorFile};

const SET: &str = "product-channel";

/// The envelope inputs of `fragment` and `ack`.
#[derive(Clone, Serialize)]
struct EnvelopeFields {
    system_key_hex: Hex<[u8; 32]>,
    system_id_hex: Hex<[u8; 16]>,
    sender_hex: Hex<[u8; 8]>,
    source_hex: Hex<[u8; 16]>,
    destination_hex: Hex<[u8; 16]>,
    namespace: u16,
    lane: u16,
}

impl EnvelopeFields {
    fn new(sender: DeviceId, lane: LaneKey) -> Self {
        Self {
            system_key_hex: Hex(*system_key().as_bytes()),
            system_id_hex: Hex(SYSTEM.0),
            sender_hex: Hex(sender.0),
            source_hex: Hex(lane.source.0),
            destination_hex: Hex(lane.destination.0),
            namespace: lane.namespace.0,
            lane: lane.number,
        }
    }

    fn key(&self) -> SystemKey {
        SystemKey::from_bytes(self.system_key_hex.0)
    }

    fn envelope(&self) -> Envelope {
        Envelope {
            system: SystemId(self.system_id_hex.0),
            sender: DeviceId(self.sender_hex.0),
            lane: LaneKey {
                source: EndpointId(self.source_hex.0),
                destination: EndpointId(self.destination_hex.0),
                namespace: Namespace(self.namespace),
                number: self.lane,
            },
        }
    }
}

/// `fragment`: the data datagrams of one message ([PROD-13], [PROD-17]).
#[derive(Serialize)]
struct Fragment {
    #[serde(flatten)]
    envelope: EnvelopeFields,
    session: u64,
    sequence: u64,
    base: u64,
    message_hex: Hex,
}

/// The `fragment` output.
#[derive(Serialize)]
struct Fragments {
    datagrams_hex: Vec<Hex>,
}

impl Operation for Fragment {
    const OP: &'static str = "fragment";
    type Output = Fragments;

    fn run(&self) -> Fragments {
        let datagrams = seal_message(
            &self.envelope.key(),
            self.envelope.envelope(),
            SessionId::new(self.session).expect("vector sessions are not 0"),
            self.sequence,
            self.base,
            &self.message_hex.0,
        )
        .expect("vector messages are at most 65536 bytes");
        Fragments {
            datagrams_hex: datagrams.into_iter().map(Hex).collect(),
        }
    }
}

/// `ack`: one ack datagram ([PROD-14]).
#[derive(Serialize)]
struct Ack {
    #[serde(flatten)]
    envelope: EnvelopeFields,
    session: u64,
    next: u64,
    partial: Vec<(u64, u64)>,
}

/// The `ack` output.
#[derive(Serialize)]
struct AckDatagram {
    datagram_hex: Hex,
}

impl Operation for Ack {
    const OP: &'static str = "ack";
    type Output = AckDatagram;

    fn run(&self) -> AckDatagram {
        let body = AckBody {
            session: SessionId::new(self.session).expect("vector sessions are not 0"),
            next: self.next,
            partial: self
                .partial
                .iter()
                .map(|&(sequence, received)| Partial { sequence, received })
                .collect(),
        };
        let datagram = Datagram {
            envelope: self.envelope.envelope(),
            body: Body::Ack(body),
        };
        AckDatagram {
            datagram_hex: Hex(datagram.seal(&self.envelope.key())),
        }
    }
}

/// A lane key as the trace writes it.
#[derive(Clone, Copy, Serialize)]
struct Lane {
    source_hex: Hex<[u8; 16]>,
    destination_hex: Hex<[u8; 16]>,
    namespace: u16,
    lane: u16,
}

impl From<LaneKey> for Lane {
    fn from(lane: LaneKey) -> Self {
        Self {
            source_hex: Hex(lane.source.0),
            destination_hex: Hex(lane.destination.0),
            namespace: lane.namespace.0,
            lane: lane.number,
        }
    }
}

impl From<Lane> for LaneKey {
    fn from(lane: Lane) -> Self {
        Self {
            source: EndpointId(lane.source_hex.0),
            destination: EndpointId(lane.destination_hex.0),
            namespace: Namespace(lane.namespace),
            number: lane.lane,
        }
    }
}

/// A lookup result: a location, `"not-found"` or `"failed"`.
#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Found {
    Location {
        device_hex: Hex<[u8; 8]>,
        addr: SocketAddrV4,
    },
    Missing(&'static str),
}

/// One input of a trace.
#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case")]
enum Input {
    Send {
        lane: Lane,
        message_hex: Hex,
    },
    Datagram {
        from: SocketAddrV4,
        datagram_hex: Hex,
    },
    LookupResult {
        endpoint_hex: Hex<[u8; 16]>,
        location: Found,
    },
    EndpointState {
        endpoint_hex: Hex<[u8; 16]>,
        active: bool,
    },
    Take {
        lane: Lane,
        session: u64,
        sequence: u64,
    },
    Timer {},
    Release {},
}

/// One event of a trace: an input at a monotonic time.
#[derive(Clone, Serialize)]
struct Event {
    at_us: u64,
    #[serde(flatten)]
    input: Input,
}

/// `trace`: a run of the product channel state machine of one device.
#[derive(Serialize)]
struct Trace {
    role: &'static str,
    system_key_hex: Hex<[u8; 32]>,
    system_id_hex: Hex<[u8; 16]>,
    device_hex: Hex<[u8; 8]>,
    active_endpoints_hex: Vec<Hex<[u8; 16]>>,
    handlers: Vec<(Hex<[u8; 16]>, u16)>,
    random: Vec<u64>,
    queue_limit: usize,
    events: Vec<Event>,
}

/// One output of a trace, with the index of the event that caused it.
#[derive(Serialize)]
struct Caused {
    event: usize,
    #[serde(flatten)]
    output: Emitted,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Emitted {
    Transmit {
        to: SocketAddrV4,
        datagram_hex: Hex,
    },
    Lookup {
        endpoint_hex: Hex<[u8; 16]>,
    },
    Delivered {
        handle: u64,
    },
    Failed {
        handle: u64,
        reason: String,
    },
    Rejected {
        handle: u64,
        reason: &'static str,
    },
    Ready {
        lane: Lane,
        session: u64,
        sequence: u64,
        session_start: bool,
        message_hex: Hex,
    },
}

impl From<Output> for Emitted {
    fn from(output: Output) -> Self {
        match output {
            Output::Transmit { to, datagram } => Self::Transmit {
                to,
                datagram_hex: Hex(datagram),
            },
            Output::Lookup { endpoint } => Self::Lookup {
                endpoint_hex: Hex(endpoint.0),
            },
            Output::Delivered { handle } => Self::Delivered { handle: handle.0 },
            Output::Failed { handle, reason } => Self::Failed {
                handle: handle.0,
                reason: reason.to_string(),
            },
            Output::Ready {
                lane,
                session,
                sequence,
                session_start,
                message,
            } => Self::Ready {
                lane: lane.into(),
                session: session.get(),
                sequence,
                session_start,
                message_hex: Hex(message),
            },
        }
    }
}

/// The `trace` output.
#[derive(Serialize)]
struct Outputs {
    outputs: Vec<Caused>,
}

impl Operation for Trace {
    const OP: &'static str = "trace";
    type Output = Outputs;

    fn run(&self) -> Outputs {
        let mut random = self.random.iter().copied();
        let config = Config {
            queue_limit: self.queue_limit,
            ..Config::new(
                SystemKey::from_bytes(self.system_key_hex.0),
                SystemId(self.system_id_hex.0),
                DeviceId(self.device_hex.0),
            )
        };
        let mut channel = ProductChannel::new(config, || {
            random
                .next()
                .and_then(SessionId::new)
                .expect("the trace gives a non-zero random value for each new session")
        });
        for endpoint in &self.active_endpoints_hex {
            channel.set_endpoint_active(EndpointId(endpoint.0), true);
        }
        for (endpoint, namespace) in &self.handlers {
            channel
                .register_handler(EndpointId(endpoint.0), Namespace(*namespace))
                .expect("vector handlers are valid");
        }
        let mut outputs = Vec::new();
        let mut handle = 0;
        for (event, Event { at_us, input }) in self.events.iter().enumerate() {
            let now = Instant::from_micros(*at_us);
            match input {
                Input::Send { lane, message_hex } => {
                    if let Err(error) = channel.send((*lane).into(), message_hex.0.clone(), now) {
                        outputs.push(Caused {
                            event,
                            output: Emitted::Rejected {
                                handle,
                                reason: error.reason(),
                            },
                        });
                    }
                    handle += 1;
                }
                Input::Datagram { from, datagram_hex } => {
                    channel.handle_datagram(*from, &datagram_hex.0, now);
                }
                Input::LookupResult {
                    endpoint_hex,
                    location,
                } => {
                    let result = match location {
                        Found::Location { device_hex, addr } => LookupResult::Found(Location {
                            host: DeviceId(device_hex.0),
                            addr: *addr,
                        }),
                        Found::Missing("not-found") => LookupResult::NotFound,
                        Found::Missing(_) => LookupResult::Failed,
                    };
                    channel.handle_lookup(EndpointId(endpoint_hex.0), result, now);
                }
                Input::EndpointState {
                    endpoint_hex,
                    active,
                } => channel.set_endpoint_active(EndpointId(endpoint_hex.0), *active),
                Input::Take {
                    lane,
                    session,
                    sequence,
                } => channel.take(
                    (*lane).into(),
                    SessionId::new(*session).expect("vector sessions are not 0"),
                    *sequence,
                    now,
                ),
                Input::Timer {} => channel.handle_timer(now),
                Input::Release {} => channel.release(),
            }
            outputs.extend(
                std::iter::from_fn(|| channel.poll_output()).map(|output| Caused {
                    event,
                    output: output.into(),
                }),
            );
        }
        Outputs { outputs }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    Fragment(Of<Fragment>),
    Ack(Of<Ack>),
    Trace(Of<Trace>),
}

// ------------------------------------------------------------------ trace parts

/// Endpoint `n`: a UUID version 7.
const fn endpoint(n: u8) -> EndpointId {
    EndpointId([
        0x01, 0x92, 0xd4, 0xe0, 0x7b, 0x1a, 0x7c, 0x3e, 0x8f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, n,
    ])
}

/// The endpoints that the traced device hosts, and the remote ones.
const LOCAL: EndpointId = endpoint(1);
const LOCAL_2: EndpointId = endpoint(2);
const REMOTE: EndpointId = endpoint(11);
const REMOTE_2: EndpointId = endpoint(12);

/// The traced device is device 1; its peers are devices 2 and 3.
const SELF: DeviceId = MASTER;
const PEER: DeviceId = DEVICE;
const PEER_2: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x03]);
const PEER_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 5142);
const PEER_2_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 30), 5142);

/// A lane in namespace 2 (Lambda) with lane number `number`.
const fn lane(source: EndpointId, destination: EndpointId, number: u16) -> LaneKey {
    LaneKey {
        source,
        destination,
        namespace: Namespace::LAMBDA,
        number,
    }
}

/// The trace of one device, built event by event. Times are in µs.
struct Script {
    role: &'static str,
    active: Vec<EndpointId>,
    handlers: Vec<(EndpointId, Namespace)>,
    random: Vec<u64>,
    queue_limit: usize,
    events: Vec<Event>,
}

impl Script {
    fn sender(random: Vec<u64>) -> Self {
        Self {
            role: "sender",
            active: vec![LOCAL],
            handlers: Vec::new(),
            random,
            queue_limit: Config::DEFAULT_QUEUE_LIMIT,
            events: Vec::new(),
        }
    }

    /// A receiver that hosts `LOCAL` with a namespace 2 handler.
    fn receiver(random: Vec<u64>) -> Self {
        Self {
            role: "receiver",
            handlers: vec![(LOCAL, Namespace::LAMBDA)],
            ..Self::sender(random)
        }
    }

    fn at(&mut self, at_us: u64, input: Input) -> &mut Self {
        self.events.push(Event { at_us, input });
        self
    }

    fn send(&mut self, at_us: u64, lane: LaneKey, message: &[u8]) -> &mut Self {
        self.at(
            at_us,
            Input::Send {
                lane: lane.into(),
                message_hex: Hex(message.to_vec()),
            },
        )
    }

    fn datagram(&mut self, at_us: u64, from: SocketAddrV4, datagram: Vec<u8>) -> &mut Self {
        self.at(
            at_us,
            Input::Datagram {
                from,
                datagram_hex: Hex(datagram),
            },
        )
    }

    fn found(
        &mut self,
        at_us: u64,
        endpoint: EndpointId,
        host: DeviceId,
        addr: SocketAddrV4,
    ) -> &mut Self {
        self.at(
            at_us,
            Input::LookupResult {
                endpoint_hex: Hex(endpoint.0),
                location: Found::Location {
                    device_hex: Hex(host.0),
                    addr,
                },
            },
        )
    }

    fn missing(&mut self, at_us: u64, endpoint: EndpointId, result: &'static str) -> &mut Self {
        self.at(
            at_us,
            Input::LookupResult {
                endpoint_hex: Hex(endpoint.0),
                location: Found::Missing(result),
            },
        )
    }

    fn endpoint_state(&mut self, at_us: u64, endpoint: EndpointId, active: bool) -> &mut Self {
        self.at(
            at_us,
            Input::EndpointState {
                endpoint_hex: Hex(endpoint.0),
                active,
            },
        )
    }

    fn take(&mut self, at_us: u64, lane: LaneKey, session: u64, sequence: u64) -> &mut Self {
        self.at(
            at_us,
            Input::Take {
                lane: lane.into(),
                session,
                sequence,
            },
        )
    }

    fn timer(&mut self, at_us: u64) -> &mut Self {
        self.at(at_us, Input::Timer {})
    }

    fn release(&mut self, at_us: u64) -> &mut Self {
        self.at(at_us, Input::Release {})
    }

    fn trace(&self) -> Trace {
        Trace {
            role: self.role,
            system_key_hex: Hex(*system_key().as_bytes()),
            system_id_hex: Hex(SYSTEM.0),
            device_hex: Hex(SELF.0),
            active_endpoints_hex: self.active.iter().map(|e| Hex(e.0)).collect(),
            handlers: self
                .handlers
                .iter()
                .map(|(e, ns)| (Hex(e.0), ns.0))
                .collect(),
            random: self.random.clone(),
            queue_limit: self.queue_limit,
            events: self.events.clone(),
        }
    }
}

/// A datagram that `sender` seals for `lane`.
fn sealed(sender: DeviceId, lane: LaneKey, body: Body<'_>) -> Vec<u8> {
    Datagram {
        envelope: Envelope {
            system: SYSTEM,
            sender,
            lane,
        },
        body,
    }
    .seal(&system_key())
}

/// Fragment `index` of `message`, sequence `sequence` of `session`, from
/// the peer.
fn data(
    lane: LaneKey,
    session: u64,
    sequence: u64,
    base: u64,
    message: &[u8],
    index: usize,
) -> Vec<u8> {
    let session = SessionId::new(session).expect("vector sessions are not 0");
    let body =
        DataBody::new(session, sequence, base, message, index).expect("a fragment of the message");
    sealed(PEER, lane, Body::Data(body))
}

/// An ack from `sender`.
fn ack(
    sender: DeviceId,
    lane: LaneKey,
    session: u64,
    next: u64,
    partial: &[(u64, u64)],
) -> Vec<u8> {
    let body = AckBody {
        session: SessionId::new(session).expect("vector sessions are not 0"),
        next,
        partial: partial
            .iter()
            .map(|&(sequence, received)| Partial { sequence, received })
            .collect(),
    };
    sealed(sender, lane, Body::Ack(body))
}

/// An error from `sender` with a raw code.
fn error(sender: DeviceId, lane: LaneKey, session: u64, sequence: u64, code: u64) -> Vec<u8> {
    let body = ErrorBody {
        session: SessionId::new(session),
        sequence,
        code,
    };
    sealed(sender, lane, Body::Error(body))
}

/// A datagram with envelope key 7 = `message_type` and a raw body, for the
/// cases that the core does not seal: an unknown type, a broken data body.
fn raw(lane: LaneKey, message_type: u8, body: &[u8]) -> Vec<u8> {
    let mut envelope = vec![0xa9, 0x00, 0x00, 0x01];
    envelope.extend(cbor::encode(&SYSTEM));
    envelope.push(0x02);
    envelope.extend(cbor::encode(&PEER));
    envelope.push(0x03);
    envelope.extend(cbor::encode(&lane.source));
    envelope.push(0x04);
    envelope.extend(cbor::encode(&lane.destination));
    envelope.push(0x05);
    envelope.extend(cbor::encode(&lane.namespace.0));
    envelope.push(0x06);
    envelope.extend(cbor::encode(&lane.number));
    envelope.push(0x07);
    envelope.extend(cbor::encode(&message_type));
    envelope.push(0x08);
    envelope.extend_from_slice(body);
    let tag = system_key().tag(&[&envelope]);
    [envelope, tag.0.to_vec()].concat()
}

/// The `product-channel` file.
pub(crate) fn generate() -> Rendered {
    let mut random = Seeded::new(0x7072_6f64_7563_7401);
    let mut bytes = |len: usize| random.bytes(len);

    // ---------------------------------------------------------- fragment, ack
    let wire_lane = lane(LOCAL, REMOTE, 7);
    let fragments = [
        (
            "empty-message",
            "A message of 0 bytes: one fragment with no bytes (PROD-17).",
            0,
        ),
        ("one-byte", "A message of 1 byte: one fragment.", 1),
        (
            "1024-bytes",
            "A message of 1024 bytes: one full fragment.",
            1_024,
        ),
        (
            "1025-bytes",
            "A message of 1025 bytes: a full fragment and a fragment of 1 byte.",
            1_025,
        ),
    ];
    let mut vectors: Vec<Case> = fragments
        .into_iter()
        .map(|(name, description, len)| {
            Case::Fragment(Vector::new(
                format!("fragment-{name}"),
                format!("{description} Session 0x1122334455667788, sequence 3, base 1."),
                Fragment {
                    envelope: EnvelopeFields::new(SELF, wire_lane),
                    session: 0x1122_3344_5566_7788,
                    sequence: 3,
                    base: 1,
                    message_hex: Hex(bytes(len)),
                },
            ))
        })
        .collect();
    vectors.push(Case::Fragment(Vector::new(
        "fragment-65536-largest-values",
        "A message of 65536 bytes (64 fragments) with sequence and base 2^64 - 2, the largest \
         sequence that is used, session 2^64 - 1, and namespace and lane 65535. The last datagram \
         is the largest data datagram, 1162 bytes (07 section 5.5).",
        Fragment {
            envelope: EnvelopeFields::new(
                SELF,
                LaneKey {
                    namespace: Namespace(u16::MAX),
                    number: u16::MAX,
                    ..wire_lane
                },
            ),
            session: u64::MAX,
            sequence: u64::MAX - 1,
            base: u64::MAX - 1,
            message_hex: Hex(bytes(65_536)),
        },
    )));
    vectors.push(Case::Ack(Vector::new(
        "ack-no-partial",
        "An ack with next 5 and no partial entries: key 2 is absent (PROD-14).",
        Ack {
            envelope: EnvelopeFields::new(PEER, wire_lane),
            session: 0x1122_3344_5566_7788,
            next: 5,
            partial: Vec::new(),
        },
    )));
    vectors.push(Case::Ack(Vector::new(
        "ack-one-partial",
        "An ack with next 5 and one partial entry: fragments 0 and 2 of message 6.",
        Ack {
            envelope: EnvelopeFields::new(PEER, wire_lane),
            session: 0x1122_3344_5566_7788,
            next: 5,
            partial: vec![(6, 0b101)],
        },
    )));
    vectors.push(Case::Ack(Vector::new(
        "ack-eight-full-partials",
        "An ack with 8 partial entries, every bit map set, for messages 2^64 - 9 to 2^64 - 2, \
         session 2^64 - 1, namespace and lane 65535: the largest ack datagram, 269 bytes \
         (07 section 5.5).",
        Ack {
            envelope: EnvelopeFields::new(
                PEER,
                LaneKey {
                    namespace: Namespace(u16::MAX),
                    number: u16::MAX,
                    ..wire_lane
                },
            ),
            session: u64::MAX,
            next: u64::MAX - 8,
            partial: (1..=8)
                .rev()
                .map(|back| (u64::MAX - back, u64::MAX))
                .collect(),
        },
    )));

    // ---------------------------------------------------------- traces
    let mut traces: Vec<(&str, &str, Script)> = Vec::new();
    let to_peer = lane(LOCAL, REMOTE, 0);
    let from_peer = lane(REMOTE, LOCAL, 0);
    let s = 0x5e55_1011_0000_0001;
    let peer_s = 0x9ee2_0000_0000_0001;

    {
        let message = bytes(2_100);
        let mut script = Script::sender(vec![s]);
        script
            .send(0, to_peer, &message)
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .datagram(5000, PEER_ADDR, ack(PEER, to_peer, s, 0, &[(0, 0b101)]))
            .datagram(5500, PEER_ADDR, ack(PEER, to_peer, s, 0, &[(0, 0b101)]))
            .timer(55_000)
            .datagram(60_000, PEER_ADDR, ack(PEER, to_peer, s, 1, &[]));
        traces.push((
            "sender-partial-ack",
            "A 2100-byte message (3 fragments) needs a lookup, then goes out. An ack holds \
             fragments 0 and 2, and a duplicate of it makes no progress. The timer at 55 ms \
             sends only fragment 1 (PROD-27). The next ack delivers handle 0.",
            script,
        ));
    }
    {
        let (m0, m1) = (bytes(2_100), bytes(10));
        let mut script = Script::receiver(Vec::new());
        script
            .datagram(0, PEER_ADDR, data(from_peer, peer_s, 0, 0, &m0, 2))
            .datagram(100, PEER_ADDR, data(from_peer, peer_s, 0, 0, &m0, 0))
            .datagram(200, PEER_ADDR, data(from_peer, peer_s, 0, 0, &m0, 0))
            .datagram(300, PEER_ADDR, data(from_peer, peer_s, 1, 0, &m1, 0))
            .datagram(50_000, PEER_ADDR, data(from_peer, peer_s, 0, 0, &m0, 1))
            .take(51_000, from_peer, peer_s, 0)
            .take(52_000, from_peer, peer_s, 1)
            .datagram(53_000, PEER_ADDR, data(from_peer, peer_s, 0, 0, &m0, 0));
        traces.push((
            "receiver-loss-reorder-duplicates",
            "Fragment 2 of message 0 arrives first, fragment 0 twice, fragment 1 is lost and \
             comes again at 50 ms; message 1 arrives before message 0 is complete. Each \
             datagram gets an ack with partial entries; messages are ready in order. A copy of \
             a delivered message gets an ack only (PROD-33 step 3).",
            script,
        ));
    }
    {
        let mut script = Script::sender(vec![s, s + 1]);
        script
            .send(0, to_peer, &bytes(100))
            .found(0, REMOTE, PEER, PEER_ADDR)
            .timer(50_000)
            .timer(150_000)
            .found(160_000, REMOTE, PEER, PEER_ADDR)
            .timer(350_000)
            .send(500_000, to_peer, &bytes(10))
            .timer(750_000)
            .timer(1_550_000)
            .timer(2_350_000)
            .timer(3_150_000)
            .send(3_200_000, to_peer, &bytes(10));
        traces.push((
            "sender-timeouts-to-give-up",
            "No ack comes. The timer at 50, 150, 350, 750, 1550 and 2350 ms retransmits; the \
             2nd timeout also asks for a new lookup, which gives the same location (PROD-26, \
             PROD-42). At the 7th timeout (3150 ms) both messages fail with `timeout` and the \
             location is invalidated, so the next send starts a new session with a lookup.",
            script,
        ));
    }
    {
        let to_peer_2 = lane(LOCAL, REMOTE_2, 0);
        let mut script = Script::sender(vec![s, s + 1]);
        script
            .send(0, to_peer, &bytes(10))
            .send(0, to_peer_2, &bytes(10))
            .missing(250_000, REMOTE, "not-found")
            .missing(250_000, REMOTE_2, "failed")
            .missing(300_000, REMOTE, "not-found");
        traces.push((
            "sender-lookup-failures",
            "Two lanes wait for lookups. One lookup finds no active host: `not-found`. The \
             other fails: `no-registry` (PROD-30, PROD-40). A result with no lookup in progress \
             is ignored.",
            script,
        ));
    }
    {
        let mut script = Script::sender(vec![s]);
        script
            .send(0, to_peer, &bytes(10))
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .datagram(
                2000,
                PEER_ADDR,
                error(PEER, to_peer, s, 0, ProductError::NotHere.code()),
            )
            .send(3000, to_peer, &bytes(20))
            .datagram(
                4000,
                PEER_ADDR,
                error(PEER, to_peer, s, 0, ProductError::NoHandler.code()),
            )
            .found(10_000, REMOTE, PEER_2, PEER_2_ADDR)
            .datagram(12_000, PEER_2_ADDR, ack(PEER_2, to_peer, s, 2, &[]));
        traces.push((
            "sender-not-here-relocation",
            "Error `not-here` moves the lane to Resolving and asks for a lookup (PROD-28). A \
             message sent meanwhile waits, and an error while Resolving is ignored. The lookup \
             gives another host, so the message in flight goes again at once to the new \
             address with the waiting one (PROD-29). Its ack delivers both.",
            script,
        ));
    }
    {
        let lanes = [0, 1, 2, 3, 4].map(|number| lane(LOCAL, REMOTE, number));
        let mut script = Script::sender(vec![s, s + 1, s + 2, s + 3, s + 4]);
        for lane in lanes {
            script.send(0, lane, &bytes(10));
        }
        script
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .datagram(
                2000,
                PEER_ADDR,
                error(PEER, lanes[0], s, 0, ProductError::NoHandler.code()),
            )
            .datagram(
                2000,
                PEER_ADDR,
                error(PEER, lanes[1], s + 1, 0, ProductError::Malformed.code()),
            )
            .datagram(
                2000,
                PEER_ADDR,
                error(PEER, lanes[2], s + 2, 0, ProductError::NoResources.code()),
            )
            .datagram(2000, PEER_ADDR, error(PEER, lanes[3], s + 3, 0, 9))
            .datagram(
                2000,
                PEER_ADDR,
                error(PEER, lanes[4], s, 0, ProductError::NoHandler.code()),
            )
            .datagram(2000, PEER_ADDR, ack(PEER, lanes[4], s + 4, 5, &[]))
            .timer(51_000);
        traces.push((
            "sender-error-codes",
            "Five lanes to one endpoint share one lookup (PROD-40). Lane 0 gets `no-handler` \
             and lane 1 `malformed`: each fails. Lane 2 gets `no-resources`: no change, and \
             the timer retransmits. Lane 3 gets code 9, read as `malformed` (PROD-16). Lane 4 \
             gets an error of another session and an ack with next above its next sequence: \
             both ignored (PROD-25).",
            script,
        ));
    }
    {
        let inactive = lane(REMOTE, LOCAL_2, 0);
        let other_namespace = LaneKey {
            namespace: Namespace::ENTANGLE,
            ..from_peer
        };
        let broken = DataBody {
            fragment: &[0; 5],
            ..DataBody::new(SessionId::new(peer_s).expect("not 0"), 0, 0, &[0; 10], 0)
                .expect("a fragment of the message")
        };
        let session_zero = raw(
            from_peer,
            0,
            &hex::decode("a600000100020003010400054100").expect("hex"),
        );
        let mut wrong_tag = data(from_peer, peer_s, 0, 0, &[1], 0);
        if let Some(last) = wrong_tag.last_mut() {
            *last ^= 1;
        }
        let other_system = Datagram {
            envelope: Envelope {
                system: SystemId([0x11; 16]),
                sender: PEER,
                lane: from_peer,
            },
            body: Body::Data(
                DataBody::new(SessionId::new(peer_s).expect("not 0"), 0, 0, &[1], 0)
                    .expect("a fragment"),
            ),
        }
        .seal(&system_key());
        let mut script = Script::receiver(Vec::new());
        script
            .datagram(0, PEER_ADDR, data(inactive, peer_s, 0, 0, &[1], 0))
            .datagram(
                1000,
                PEER_ADDR,
                data(other_namespace, peer_s, 0, 0, &[1], 0),
            )
            .datagram(2000, PEER_ADDR, sealed(PEER, from_peer, Body::Data(broken)))
            .datagram(
                3000,
                PEER_ADDR,
                raw(from_peer, 3, &hex::decode("a0").expect("hex")),
            )
            .datagram(4000, PEER_ADDR, session_zero)
            .datagram(
                5000,
                PEER_ADDR,
                data(from_peer, peer_s, 0, 0, &bytes(65_536), 0),
            )
            .datagram(
                6000,
                PEER_ADDR,
                data(from_peer, peer_s, 1, 0, &bytes(65_536), 0),
            )
            .datagram(7000, PEER_ADDR, wrong_tag)
            .datagram(8000, PEER_ADDR, other_system)
            .datagram(9000, PEER_ADDR, ack(PEER, from_peer, peer_s, 0, &[]));
        traces.push((
            "receiver-error-codes",
            "The receiver answers each error code: `not-here` for an endpoint it does not \
             host as active, `no-handler` for namespace 3, `malformed` for a fragment of the \
             wrong size, for message type 3 and for session 0, and `no-resources` when a second \
             65536-byte message would need more than 65536 bytes of buffer (PROD-10, PROD-33). \
             A bad tag, another system and an ack get no reply (PROD-11).",
            script,
        ));
    }
    {
        let (s1, s2) = (peer_s, peer_s + 1);
        let mut script = Script::receiver(Vec::new());
        script
            .datagram(0, PEER_ADDR, data(from_peer, s1, 0, 0, b"one", 0))
            .take(1000, from_peer, s1, 0)
            .datagram(2000, PEER_ADDR, data(from_peer, s2, 0, 0, b"two", 0))
            .datagram(3000, PEER_ADDR, data(from_peer, s1, 1, 1, b"old", 0))
            .take(4000, from_peer, s1, 1)
            .take(5000, from_peer, s2, 0);
        traces.push((
            "receiver-session-change",
            "Session 1 delivers message 0. A datagram of session 2 replaces the lane state, \
             with the session start flag (PROD-33 step 1). A later datagram of session 1 is \
             dropped with no ack, and a Take of session 1 is ignored (PROD-36).",
            script,
        ));
    }
    {
        let mut script = Script::receiver(Vec::new());
        script
            .datagram(0, PEER_ADDR, data(from_peer, peer_s, 0, 0, b"zero", 0))
            .datagram(
                1000,
                PEER_ADDR,
                data(from_peer, peer_s, 1, 0, &bytes(2_000), 0),
            )
            .datagram(2000, PEER_ADDR, data(from_peer, peer_s, 3, 3, b"three", 0))
            .take(3000, from_peer, peer_s, 0)
            .take(4000, from_peer, peer_s, 3);
        traces.push((
            "receiver-base-jump",
            "Message 0 is ready but not taken, and message 1 is partly held. A datagram with \
             base 3 deletes the slots below 3 and sets the session start flag (PROD-33 step \
             2); message 3 is ready. The late Take of message 0 is ignored (PROD-36).",
            script,
        ));
    }
    {
        let mut script = Script::receiver(Vec::new());
        for n in 0..9_u8 {
            let at_us = 1_000 * u64::from(n);
            let datagram = data(from_peer, peer_s, u64::from(n), 0, &[n], 0);
            script.datagram(at_us, PEER_ADDR, datagram);
        }
        script
            .take(20_000, from_peer, peer_s, 0)
            .take(21_000, from_peer, peer_s, 1);
        traces.push((
            "receiver-backpressure",
            "The product does not take message 0, so next stays 0 and messages 1 to 7 wait in \
             the window; message 8 is beyond it and only gets an ack (PROD-33 step 4, PROD-37). \
             Each Take gives the next complete message at once.",
            script,
        ));
    }
    {
        let mut script = Script::sender(vec![s]);
        for n in 0..9 {
            script.send(0, to_peer, &[n]);
        }
        script
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .datagram(5000, PEER_ADDR, ack(PEER, to_peer, s, 3, &[]))
            .datagram(6000, PEER_ADDR, ack(PEER, to_peer, s, 9, &[]));
        traces.push((
            "sender-window",
            "Nine messages wait for a lookup. Eight go out, the window limit (PROD-19), and \
             the ninth waits until an ack delivers three.",
            script,
        ));
    }
    {
        let mut script = Script::sender(vec![s]);
        script.queue_limit = 1;
        let reserved = LaneKey {
            namespace: Namespace::RESERVED,
            ..to_peer
        };
        script
            .send(0, reserved, b"zero")
            .send(1000, to_peer, &bytes(65_537))
            .send(2000, lane(LOCAL_2, REMOTE, 0), b"inactive")
            .send(3000, to_peer, b"queued")
            .send(4000, to_peer, b"full")
            .found(5000, REMOTE, PEER, PEER_ADDR)
            .send(6000, to_peer, b"after")
            .datagram(7000, PEER_ADDR, ack(PEER, to_peer, s, 2, &[]));
        traces.push((
            "sender-rejects",
            "Each reject reason of PROD-21, with a queue limit of 1: namespace 0, 65537 bytes, \
             a source endpoint that is not active, and a full queue while the lane waits for \
             its lookup. Every send takes the next handle, also a rejected one.",
            script,
        ));
    }
    {
        let from_local_2 = lane(LOCAL_2, REMOTE, 0);
        let mut script = Script::sender(vec![s, s + 1]);
        script.active.push(LOCAL_2);
        script
            .send(0, to_peer, b"a")
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .send(2000, from_local_2, b"b")
            .endpoint_state(3000, LOCAL, false)
            .send(4000, to_peer, b"c")
            .release(5000)
            .send(6000, from_local_2, b"d")
            .datagram(7000, PEER_ADDR, ack(PEER, from_local_2, s + 1, 1, &[]));
        traces.push((
            "sender-endpoint-moved-and-release",
            "The source endpoint of a lane becomes inactive: its message fails with \
             `endpoint-moved` (PROD-31), and a later send from it is rejected. Release fails \
             the other lane with `released`; after it, nothing is sent or accepted (PROD-05).",
            script,
        ));
    }
    {
        let request = LaneKey {
            namespace: Namespace::TEST,
            number: 7,
            ..from_peer
        };
        let reply = request.echo_reply().expect("lane 7 carries echo requests");
        let mut script = Script::receiver(vec![s]);
        script.handlers.clear();
        script
            .datagram(0, PEER_ADDR, data(request, peer_s, 0, 0, b"ping", 0))
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .datagram(2000, PEER_ADDR, ack(PEER, reply, s, 1, &[]))
            .datagram(
                3000,
                PEER_ADDR,
                data(reply.reverse(), peer_s + 1, 0, 0, b"pong", 0),
            );
        traces.push((
            "receiver-echo",
            "Namespace 1 with no handler: the echo takes the request on lane 7 at once and \
             sends the bytes back on lane 32775, after a lookup of the source endpoint (PROD-45). \
             A message on a reply lane (32768 or above) is taken and gets no echo.",
            script,
        ));
    }
    {
        let request = LaneKey {
            namespace: Namespace::TEST,
            number: 7,
            ..to_peer
        };
        let reply = request.echo_reply().expect("lane 7 carries echo requests");
        let mut script = Script::sender(vec![s]);
        script.handlers.push((LOCAL, Namespace::TEST));
        script
            .send(0, request, b"ping")
            .found(1000, REMOTE, PEER, PEER_ADDR)
            .datagram(2000, PEER_ADDR, ack(PEER, request, s, 1, &[]))
            .datagram(3000, PEER_ADDR, data(reply, peer_s, 0, 0, b"ping", 0))
            .take(4000, reply, peer_s, 0);
        traces.push((
            "sender-echo-test-tool",
            "A test tool registers its own namespace 1 handler (PROD-44, PROD-45). It sends an \
             echo request on lane 7, and the echo reply on lane 32775 comes out as Ready.",
            script,
        ));
    }

    vectors.extend(traces.into_iter().map(|(name, description, script)| {
        Case::Trace(Vector::new(
            format!("trace-{name}"),
            description,
            script.trace(),
        ))
    }));
    VectorFile::new(SET, vectors).render()
}
