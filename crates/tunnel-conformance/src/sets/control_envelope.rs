//! Set `control-envelope` (vectors/README.md section 3.5): the control
//! envelope, its tag and the message bodies (04 sections 2 to 4 and 7,
//! [CTL-04] to [CTL-21], [CTL-48]; cddl/control.cddl), and the route policy
//! (05 section 8.6, [ROUTE-77]).
//!
//! Append new vectors at the end, so that the earlier ones do not move.

use core::net::{Ipv4Addr, SocketAddrV4};
use core::num::NonZeroU16;

use serde::Serialize;
use tunnel_core::control::{
    AdoptAccept, AdoptKey, AdoptOffer, AdoptRequest, AdoptionState, BodyError, Cancel, Chunk,
    Commit, CommitAck, CreateSystem, CreateSystemReply, Header, IdentifyReply, Membership, Message,
    MessageType, OpenError, Query, ReadRequest, ReleaseRequest, ResolveEndpoint, RouteRequest,
    RunPreflight, SetActive, SetRoutePolicy, SetSystemConfig, StageAck, StatusAck, X25519Public,
    open, seal,
};
use tunnel_core::types::{
    BackupChange, Capabilities, Change, ClientId, ClockRole, ClockState, DeviceAddresses,
    DeviceCounters, DeviceId, DeviceInfo, Dscp, EndpointId, Epoch, ErrorBody, ErrorCode, FlowId,
    Interface, LatencyClass, LinkState, MediaTime, PacketTime, PolicyRules, QueryKind,
    Registration, RequestId, ResolveReply, RoleChanges, RouteOp, RouteOpKind, RoutePolicy,
    RouteRange, RxMore, RxStats, SampleRate, SenderId, SinkGrant, Stage, StageChanges, Status,
    SystemConfig, SystemId, SystemKey, TableVersion, TxnId, TxnReply, cbor,
};

use super::{DEVICE, MASTER, SYSTEM, Seeded, system_key};
use crate::format::{self, Hex, Of, Operation, Outcome, Rendered, Vector, VectorFile};

const SET: &str = "control-envelope";

/// A client that is not a device: a random client ID with the locally
/// administered bit set and the group bit clear ([CTL-12]).
const CLIENT: ClientId = ClientId::from_random([0xc0, 0x1d, 0xc0, 0xff, 0xee, 0x00, 0x00, 0x07]);

/// Device 3, for a datagram that names another device.
const OTHER_DEVICE: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x03]);

/// A source and a sink endpoint (UUID version 7).
const SOURCE: EndpointId = EndpointId([
    0x01, 0x92, 0xd4, 0xe0, 0x7b, 0x1a, 0x7c, 0x3e, 0x8f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
]);
const SINK: EndpointId = EndpointId([
    0x01, 0x92, 0xd4, 0xe0, 0x7b, 0x1a, 0x7c, 0x3e, 0x8f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
]);

/// The control addresses of the master and of device 2.
const MASTER_CONTROL: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5141);
const DEVICE_CONTROL: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 5141);

/// `seal`: envelope fields, type and body to a datagram.
#[derive(Clone, Serialize)]
struct Seal {
    system_key_hex: Option<Hex<[u8; 32]>>,
    system_id_hex: Option<Hex<[u8; 16]>>,
    sender_hex: Hex<[u8; 8]>,
    to_hex: Option<Hex<[u8; 8]>>,
    epoch: u32,
    request_id: u32,
    message_type: u16,
    body_hex: Hex,
}

/// The `seal` output. `tag_hex` is absent when there is no key.
#[derive(Serialize)]
struct Sealed {
    envelope_hex: Hex,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag_hex: Option<Hex>,
    datagram_hex: Hex,
}

impl Seal {
    /// A tagged datagram of the example system.
    fn tagged(
        sender: impl Into<SenderId>,
        to: Option<SenderId>,
        epoch: u32,
        request_id: u32,
        message: &Message,
    ) -> Self {
        Self {
            system_key_hex: Some(Hex(*system_key().as_bytes())),
            system_id_hex: Some(Hex(SYSTEM.0)),
            ..Self::pre_adoption(sender, to, request_id, message)
        }
        .with_epoch(epoch)
    }

    /// A pre-adoption datagram: null system, no tag, epoch 0 ([CTL-10]).
    fn pre_adoption(
        sender: impl Into<SenderId>,
        to: Option<SenderId>,
        request_id: u32,
        message: &Message,
    ) -> Self {
        Self {
            system_key_hex: None,
            system_id_hex: None,
            sender_hex: Hex(sender.into().0),
            to_hex: to.map(|to| Hex(to.0)),
            epoch: 0,
            request_id,
            message_type: message.message_type().code(),
            body_hex: Hex(message.encode_body()),
        }
    }

    const fn with_epoch(mut self, epoch: u32) -> Self {
        self.epoch = epoch;
        self
    }

    fn key(&self) -> Option<SystemKey> {
        self.system_key_hex
            .as_ref()
            .map(|key| SystemKey::from_bytes(key.0))
    }

    fn header(&self) -> Header {
        Header {
            system: self.system_id_hex.as_ref().map(|system| SystemId(system.0)),
            sender: SenderId(self.sender_hex.0),
            to: self.to_hex.as_ref().map(|to| SenderId(to.0)),
            epoch: Epoch(self.epoch),
            request: RequestId(self.request_id),
        }
    }

    fn datagram(&self) -> Vec<u8> {
        seal(
            &self.header(),
            self.message_type,
            &self.body_hex.0,
            self.key().as_ref(),
        )
        .expect("vector datagrams seal")
        .into_bytes()
    }

    /// The encoded envelope elements, for the negative vectors that the core
    /// does not seal.
    fn elements(&self) -> Vec<Vec<u8>> {
        let header = self.header();
        vec![
            cbor::encode(&0_u8),
            cbor::encode(&header.system),
            cbor::encode(&header.sender),
            cbor::encode(&header.to),
            cbor::encode(&header.epoch),
            cbor::encode(&header.request),
            cbor::encode(&self.message_type),
            self.body_hex.0.clone(),
        ]
    }
}

/// An envelope array of `elements`, then the tag over it when there is a
/// key ([CTL-13]).
fn assemble(elements: &[Vec<u8>], key: Option<&SystemKey>) -> Vec<u8> {
    let count = u8::try_from(elements.len()).expect("fewer than 24 elements");
    let mut datagram = [&[0x80 | count][..], &elements.concat()].concat();
    if let Some(key) = key {
        let tag = key.tag(&[&datagram]);
        datagram.extend_from_slice(&tag.0);
    }
    datagram
}

impl Operation for Seal {
    const OP: &'static str = "seal";
    type Output = Sealed;

    fn run(&self) -> Sealed {
        let sealed = seal(
            &self.header(),
            self.message_type,
            &self.body_hex.0,
            self.key().as_ref(),
        )
        .expect("vector datagrams seal");
        Sealed {
            envelope_hex: Hex::from(sealed.envelope()),
            tag_hex: sealed.tag().map(Hex::from),
            datagram_hex: Hex::from(sealed.as_bytes()),
        }
    }
}

/// `open`: [CTL-20] steps 1 to 6 and 9 to 11 at a receiver.
#[derive(Serialize)]
struct Open {
    system_key_hex: Option<Hex<[u8; 32]>>,
    system_id_hex: Option<Hex<[u8; 16]>>,
    own_id_hex: Hex<[u8; 8]>,
    datagram_hex: Hex,
}

impl Open {
    /// A receiver that is a member of the example system.
    fn at_member(own: impl Into<SenderId>, datagram: Vec<u8>) -> Self {
        Self {
            system_key_hex: Some(Hex(*system_key().as_bytes())),
            system_id_hex: Some(Hex(SYSTEM.0)),
            ..Self::at_unadopted(own, datagram)
        }
    }

    /// An unadopted receiver: no key and no system.
    fn at_unadopted(own: impl Into<SenderId>, datagram: Vec<u8>) -> Self {
        Self {
            system_key_hex: None,
            system_id_hex: None,
            own_id_hex: Hex(own.into().0),
            datagram_hex: Hex(datagram),
        }
    }
}

/// The `open` output: the `seal` inputs without the key.
#[derive(Serialize)]
struct Opened {
    system_id_hex: Option<Hex<[u8; 16]>>,
    sender_hex: Hex<[u8; 8]>,
    to_hex: Option<Hex<[u8; 8]>>,
    epoch: u32,
    request_id: u32,
    message_type: u16,
    body_hex: Hex,
}

impl Operation for Open {
    const OP: &'static str = "open";
    type Output = Outcome<Opened>;

    fn run(&self) -> Outcome<Opened> {
        let key = self
            .system_key_hex
            .as_ref()
            .map(|key| SystemKey::from_bytes(key.0));
        let membership = match (&key, &self.system_id_hex) {
            (Some(key), Some(system)) => Membership::Member {
                system: SystemId(system.0),
                key,
            },
            _ => Membership::Unadopted,
        };
        open(
            &self.datagram_hex.0,
            SenderId(self.own_id_hex.0),
            membership,
        )
        .map_err(OpenError::vector_code)
        .and_then(|opened| {
            opened.message().map_err(BodyError::vector_code)?;
            let header = opened.header;
            Ok(Opened {
                system_id_hex: header.system.map(|system| Hex(system.0)),
                sender_hex: Hex(header.sender.0),
                to_hex: header.to.map(|to| Hex(to.0)),
                epoch: header.epoch.0,
                request_id: header.request.0,
                message_type: opened.message_type,
                body_hex: Hex::from(opened.body()),
            })
        })
        .into()
    }
}

/// How a receiver of a `seal` vector opens it: as a member or unadopted.
type Receiver = fn(SenderId, Vec<u8>) -> Open;

/// `roundtrip`: decode a body and encode it again, deterministically.
#[derive(Serialize)]
struct Roundtrip {
    message_type: u16,
    body_hex: Hex,
    body_edn: String,
}

impl Roundtrip {
    fn new(message_type: u16, body: Vec<u8>) -> Self {
        Self {
            message_type,
            body_edn: format::diagnostic(&body)
                .unwrap_or_else(|| panic!("body {} is not one CBOR item", hex::encode(&body))),
            body_hex: Hex(body),
        }
    }
}

/// The `roundtrip` output.
#[derive(Serialize)]
struct Body {
    body_hex: Hex,
}

impl Operation for Roundtrip {
    const OP: &'static str = "roundtrip";
    type Output = Outcome<Body>;

    fn run(&self) -> Outcome<Body> {
        Message::decode(self.message_type, &self.body_hex.0)
            .map(|message| Body {
                body_hex: Hex(message.encode_body()),
            })
            .map_err(BodyError::vector_code)
            .into()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    Seal(Of<Seal>),
    Open(Of<Open>),
    Roundtrip(Of<Roundtrip>),
}

fn info() -> DeviceInfo {
    DeviceInfo {
        name: "Stage box 2".into(),
        model: "Qubit 2".into(),
        firmware: "0.1.0".into(),
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        latency_class: LatencyClass::Hardware,
        master_capable: true,
        sample_rates: SampleRate::ALL.to_vec(),
        packet_times: PacketTime::ALL.to_vec(),
        max_tx_flows: 32,
        max_rx_flows: 32,
        ab: true,
        max_unicast_destinations: 8,
        protected_receive: false,
        protected_send: false,
    }
}

/// The Register body of device 2: an A/B hardware device.
fn registration() -> Registration {
    Registration {
        info: info(),
        capabilities: capabilities(),
        addresses: DeviceAddresses {
            a: Interface {
                address: Ipv4Addr::new(192, 168, 1, 20),
                prefix: 24,
            },
            b: Some(Interface {
                address: Ipv4Addr::new(192, 168, 2, 20),
                prefix: 24,
            }),
            control_port: 5141,
            media_port: 5140,
            product_port: 5142,
        },
        config_version: 3,
        endpoint_count: 2,
        table_version: TableVersion {
            epoch: Epoch(7),
            txn: TxnId(12),
        },
    }
}

fn flow(id: u32) -> FlowId {
    FlowId::new(id).expect("vector flow IDs are not 0")
}

/// One valid body of every message type of cddl/control.cddl except those
/// of protected flows (73, 74, 92 and 93), and a second one where a type
/// has optional keys or nulls worth a vector.
fn messages() -> Vec<(&'static str, &'static str, Message)> {
    let mut random = Seeded::new(0x636f_6e74_726f_6c01);
    let table_version = TableVersion {
        epoch: Epoch(7),
        txn: TxnId(12),
    };
    let stage_changes = cbor::encode(&StageChanges(vec![
        Change::SetActive(SINK, true),
        Change::SetClockRole(ClockRole {
            priority1: ClockRole::PRIORITY1_BACKUP,
            priority2: ClockRole::PRIORITY2_DEFAULT,
        }),
    ]));
    let route = |kind, sink_first| RouteOp {
        kind,
        range: RouteRange {
            source: SOURCE,
            source_first: 0,
            sink: SINK,
            sink_first,
            count: NonZeroU16::new(2).expect("2 is not 0"),
        },
    };
    let transparent = SystemConfig {
        transparent_clocks: true,
        ..SystemConfig::defaults(SampleRate::Hz96000)
    };
    vec![
        ("ack", "Ack: the empty body {}.", Message::Ack),
        (
            "error-not-master",
            "Error NOT_MASTER with a detail and the master's control address (key 3).",
            Message::Error(ErrorBody {
                detail: Some("not master".into()),
                ..ErrorBody::not_master(Some(MASTER_CONTROL))
            }),
        ),
        (
            "error-every-key",
            "Error STALE_EPOCH with every key: detail, device, master address and E_acc.",
            Message::Error(ErrorBody {
                detail: Some("epoch 6 is below 7".into()),
                device: Some(DEVICE),
                master: Some(MASTER_CONTROL),
                ..ErrorBody::stale_epoch(Epoch(7))
            }),
        ),
        (
            "chunk",
            "Chunk: the second chunk of a 1040-byte value, 16 data bytes.",
            Message::Chunk(Chunk {
                snapshot: 3,
                total: 1_040,
                offset: 1_024,
                data: random.bytes(16),
            }),
        ),
        (
            "identify",
            "Identify: the empty body {}.",
            Message::Identify,
        ),
        (
            "identify-reply-unadopted",
            "IdentifyReply of an unadopted device: no key 3.",
            Message::IdentifyReply(IdentifyReply {
                info: info(),
                capabilities: capabilities(),
                state: AdoptionState::Unadopted,
                system: None,
            }),
        ),
        (
            "identify-reply-adopted",
            "IdentifyReply of an adopted device, with its system ID (key 3).",
            Message::IdentifyReply(IdentifyReply {
                info: info(),
                capabilities: capabilities(),
                state: AdoptionState::Adopted,
                system: Some(SYSTEM),
            }),
        ),
        (
            "create-system",
            "CreateSystem at 96 kHz with PTP domain 84.",
            Message::CreateSystem(CreateSystem {
                sample_rate: SampleRate::Hz96000,
                ptp_domain: Some(84),
            }),
        ),
        (
            "create-system-default-domain",
            "CreateSystem at 48 kHz with no key 1: the default PTP domain.",
            Message::CreateSystem(CreateSystem {
                sample_rate: SampleRate::Hz48000,
                ptp_domain: None,
            }),
        ),
        (
            "create-system-reply",
            "CreateSystemReply with the new system ID.",
            Message::CreateSystemReply(CreateSystemReply { system: SYSTEM }),
        ),
        (
            "adopt-request",
            "AdoptRequest for device 2 at its control address.",
            Message::AdoptRequest(AdoptRequest {
                device: DEVICE,
                address: DEVICE_CONTROL,
            }),
        ),
        (
            "adopt-offer",
            "AdoptOffer with the system ID and the master's X25519 public key (RFC 7748 \
             section 6.1, Alice).",
            Message::AdoptOffer(AdoptOffer {
                system: SYSTEM,
                public: X25519Public(hex_array(
                    "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a",
                )),
            }),
        ),
        (
            "adopt-accept",
            "AdoptAccept with the device's X25519 public key (RFC 7748 section 6.1, Bob).",
            Message::AdoptAccept(AdoptAccept {
                public: X25519Public(hex_array(
                    "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f",
                )),
            }),
        ),
        (
            "adopt-key",
            "AdoptKey with 64 bytes of ciphertext and tag (seeded).",
            Message::AdoptKey(AdoptKey {
                sealed: random.bytes(64),
            }),
        ),
        (
            "adopt-done",
            "AdoptDone: the empty body {}.",
            Message::AdoptDone,
        ),
        (
            "release-request",
            "ReleaseRequest for device 2.",
            Message::ReleaseRequest(ReleaseRequest { device: DEVICE }),
        ),
        ("release", "Release: the empty body {}.", Message::Release),
        (
            "register",
            "Register of an A/B hardware device with two interfaces.",
            Message::Register(registration()),
        ),
        (
            "read-endpoints",
            "ReadEndpoints, the first read: offset 0, no snapshot.",
            Message::ReadEndpoints(ReadRequest {
                offset: 0,
                snapshot: None,
            }),
        ),
        (
            "status",
            "Status with two RX flows (one with rx-more, one with a null margin), both links \
             and the device counters.",
            Message::Status(Status {
                config_version: 3,
                table_version,
                clock_state: ClockState::Locked,
                offset_ns: -42,
                rx_stats: vec![
                    RxStats {
                        flow: flow(7),
                        received: 1_000_000,
                        late: 2,
                        lost: 1,
                        duplicate: 999_990,
                        margin_us: Some(85),
                        more: Some(RxMore {
                            copies_a: Some(1_000_000),
                            copies_b: Some(999_993),
                            dscp: Dscp::new(34),
                        }),
                    },
                    RxStats {
                        flow: flow(8),
                        received: 0,
                        late: 0,
                        lost: 0,
                        duplicate: 0,
                        margin_us: None,
                        more: None,
                    },
                ],
                links: LinkState {
                    a: true,
                    b: Some(false),
                },
                counters: Some(DeviceCounters {
                    invalid: 1,
                    unknown_flow: 2,
                    wrong_generation: 3,
                    path_mismatch: 4,
                }),
                protection: Vec::new(),
            }),
        ),
        (
            "status-ack",
            "StatusAck: registered.",
            Message::StatusAck(StatusAck { registered: true }),
        ),
        (
            "stage",
            "Stage with one chunk: an encoded stage-changes with a set-active and a \
             set-clock-role change.",
            Message::Stage(Stage {
                txn: TxnId(12),
                total: u32::try_from(stage_changes.len()).expect("a short value"),
                offset: 0,
                data: stage_changes.clone(),
            }),
        ),
        (
            "stage-ack",
            "StageAck: the whole value is staged.",
            Message::StageAck(StageAck {
                txn: TxnId(12),
                next: u32::try_from(stage_changes.len()).expect("a short value"),
            }),
        ),
        (
            "commit",
            "Commit at T = 171840000048000, a multiple of 24 (TIME-04).",
            Message::Commit(Commit {
                txn: TxnId(12),
                at: MediaTime(171_840_000_048_000),
            }),
        ),
        (
            "commit-ack",
            "CommitAck, late.",
            Message::CommitAck(CommitAck {
                txn: TxnId(12),
                late: true,
            }),
        ),
        (
            "cancel",
            "Cancel of transaction 12.",
            Message::Cancel(Cancel { txn: TxnId(12) }),
        ),
        (
            "read-table",
            "ReadTable, a later read: offset 1024 and the snapshot of the first chunk.",
            Message::ReadTable(ReadRequest {
                offset: 1_024,
                snapshot: Some(9),
            }),
        ),
        (
            "route-request",
            "RouteRequest with an add and a remove of two channels each.",
            Message::RouteRequest(RouteRequest {
                ops: vec![route(RouteOpKind::Add, 0), route(RouteOpKind::Remove, 2)],
            }),
        ),
        (
            "txn-reply",
            "TxnReply with a commit time and a latency budget (key 2).",
            Message::TxnReply(TxnReply {
                txn: TxnId(12),
                at: MediaTime(171_840_000_048_000),
                budget: Some(20),
            }),
        ),
        (
            "txn-reply-no-change",
            "TxnReply {0: 0, 1: 0}: the request needed no change (ROUTE-35).",
            Message::TxnReply(TxnReply::NO_CHANGE),
        ),
        (
            "set-active",
            "SetActive: make device 2 the active host of the sink endpoint.",
            Message::SetActive(SetActive {
                endpoint: SINK,
                device: DEVICE,
            }),
        ),
        (
            "set-roles",
            "SetRoles with every key: hand over to device 2, name device 1 backup, set a \
             priority2.",
            Message::SetRoles(RoleChanges {
                master: Some(DEVICE),
                backup: Some(BackupChange::Name(MASTER)),
                priority2: Some(vec![(DEVICE, 100)]),
            }),
        ),
        (
            "set-roles-clear-backup",
            "SetRoles with key 1 null: no backup.",
            Message::SetRoles(RoleChanges {
                backup: Some(BackupChange::Clear),
                ..RoleChanges::default()
            }),
        ),
        (
            "set-system-config",
            "SetSystemConfig with the 96 kHz defaults and transparent clocks (key 7 true).",
            Message::SetSystemConfig(SetSystemConfig {
                config: transparent,
            }),
        ),
        (
            "query",
            "Query of telemetry for device 2.",
            Message::Query(Query {
                offset: 0,
                snapshot: None,
                kind: QueryKind::Telemetry,
                device: Some(DEVICE),
            }),
        ),
        (
            "resolve-endpoint",
            "ResolveEndpoint for the sink endpoint.",
            Message::ResolveEndpoint(ResolveEndpoint { endpoint: SINK }),
        ),
        (
            "resolve-reply",
            "ResolveReply with the product channel addresses of both paths.",
            Message::ResolveReply(ResolveReply {
                endpoint: SINK,
                host: DEVICE,
                a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 5142),
                b: Some(SocketAddrV4::new(Ipv4Addr::new(192, 168, 2, 20), 5142)),
            }),
        ),
        (
            "run-preflight",
            "RunPreflight with no key 0: every online device.",
            Message::RunPreflight(RunPreflight { devices: None }),
        ),
        (
            "run-preflight-devices",
            "RunPreflight for device 2 only.",
            Message::RunPreflight(RunPreflight {
                devices: Some(vec![DEVICE]),
            }),
        ),
    ]
}

fn hex_array<const N: usize>(text: &str) -> [u8; N] {
    hex::decode(text)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .expect("a hex literal of the right length")
}

/// Hex with spaces, for the hand-written bodies.
fn bytes(text: &str) -> Vec<u8> {
    hex::decode(text.replace(' ', "")).expect("a hex literal")
}

/// The bodies that the `roundtrip` op must decode and encode again, or
/// reject (vectors/README.md section 3.5).
fn special_bodies() -> Vec<(&'static str, &'static str, MessageType, Vec<u8>)> {
    // The SetSystemConfig body with the 96 kHz defaults: {0: {0: 16, 1: 144,
    // 2: [h'ef540000', 16], 3: 46, 4: 34, 5: 0, 6: 1}}. Byte 2 is the
    // head of the inner map of 7 keys.
    let config = Message::SetSystemConfig(SetSystemConfig {
        config: SystemConfig::defaults(SampleRate::Hz96000),
    })
    .encode_body();
    assert_eq!(config[2], 0xa7, "the inner system-config map has 7 keys");
    let with_key = |key_and_value: &str| {
        let mut body = config.clone();
        body[2] = 0xa8;
        body.extend(bytes(key_and_value));
        body
    };
    let dscp_64 = {
        let mut body = config.clone();
        let at = body
            .windows(3)
            .position(|window| window == [0x03, 0x18, 0x2e])
            .expect("key 3 holds DSCP 46");
        body[at + 2] = 0x40;
        body
    };
    vec![
        (
            "unknown-key",
            "StatusAck with an unknown key 99. Receivers ignore it (CTL-21), so the result has \
             no key 99.",
            MessageType::StatusAck,
            bytes("a2 00 f5 18 63 00"),
        ),
        (
            "unknown-key-nested",
            "SetSystemConfig whose system-config has an unknown key 24. Unknown keys are \
             ignored in nested maps too (CTL-21).",
            MessageType::SetSystemConfig,
            with_key("18 18 61 78"),
        ),
        (
            "system-config-key-7-false",
            "SetSystemConfig with system-config key 7 = false. Senders omit the key when it is \
             false, so the result has no key 7.",
            MessageType::SetSystemConfig,
            with_key("07 f4"),
        ),
        (
            "error-unlisted-code",
            "Error with code 99, which 04 section 8 does not list. It decodes and encodes \
             unchanged; the requester reads it as INTERNAL (CTL-48).",
            MessageType::Error,
            bytes("a2 00 18 63 01 65 6c61746572"),
        ),
        (
            "unknown-query-kind",
            "Query with query-kind 9, an unknown enum value (CTL-20 step 11).",
            MessageType::Query,
            bytes("a2 00 00 02 09"),
        ),
        (
            "unknown-sample-rate",
            "CreateSystem with sample rate 44100. sample-rate is an enum, so this is an unknown \
             enum value (README, Conventions).",
            MessageType::CreateSystem,
            bytes("a1 00 19 ac44"),
        ),
        (
            "unknown-adoption-state",
            "IdentifyReply with adoption-state 7, an unknown enum value.",
            MessageType::IdentifyReply,
            [
                bytes("a3 00"),
                cbor::encode(&info()),
                bytes("01"),
                cbor::encode(&capabilities()),
                bytes("02 07"),
            ]
            .concat(),
        ),
        (
            "commit-not-multiple-of-24",
            "Commit with T = 25, not a multiple of 24 (TIME-04): the body breaks the schema.",
            MessageType::Commit,
            bytes("a2 00 0c 01 18 19"),
        ),
        (
            "missing-key",
            "Cancel with no key 0.",
            MessageType::Cancel,
            bytes("a0"),
        ),
        (
            "wrong-value-type",
            "Cancel whose key 0 holds a text string, not a txn-id.",
            MessageType::Cancel,
            bytes("a1 00 61 78"),
        ),
        (
            "not-a-map",
            "Ack whose body is an empty array, not a map.",
            MessageType::Ack,
            bytes("80"),
        ),
        (
            "long-form-integer",
            "StageAck with txn 12 in a 2-byte head (18 0c): not deterministic CBOR.",
            MessageType::StageAck,
            bytes("a2 00 18 0c 01 18 1e"),
        ),
        (
            "keys-out-of-order",
            "StageAck with key 1 before key 0: not deterministic CBOR.",
            MessageType::StageAck,
            bytes("a2 01 18 1e 00 0c"),
        ),
        (
            "duplicate-key",
            "Cancel with key 0 twice.",
            MessageType::Cancel,
            bytes("a2 00 0c 00 0c"),
        ),
        (
            "indefinite-length",
            "Cancel as an indefinite-length map: never deterministic.",
            MessageType::Cancel,
            bytes("bf 00 0c ff"),
        ),
        (
            "dscp-out-of-range",
            "SetSystemConfig with a PTP DSCP of 64, outside 0..63: a schema fault, not an \
             unknown enum value (README, Conventions).",
            MessageType::SetSystemConfig,
            dscp_64,
        ),
        (
            "detail-too-long",
            "Error with a 129-byte detail, above the 128-byte limit.",
            MessageType::Error,
            [bytes("a2 00 18 1b 01 78 81"), vec![b'x'; 129]].concat(),
        ),
        (
            "adopt-key-too-short",
            "AdoptKey with 16 bytes: below the 17-byte minimum of a ciphertext and its tag.",
            MessageType::AdoptKey,
            [bytes("a1 00 50"), vec![0xaa; 16]].concat(),
        ),
    ]
}

/// The `control-envelope` file.
pub(crate) fn generate() -> Rendered {
    let master = SenderId::from(MASTER);
    let device = SenderId::from(DEVICE);
    let client = SenderId::from(CLIENT);
    let cancel = Message::Cancel(Cancel { txn: TxnId(3) });
    let query = |kind| {
        Message::Query(Query {
            offset: 0,
            snapshot: None,
            kind,
            device: None,
        })
    };

    // A Cancel padded with an unknown key 99 to a given datagram size: 1400
    // bytes is the largest datagram, 1401 bytes is one too many (CTL-04).
    let padded = |len: usize| {
        let mut body = bytes("a2 00 03 18 63");
        body.extend(zeros_bstr(len));
        Seal {
            body_hex: Hex(body),
            ..Seal::tagged(master, Some(device), 7, 0x0102_0304, &cancel)
        }
    };
    let sized = |total: usize| {
        (0..total)
            .map(padded)
            .find(|seal| assemble(&seal.elements(), seal.key().as_ref()).len() == total)
            .expect("a pad length gives this datagram size")
    };

    let register = Seal::tagged(device, None, 7, 41, &Message::Register(registration()));

    // (name, description, seal, receiver).
    let member: Receiver = Open::at_member;
    let unadopted: Receiver = Open::at_unadopted;
    let seals = [
        (
            "tagged-cancel",
            "The master (device 1) sends Cancel {0: 3} to device 2 in epoch 7 with request ID \
             0x01020304, tagged with the system key 00..1f.",
            Seal::tagged(master, Some(device), 7, 0x0102_0304, &cancel),
            device,
            member,
        ),
        (
            "pre-adoption-identify",
            "A client sends Identify with a null system ID, a null `to` and no tag (CTL-16).",
            Seal::pre_adoption(client, None, 1, &Message::Identify),
            device,
            unadopted,
        ),
        (
            "client-query",
            "A client (a random client ID, CTL-12) sends a tagged Query of the devices to the \
             master, with the epoch of its last response.",
            Seal::tagged(
                client,
                Some(master),
                7,
                0xffff_ffff,
                &query(QueryKind::Devices),
            ),
            master,
            member,
        ),
        (
            "register-null-to",
            "Device 2 sends a tagged Register with a null `to` to a configured master address \
             whose device ID it does not know (CTL-09).",
            register.clone(),
            master,
            member,
        ),
        (
            "adopt-done",
            "Device 2 answers AdoptKey with AdoptDone: a response with the new system ID and a \
             tag, epoch 0 (CTL-17).",
            Seal::tagged(device, Some(master), 0, 0x8000_0001, &Message::AdoptDone),
            master,
            member,
        ),
        (
            "pre-adoption-error",
            "Device 2, adopted, answers a client's CreateSystem with Error ADOPTED: a null \
             system ID and no tag (CTL-16, CTL-17).",
            Seal::pre_adoption(
                device,
                Some(client),
                2,
                &Message::Error(ErrorCode::Adopted.into()),
            ),
            client,
            unadopted,
        ),
        (
            "largest-datagram",
            "A Cancel padded with an unknown key 99 (CTL-21) to exactly 1400 bytes, the \
             largest datagram (CTL-04).",
            sized(1_400),
            device,
            member,
        ),
    ];

    let mut vectors: Vec<Case> = seals
        .iter()
        .map(|(name, description, seal, ..)| {
            Case::Seal(Vector::new(
                format!("seal-{name}"),
                *description,
                seal.clone(),
            ))
        })
        .collect();
    vectors.extend(
        seals
            .iter()
            .map(|(name, description, seal, own, receiver)| {
                Case::Open(Vector::new(
                    format!("open-{name}"),
                    *description,
                    receiver(*own, seal.datagram()),
                ))
            }),
    );

    let tagged_cancel = Seal::tagged(master, Some(device), 7, 0x0102_0304, &cancel);
    let identify = Seal::pre_adoption(client, None, 1, &Message::Identify);
    let key = system_key();
    let other_key = SystemKey::from_bytes([0x5a; 32]);
    let replace = |seal: &Seal, index: usize, element: &str| {
        let mut elements = seal.elements();
        elements[index] = bytes(element);
        elements
    };
    let changed = |mut datagram: Vec<u8>, change: &dyn Fn(&mut Vec<u8>)| {
        change(&mut datagram);
        datagram
    };
    // The first byte of the request ID value: after the array head, elements
    // 0 to 4 and the head of element 5.
    let request_byte = 1
        + tagged_cancel.elements()[..5]
            .iter()
            .map(Vec::len)
            .sum::<usize>()
        + 1;
    let opens = [
        (
            "open-pre-adoption-at-member",
            "An adopted device accepts a pre-adoption Identify (null system ID, no tag).",
            Open::at_member(device, identify.datagram()),
        ),
        (
            "open-too-long",
            "A valid Cancel padded to 1401 bytes: more than 1400 (CTL-04).",
            Open::at_member(device, assemble(&sized(1_401).elements(), Some(&key))),
        ),
        (
            "open-map-envelope",
            "One CBOR map {0: 0}, not an array of 8 elements (CTL-20 step 2).",
            Open::at_member(device, bytes("a1 00 00")),
        ),
        (
            "open-seven-elements",
            "The pre-adoption Identify without its body: an array of 7 elements (CTL-20 \
             step 2).",
            Open::at_unadopted(device, assemble(&identify.elements()[..7], None)),
        ),
        (
            "open-epoch-is-text",
            "The pre-adoption Identify with an empty text string as the epoch (CTL-20 step 2).",
            Open::at_unadopted(device, assemble(&replace(&identify, 4, "60"), None)),
        ),
        (
            "open-truncated",
            "The pre-adoption Identify without its last byte: the envelope ends inside \
             element 7 (CTL-20 step 2).",
            Open::at_unadopted(
                device,
                changed(identify.datagram(), &|datagram| {
                    datagram.pop();
                }),
            ),
        ),
        (
            "open-envelope-not-deterministic",
            "The pre-adoption Identify with epoch 0 in a 2-byte head (18 00): the envelope is \
             not deterministic (CTL-20 step 10).",
            Open::at_unadopted(device, assemble(&replace(&identify, 4, "18 00"), None)),
        ),
        (
            "open-body-breaks-schema",
            "A tagged Cancel whose body is {}: key 0 is missing (CTL-20 step 10).",
            Open::at_member(device, {
                let mut elements = tagged_cancel.elements();
                elements[7] = bytes("a0");
                assemble(&elements, Some(&key))
            }),
        ),
        (
            "open-version-1",
            "The pre-adoption Identify with envelope version 1 (CTL-08). The receiver answers \
             UNSUPPORTED_VERSION.",
            Open::at_unadopted(device, assemble(&replace(&identify, 0, "01"), None)),
        ),
        (
            "open-tag-15-bytes",
            "The tagged Cancel without the last tag byte (CTL-07).",
            Open::at_member(
                device,
                changed(tagged_cancel.datagram(), &|datagram| {
                    datagram.pop();
                }),
            ),
        ),
        (
            "open-null-system-with-trailing-bytes",
            "The pre-adoption Identify followed by 16 bytes: a null system has no tag (CTL-07).",
            Open::at_unadopted(
                device,
                changed(identify.datagram(), &|datagram| {
                    datagram.extend([0; 16]);
                }),
            ),
        ),
        (
            "open-null-system-register",
            "Register with a null system ID: not a pre-adoption type (CTL-16).",
            Open::at_member(
                master,
                Seal {
                    system_key_hex: None,
                    system_id_hex: None,
                    ..register.clone()
                }
                .datagram(),
            ),
        ),
        (
            "open-other-system",
            "A Cancel of another system ID, tagged with the receiver's key (CTL-15).",
            Open::at_member(device, {
                let mut elements = tagged_cancel.elements();
                elements[1] = cbor::encode(&SystemId([0x11; 16]));
                assemble(&elements, Some(&key))
            }),
        ),
        (
            "open-system-at-unadopted",
            "The tagged Cancel at an unadopted device: it drops every datagram with a system \
             ID (CTL-15).",
            Open::at_unadopted(device, tagged_cancel.datagram()),
        ),
        (
            "open-tag-changed",
            "The tagged Cancel with the last tag byte changed (CTL-15).",
            Open::at_member(
                device,
                changed(tagged_cancel.datagram(), &|datagram| {
                    if let Some(last) = datagram.last_mut() {
                        *last ^= 0x01;
                    }
                }),
            ),
        ),
        (
            "open-envelope-changed",
            "The tagged Cancel with the request ID changed after the tag was computed \
             (CTL-14, CTL-15).",
            Open::at_member(
                device,
                changed(tagged_cancel.datagram(), &|datagram| {
                    datagram[request_byte] ^= 0x01;
                }),
            ),
        ),
        (
            "open-other-key",
            "The Cancel tagged with another system key (CTL-15).",
            Open::at_member(
                device,
                assemble(&tagged_cancel.elements(), Some(&other_key)),
            ),
        ),
        (
            "open-master-command-to-other-device",
            "The master's Cancel to device 2 at device 3 (CTL-09).",
            Open::at_member(OTHER_DEVICE, tagged_cancel.datagram()),
        ),
        (
            "open-master-command-null-to",
            "A Cancel (a master command) with a null `to` (CTL-09).",
            Open::at_member(
                device,
                Seal::tagged(master, None, 7, 0x0102_0304, &cancel).datagram(),
            ),
        ),
        (
            "open-response-null-to",
            "A StageAck response with a null `to`: a response names the requester (CTL-09).",
            Open::at_member(
                master,
                Seal::tagged(
                    device,
                    None,
                    7,
                    0x0102_0304,
                    &Message::StageAck(StageAck {
                        txn: TxnId(3),
                        next: 2,
                    }),
                )
                .datagram(),
            ),
        ),
        (
            "open-request-to-other-device",
            "Register addressed to device 3, received by the master (CTL-09).",
            Open::at_member(master, {
                let mut elements = register.elements();
                elements[3] = cbor::encode(&SenderId::from(OTHER_DEVICE));
                assemble(&elements, Some(&key))
            }),
        ),
        (
            "open-unknown-type",
            "A tagged datagram of the reserved type 5 with body {} (CTL-20 step 9, CTL-36).",
            Open::at_member(
                device,
                assemble(&replace(&tagged_cancel, 6, "05"), Some(&key)),
            ),
        ),
        (
            "open-unknown-enum",
            "A client's tagged Query with query-kind 9 (CTL-20 step 11).",
            Open::at_member(master, {
                let mut elements =
                    Seal::tagged(client, Some(master), 7, 5, &query(QueryKind::System)).elements();
                elements[7] = bytes("a2 00 00 02 09");
                assemble(&elements, Some(&key))
            }),
        ),
    ];
    vectors.extend(
        opens
            .into_iter()
            .map(|(name, description, open)| Case::Open(Vector::new(name, description, open))),
    );

    vectors.extend(messages().into_iter().map(|(name, description, message)| {
        Case::Roundtrip(Vector::new(
            format!("roundtrip-{name}"),
            description,
            Roundtrip::new(message.message_type().code(), message.encode_body()),
        ))
    }));
    vectors.extend(
        special_bodies()
            .into_iter()
            .map(|(name, description, message_type, body)| {
                Case::Roundtrip(Vector::new(
                    format!("roundtrip-{name}"),
                    description,
                    Roundtrip::new(message_type.code(), body),
                ))
            }),
    );
    let unknown_types = [
        ("roundtrip-type-0", "Type 0 is reserved (04 section 7).", 0),
        (
            "roundtrip-type-5",
            "Type 5 is in the reserved range 4 to 15.",
            5,
        ),
        ("roundtrip-type-105", "Type 105 is above the registry.", 105),
    ];
    vectors.extend(unknown_types.into_iter().map(|(name, description, code)| {
        Case::Roundtrip(Vector::new(
            name,
            format!("{description} The type is unknown (CTL-20 step 9)."),
            Roundtrip::new(code, bytes("a0")),
        ))
    }));
    vectors.extend(route_policy_bodies().into_iter().map(
        |(name, description, message_type, body)| {
            Case::Roundtrip(Vector::new(
                format!("roundtrip-{name}"),
                description,
                Roundtrip::new(message_type.code(), body),
            ))
        },
    ));

    VectorFile::new(SET, vectors).render()
}

/// The route policy bodies (05 section 8.6): `SetRoutePolicy` with a policy,
/// with no rules and with null, the bodies that break [ROUTE-77], Query
/// kind route-policy and Error `DENIED`.
fn route_policy_bodies() -> Vec<(&'static str, &'static str, MessageType, Vec<u8>)> {
    let set = |policy| Message::SetRoutePolicy(SetRoutePolicy { policy }).encode_body();
    let rules = PolicyRules::from_iter([
        (SOURCE, SinkGrant::Endpoint(SINK)),
        (SOURCE, SinkGrant::Device(DEVICE)),
        (SINK, SinkGrant::Device(MASTER)),
    ]);
    let source = format!("50 {}", hex::encode(SOURCE.0));
    let sink = format!("50 {}", hex::encode(SINK.0));
    let device = format!("48 {}", hex::encode(DEVICE.0));
    let query = Message::Query(Query {
        offset: 0,
        snapshot: None,
        kind: QueryKind::RoutePolicy,
        device: None,
    });
    vec![
        (
            "set-route-policy",
            "SetRoutePolicy with two rules in source order: the source may reach the sink \
             endpoint and the sinks of device 2; the second endpoint may reach the sinks of \
             device 1 (ROUTE-76).",
            MessageType::SetRoutePolicy,
            set(RoutePolicy::Rules(rules)),
        ),
        (
            "set-route-policy-no-rules",
            "SetRoutePolicy with an empty policy: every route is refused (ROUTE-76).",
            MessageType::SetRoutePolicy,
            set(RoutePolicy::Rules(PolicyRules::new())),
        ),
        (
            "set-route-policy-null",
            "SetRoutePolicy with null: the system has no route policy, and every route is \
             allowed (ROUTE-75).",
            MessageType::SetRoutePolicy,
            set(RoutePolicy::Open),
        ),
        (
            "route-policy-rules-out-of-order",
            "SetRoutePolicy whose rules are not in ascending source order: the body breaks the \
             schema (ROUTE-77).",
            MessageType::SetRoutePolicy,
            bytes(&format!(
                "a1 00 82 a2 00 {sink} 02 81 {device} a2 00 {source} 02 81 {device}"
            )),
        ),
        (
            "route-policy-duplicate-grant",
            "SetRoutePolicy whose rule lists one sink endpoint twice (ROUTE-77).",
            MessageType::SetRoutePolicy,
            bytes(&format!("a1 00 81 a2 00 {source} 01 82 {sink} {sink}")),
        ),
        (
            "route-policy-rule-without-grant",
            "SetRoutePolicy with a rule that has neither key 1 nor key 2 (ROUTE-77).",
            MessageType::SetRoutePolicy,
            bytes(&format!("a1 00 81 a1 00 {source}")),
        ),
        (
            "query-route-policy",
            "Query of the route policy, kind 7 (ROUTE-69).",
            MessageType::Query,
            query.encode_body(),
        ),
        (
            "error-denied",
            "Error DENIED, code 28: the route policy refuses a route (ROUTE-79).",
            MessageType::Error,
            Message::Error(ErrorBody::from(ErrorCode::Denied)).encode_body(),
        ),
    ]
}

/// A CBOR byte string of `len` zero bytes, for padding.
fn zeros_bstr(len: usize) -> Vec<u8> {
    let head = match (u8::try_from(len), u16::try_from(len)) {
        (Ok(short @ 0..24), _) => vec![0x40 | short],
        (Ok(byte), _) => vec![0x58, byte],
        (_, Ok(two)) => [&[0x59][..], &two.to_be_bytes()].concat(),
        _ => panic!("padding is shorter than 65536 bytes"),
    };
    [head, vec![0; len]].concat()
}
