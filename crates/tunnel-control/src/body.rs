//! Message bodies of `cddl/control.cddl` and the typed [`Message`].
//!
//! The bodies that the routing state machines also give or take are records
//! of `tunnel_types`: Error is [`ErrorBody`], Register is [`Registration`],
//! Status is [`Status`], Stage is [`Stage`], `TxnReply` is [`TxnReply`],
//! `SetRoles` is [`RoleChanges`] and `ResolveReply` is [`ResolveReply`]. The
//! encoded values of chunked transfers (`device-table`, `stage-changes`, the
//! query results) are there too. This module defines every other body.
//!
//! Each map body derives its CBOR codec: the fields are the map keys in
//! ascending order, an absent optional key is `None`, unknown keys are
//! ignored ([CTL-21]) and encoding is deterministic.

use alloc::vec::Vec;
use core::net::SocketAddrV4;

use minicbor::decode::{self, Decoder};
use minicbor::{Decode, Encode};
use tunnel_types::cbor::{self, CborError};
use tunnel_types::constants::MAX_CHUNK_DATA;
use tunnel_types::{
    Capabilities, DeviceId, DeviceInfo, EndpointId, ErrorBody, ErrorCode, GroupId, MediaTime,
    ProtectGroups, QueryKind, Registration, ResolveReply, RoleChanges, RouteOp, RoutePolicy,
    SampleRate, Side, Stage, Status, SystemConfig, SystemId, TxnId, TxnReply,
};

use crate::adoption::X25519Public;
use crate::registry::MessageType;

// The chunk size limits below are literals in derive attributes.
const _: () = assert!(MAX_CHUNK_DATA == 1024);

/// An empty body `{}`: Ack, Identify, `AdoptDone` and Release. Decoding
/// accepts any map and ignores its keys ([CTL-21]).
#[derive(Encode, Decode)]
#[cbor(map)]
struct Empty {}

/// A request for one chunk of an encoded value: the body of `ReadEndpoints`
/// and `ReadTable`. CDDL `read-request` ([CTL-40], [CTL-42]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ReadRequest {
    /// Key 0: offset in bytes.
    #[n(0)]
    pub offset: u32,
    /// Key 1: the snapshot of the first chunk. Absent on the first read.
    #[n(1)]
    pub snapshot: Option<u32>,
}

/// One chunk of an encoded value: the response to `ReadEndpoints`,
/// `ReadTable` and Query. CDDL `chunk` ([CTL-40]).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct Chunk {
    /// Key 0: the snapshot ([CTL-41]).
    #[n(0)]
    pub snapshot: u32,
    /// Key 1: the total length of the encoded value in bytes.
    #[n(1)]
    pub total: u32,
    /// Key 2: the offset of `data`.
    #[n(2)]
    pub offset: u32,
    /// Key 3: 0 to 1024 data bytes ([CTL-39]).
    #[cbor(
        n(3),
        encode_with = "minicbor::bytes::encode",
        decode_with = "tunnel_types::cbor::bytes::<0, 1024>"
    )]
    pub data: Vec<u8>,
}

/// Adoption state in `IdentifyReply`. CDDL `adoption-state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum AdoptionState {
    /// The device has no system ([DISC-07]).
    #[n(0)]
    Unadopted,
    /// The device is a member of a system.
    #[n(1)]
    Adopted,
}

/// The body of `IdentifyReply`. CDDL `identify-reply` ([DISC-06]).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct IdentifyReply {
    /// Key 0: name, model and firmware.
    #[n(0)]
    pub info: DeviceInfo,
    /// Key 1: capabilities.
    #[n(1)]
    pub capabilities: Capabilities,
    /// Key 2: adoption state.
    #[n(2)]
    pub state: AdoptionState,
    /// Key 3: the system ID, present when adopted.
    #[n(3)]
    pub system: Option<SystemId>,
}

/// The body of `CreateSystem`. CDDL `create-system` ([DISC-10]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct CreateSystem {
    /// Key 0: the system sample rate.
    #[n(0)]
    pub sample_rate: SampleRate,
    /// Key 1: the PTP domainNumber, 0 to 127. Absent: the default, 84.
    #[cbor(n(1), decode_with = "crate::cbor_util::some_ptp_domain")]
    pub ptp_domain: Option<u8>,
}

/// The body of `CreateSystemReply`. CDDL `create-system-reply`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct CreateSystemReply {
    /// Key 0: the new system ID.
    #[n(0)]
    pub system: SystemId,
}

/// The body of `AdoptRequest`. CDDL `adopt-request` ([DISC-18]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct AdoptRequest {
    /// Key 0: the device to adopt.
    #[n(0)]
    pub device: DeviceId,
    /// Key 1: the control address of the unadopted device.
    #[n(1)]
    pub address: SocketAddrV4,
}

/// The body of `AdoptOffer`. CDDL `adopt-offer`. The master device ID is the
/// envelope sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct AdoptOffer {
    /// Key 0: the system ID.
    #[n(0)]
    pub system: SystemId,
    /// Key 1: the master's ephemeral public key, `pub_M`.
    #[n(1)]
    pub public: X25519Public,
}

/// The body of `AdoptAccept`. CDDL `adopt-accept`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct AdoptAccept {
    /// Key 0: the device's ephemeral public key, `pub_D`.
    #[n(0)]
    pub public: X25519Public,
}

/// The body of `AdoptKey`. CDDL `adopt-key` (06 section 6.5).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct AdoptKey {
    /// Key 0: the ChaCha20-Poly1305 ciphertext of `adopt-secret`, then the
    /// 16-byte Poly1305 tag. 17 to 128 bytes.
    #[cbor(
        n(0),
        encode_with = "minicbor::bytes::encode",
        decode_with = "tunnel_types::cbor::bytes::<17, 128>"
    )]
    pub sealed: Vec<u8>,
}

/// The body of `ReleaseRequest`. CDDL `release-request` ([DISC-34]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ReleaseRequest {
    /// Key 0: the device to release.
    #[n(0)]
    pub device: DeviceId,
}

/// The body of `StatusAck`. CDDL `status-ack`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct StatusAck {
    /// Key 0: true when the master has the device registered.
    #[n(0)]
    pub registered: bool,
}

/// The body of `StageAck`. CDDL `stage-ack`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct StageAck {
    /// Key 0: the transaction.
    #[n(0)]
    pub txn: TxnId,
    /// Key 1: the next expected offset. Equals the total when the device
    /// has validated and staged the transaction.
    #[n(1)]
    pub next: u32,
}

/// The body of Commit. CDDL `commit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct Commit {
    /// Key 0: the transaction.
    #[n(0)]
    pub txn: TxnId,
    /// Key 1: the commit time T, a multiple of 24 (ROUTE-49, TIME-04). A
    /// time that is not aligned breaks the schema (04 section 10.3), so it
    /// decodes as `MALFORMED`.
    #[cbor(n(1), decode_with = "commit_time")]
    pub at: MediaTime,
}

/// Decodes key 1 of `commit`: a media time that is a multiple of 24
/// (04 section 10.3, ROUTE-51, TIME-04).
fn commit_time<C>(d: &mut Decoder<'_>, _: &mut C) -> Result<MediaTime, decode::Error> {
    let position = d.position();
    let at = MediaTime(d.u64()?);
    if at.is_commit_aligned() {
        Ok(at)
    } else {
        Err(decode::Error::message("commit time is not a multiple of 24").at(position))
    }
}

/// The body of `CommitAck`. CDDL `commit-ack`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct CommitAck {
    /// Key 0: the transaction.
    #[n(0)]
    pub txn: TxnId,
    /// Key 1: true when the Commit arrived at or after T.
    #[n(1)]
    pub late: bool,
}

/// The body of Cancel. CDDL `cancel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct Cancel {
    /// Key 0: the transaction to discard.
    #[n(0)]
    pub txn: TxnId,
}

/// The body of `RouteRequest`. CDDL `route-request`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct RouteRequest {
    /// Key 0: one or more operations, applied in list order.
    #[cbor(n(0), decode_with = "tunnel_types::cbor::non_empty")]
    pub ops: Vec<RouteOp>,
}

/// The body of `SetActive`. CDDL `set-active`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct SetActive {
    /// Key 0: the endpoint.
    #[n(0)]
    pub endpoint: EndpointId,
    /// Key 1: the device to make its active host.
    #[n(1)]
    pub device: DeviceId,
}

/// The body of `SetSystemConfig`. CDDL `set-system-config`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct SetSystemConfig {
    /// Key 0: the new system configuration.
    #[n(0)]
    pub config: SystemConfig,
}

/// The body of `SetRoutePolicy`. CDDL `set-route-policy` ([ROUTE-82]).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct SetRoutePolicy {
    /// Key 0: the new route policy. [`RoutePolicy::Open`] (null) removes
    /// the policy.
    #[n(0)]
    pub policy: RoutePolicy,
}

/// The body of `SetProtection`. CDDL `set-protection` ([ROUTE-86]).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct SetProtection {
    /// Key 0: the new protected groups. Empty removes them all.
    #[n(0)]
    pub groups: ProtectGroups,
}

/// The body of `ProtectReport`. CDDL `protect-report` ([ROUTE-90]): a
/// receiver cut a group to the backup by itself (03 AB-27).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ProtectReport {
    /// Key 0: the group.
    #[n(0)]
    pub group: GroupId,
    /// Key 1: the media time of the first sample that the receiver played
    /// from the backup.
    #[n(1)]
    pub at: MediaTime,
}

/// The body of `ProtectSwitch` and `ProtectSelect`. CDDL `protect-switch`
/// and `protect-select` ([ROUTE-90], [ROUTE-92]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ProtectSide {
    /// Key 0: the group.
    #[n(0)]
    pub group: GroupId,
    /// Key 1: the side to play from the next group slot.
    #[n(1)]
    pub side: Side,
}

/// The body of Query: a chunked read of one query kind. CDDL `query`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct Query {
    /// Key 0: offset in bytes (`read-request`).
    #[n(0)]
    pub offset: u32,
    /// Key 1: the snapshot of the first chunk; absent on the first read.
    #[n(1)]
    pub snapshot: Option<u32>,
    /// Key 2: what to read.
    #[n(2)]
    pub kind: QueryKind,
    /// Key 3: a device filter for devices, flows and telemetry.
    #[n(3)]
    pub device: Option<DeviceId>,
}

impl Query {
    /// The `read-request` part of the query, for [`crate::read_chunk`].
    pub const fn read_request(&self) -> ReadRequest {
        ReadRequest {
            offset: self.offset,
            snapshot: self.snapshot,
        }
    }
}

/// The body of `ResolveEndpoint`. CDDL `resolve-endpoint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ResolveEndpoint {
    /// Key 0: the endpoint to find.
    #[n(0)]
    pub endpoint: EndpointId,
}

/// The body of `RunPreflight`. CDDL `run-preflight`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct RunPreflight {
    /// Key 0: the devices to test, at least one. Absent: every online
    /// device.
    #[cbor(n(0), decode_with = "tunnel_types::cbor::some_non_empty")]
    pub devices: Option<Vec<DeviceId>>,
}

/// A control message: the type and its typed body. One variant per entry of
/// the registry in 04 section 7.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // Bodies are short-lived; boxing adds an allocation each.
pub enum Message {
    /// Type 1, `ack`.
    Ack,
    /// Type 2, `error`.
    Error(ErrorBody),
    /// Type 3, `chunk`.
    Chunk(Chunk),
    /// Type 16, `identify`.
    Identify,
    /// Type 17, `identify-reply`.
    IdentifyReply(IdentifyReply),
    /// Type 18, `create-system`.
    CreateSystem(CreateSystem),
    /// Type 19, `create-system-reply`.
    CreateSystemReply(CreateSystemReply),
    /// Type 20, `adopt-request`.
    AdoptRequest(AdoptRequest),
    /// Type 21, `adopt-offer`.
    AdoptOffer(AdoptOffer),
    /// Type 22, `adopt-accept`.
    AdoptAccept(AdoptAccept),
    /// Type 23, `adopt-key`.
    AdoptKey(AdoptKey),
    /// Type 24, `adopt-done`.
    AdoptDone,
    /// Type 25, `release-request`.
    ReleaseRequest(ReleaseRequest),
    /// Type 26, `release`.
    Release,
    /// Type 27, `register`.
    Register(Registration),
    /// Type 28, `read-endpoints`. The encoded value is `[* endpoint-decl]`.
    ReadEndpoints(ReadRequest),
    /// Type 64, `status`.
    Status(Status),
    /// Type 65, `status-ack`.
    StatusAck(StatusAck),
    /// Type 66, `stage`.
    Stage(Stage),
    /// Type 67, `stage-ack`.
    StageAck(StageAck),
    /// Type 68, `commit`.
    Commit(Commit),
    /// Type 69, `commit-ack`.
    CommitAck(CommitAck),
    /// Type 70, `cancel`.
    Cancel(Cancel),
    /// Type 71, `read-table`. The encoded value is `device-table`.
    ReadTable(ReadRequest),
    /// Type 73, `protect-report`.
    ProtectReport(ProtectReport),
    /// Type 74, `protect-switch`.
    ProtectSwitch(ProtectSide),
    /// Type 92, `protect-select`.
    ProtectSelect(ProtectSide),
    /// Type 93, `set-protection`.
    SetProtection(SetProtection),
    /// Type 95, `set-route-policy`.
    SetRoutePolicy(SetRoutePolicy),
    /// Type 96, `route-request`.
    RouteRequest(RouteRequest),
    /// Type 97, `txn-reply`.
    TxnReply(TxnReply),
    /// Type 98, `set-active`.
    SetActive(SetActive),
    /// Type 99, `set-roles`.
    SetRoles(RoleChanges),
    /// Type 100, `set-system-config`.
    SetSystemConfig(SetSystemConfig),
    /// Type 101, `query`.
    Query(Query),
    /// Type 102, `resolve-endpoint`.
    ResolveEndpoint(ResolveEndpoint),
    /// Type 103, `resolve-reply`.
    ResolveReply(ResolveReply),
    /// Type 104, `run-preflight`.
    RunPreflight(RunPreflight),
}

/// Why a message body does not decode: steps 9 to 11 of [CTL-20].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BodyError {
    /// Step 9: the type is reserved or unknown ([CTL-36]).
    #[error("unknown message type")]
    UnknownType,
    /// Step 10: the body does not match the schema of its type, or the CBOR
    /// is not deterministic.
    #[error("body does not match the schema, or is not deterministic CBOR")]
    Malformed,
    /// Step 11: an enum value in the body is unknown.
    #[error("unknown enum value in the body")]
    UnknownValue,
}

impl BodyError {
    /// The error code of the response (04 section 8).
    pub const fn code(self) -> ErrorCode {
        match self {
            Self::UnknownType => ErrorCode::UnknownType,
            Self::Malformed => ErrorCode::Malformed,
            Self::UnknownValue => ErrorCode::UnknownValue,
        }
    }

    /// The error name of the `control-envelope` vector set (vectors/README.md
    /// section 3.5).
    pub const fn vector_code(self) -> &'static str {
        match self {
            Self::UnknownType => "unknown-type",
            Self::Malformed => "cbor",
            Self::UnknownValue => "enum",
        }
    }
}

impl From<CborError> for BodyError {
    fn from(error: CborError) -> Self {
        match error {
            CborError::UnknownValue => Self::UnknownValue,
            CborError::Malformed | CborError::TrailingBytes | CborError::NotDeterministic => {
                Self::Malformed
            }
        }
    }
}

impl Message {
    /// The registry type of this message.
    pub const fn message_type(&self) -> MessageType {
        match self {
            Self::Ack => MessageType::Ack,
            Self::Error(_) => MessageType::Error,
            Self::Chunk(_) => MessageType::Chunk,
            Self::Identify => MessageType::Identify,
            Self::IdentifyReply(_) => MessageType::IdentifyReply,
            Self::CreateSystem(_) => MessageType::CreateSystem,
            Self::CreateSystemReply(_) => MessageType::CreateSystemReply,
            Self::AdoptRequest(_) => MessageType::AdoptRequest,
            Self::AdoptOffer(_) => MessageType::AdoptOffer,
            Self::AdoptAccept(_) => MessageType::AdoptAccept,
            Self::AdoptKey(_) => MessageType::AdoptKey,
            Self::AdoptDone => MessageType::AdoptDone,
            Self::ReleaseRequest(_) => MessageType::ReleaseRequest,
            Self::Release => MessageType::Release,
            Self::Register(_) => MessageType::Register,
            Self::ReadEndpoints(_) => MessageType::ReadEndpoints,
            Self::Status(_) => MessageType::Status,
            Self::StatusAck(_) => MessageType::StatusAck,
            Self::Stage(_) => MessageType::Stage,
            Self::StageAck(_) => MessageType::StageAck,
            Self::Commit(_) => MessageType::Commit,
            Self::CommitAck(_) => MessageType::CommitAck,
            Self::Cancel(_) => MessageType::Cancel,
            Self::ReadTable(_) => MessageType::ReadTable,
            Self::ProtectReport(_) => MessageType::ProtectReport,
            Self::ProtectSwitch(_) => MessageType::ProtectSwitch,
            Self::ProtectSelect(_) => MessageType::ProtectSelect,
            Self::SetProtection(_) => MessageType::SetProtection,
            Self::SetRoutePolicy(_) => MessageType::SetRoutePolicy,
            Self::RouteRequest(_) => MessageType::RouteRequest,
            Self::TxnReply(_) => MessageType::TxnReply,
            Self::SetActive(_) => MessageType::SetActive,
            Self::SetRoles(_) => MessageType::SetRoles,
            Self::SetSystemConfig(_) => MessageType::SetSystemConfig,
            Self::Query(_) => MessageType::Query,
            Self::ResolveEndpoint(_) => MessageType::ResolveEndpoint,
            Self::ResolveReply(_) => MessageType::ResolveReply,
            Self::RunPreflight(_) => MessageType::RunPreflight,
        }
    }

    /// Encodes the body as deterministic CBOR: element 7 of the envelope.
    pub fn encode_body(&self) -> Vec<u8> {
        match self {
            Self::Ack | Self::Identify | Self::AdoptDone | Self::Release => cbor::encode(&Empty {}),
            Self::Error(body) => cbor::encode(body),
            Self::Chunk(body) => cbor::encode(body),
            Self::IdentifyReply(body) => cbor::encode(body),
            Self::CreateSystem(body) => cbor::encode(body),
            Self::CreateSystemReply(body) => cbor::encode(body),
            Self::AdoptRequest(body) => cbor::encode(body),
            Self::AdoptOffer(body) => cbor::encode(body),
            Self::AdoptAccept(body) => cbor::encode(body),
            Self::AdoptKey(body) => cbor::encode(body),
            Self::ReleaseRequest(body) => cbor::encode(body),
            Self::Register(body) => cbor::encode(body),
            Self::ReadEndpoints(body) | Self::ReadTable(body) => cbor::encode(body),
            Self::Status(body) => cbor::encode(body),
            Self::StatusAck(body) => cbor::encode(body),
            Self::Stage(body) => cbor::encode(body),
            Self::StageAck(body) => cbor::encode(body),
            Self::Commit(body) => cbor::encode(body),
            Self::CommitAck(body) => cbor::encode(body),
            Self::Cancel(body) => cbor::encode(body),
            Self::ProtectReport(body) => cbor::encode(body),
            Self::ProtectSwitch(body) | Self::ProtectSelect(body) => cbor::encode(body),
            Self::SetProtection(body) => cbor::encode(body),
            Self::RouteRequest(body) => cbor::encode(body),
            Self::TxnReply(body) => cbor::encode(body),
            Self::SetActive(body) => cbor::encode(body),
            Self::SetRoles(body) => cbor::encode(body),
            Self::SetSystemConfig(body) => cbor::encode(body),
            Self::SetRoutePolicy(body) => cbor::encode(body),
            Self::Query(body) => cbor::encode(body),
            Self::ResolveEndpoint(body) => cbor::encode(body),
            Self::ResolveReply(body) => cbor::encode(body),
            Self::RunPreflight(body) => cbor::encode(body),
        }
    }

    /// Decodes the body of a message of type `code`: steps 9 to 11 of
    /// [CTL-20] for the body. Unknown map keys are ignored ([CTL-21]).
    ///
    /// The `control-envelope` vector op `roundtrip` is
    /// `Message::decode(type, body)?.encode_body()`.
    ///
    /// # Errors
    ///
    /// [`BodyError::UnknownType`] for a reserved or unknown type,
    /// [`BodyError::Malformed`] when the body is not deterministic CBOR or
    /// does not match the schema, and [`BodyError::UnknownValue`] for an
    /// unknown enum value. A body with several faults reports the first one
    /// that the decoder meets.
    pub fn decode(code: u16, body: &[u8]) -> Result<Self, BodyError> {
        let message_type = MessageType::from_code(code).ok_or(BodyError::UnknownType)?;
        cbor::check_deterministic(body).map_err(|_| BodyError::Malformed)?;
        let message = match message_type {
            MessageType::Ack => cbor::decode(body).map(|Empty {}| Self::Ack),
            MessageType::Error => cbor::decode(body).map(Self::Error),
            MessageType::Chunk => cbor::decode(body).map(Self::Chunk),
            MessageType::Identify => cbor::decode(body).map(|Empty {}| Self::Identify),
            MessageType::IdentifyReply => cbor::decode(body).map(Self::IdentifyReply),
            MessageType::CreateSystem => cbor::decode(body).map(Self::CreateSystem),
            MessageType::CreateSystemReply => cbor::decode(body).map(Self::CreateSystemReply),
            MessageType::AdoptRequest => cbor::decode(body).map(Self::AdoptRequest),
            MessageType::AdoptOffer => cbor::decode(body).map(Self::AdoptOffer),
            MessageType::AdoptAccept => cbor::decode(body).map(Self::AdoptAccept),
            MessageType::AdoptKey => cbor::decode(body).map(Self::AdoptKey),
            MessageType::AdoptDone => cbor::decode(body).map(|Empty {}| Self::AdoptDone),
            MessageType::ReleaseRequest => cbor::decode(body).map(Self::ReleaseRequest),
            MessageType::Release => cbor::decode(body).map(|Empty {}| Self::Release),
            MessageType::Register => cbor::decode(body).map(Self::Register),
            MessageType::ReadEndpoints => cbor::decode(body).map(Self::ReadEndpoints),
            MessageType::Status => cbor::decode(body).map(Self::Status),
            MessageType::StatusAck => cbor::decode(body).map(Self::StatusAck),
            MessageType::Stage => cbor::decode(body).map(Self::Stage),
            MessageType::StageAck => cbor::decode(body).map(Self::StageAck),
            MessageType::Commit => cbor::decode(body).map(Self::Commit),
            MessageType::CommitAck => cbor::decode(body).map(Self::CommitAck),
            MessageType::Cancel => cbor::decode(body).map(Self::Cancel),
            MessageType::ReadTable => cbor::decode(body).map(Self::ReadTable),
            MessageType::ProtectReport => cbor::decode(body).map(Self::ProtectReport),
            MessageType::ProtectSwitch => cbor::decode(body).map(Self::ProtectSwitch),
            MessageType::ProtectSelect => cbor::decode(body).map(Self::ProtectSelect),
            MessageType::SetProtection => cbor::decode(body).map(Self::SetProtection),
            MessageType::SetRoutePolicy => cbor::decode(body).map(Self::SetRoutePolicy),
            MessageType::RouteRequest => cbor::decode(body).map(Self::RouteRequest),
            MessageType::TxnReply => cbor::decode(body).map(Self::TxnReply),
            MessageType::SetActive => cbor::decode(body).map(Self::SetActive),
            MessageType::SetRoles => cbor::decode(body).map(Self::SetRoles),
            MessageType::SetSystemConfig => cbor::decode(body).map(Self::SetSystemConfig),
            MessageType::Query => cbor::decode(body).map(Self::Query),
            MessageType::ResolveEndpoint => cbor::decode(body).map(Self::ResolveEndpoint),
            MessageType::ResolveReply => cbor::decode(body).map(Self::ResolveReply),
            MessageType::RunPreflight => cbor::decode(body).map(Self::RunPreflight),
        };
        message.map_err(BodyError::from)
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;
    use core::net::Ipv4Addr;
    use core::num::NonZeroU16;

    use tunnel_types::{
        BackupChange, ClockState, Epoch, LinkState, PolicyRules, RouteOpKind, RouteRange,
        SinkGrant, TableVersion,
    };

    use super::*;
    use crate::test_util::{
        ADDRESSES_HEX, CAPABILITIES_HEX, INFO_HEX, MASTER, SYSTEM, SYSTEM_HEX, addresses,
        capabilities, hex, info,
    };

    const ENDPOINT: EndpointId = EndpointId([0x11; 16]);
    const ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5141);

    /// One valid body for every message type of `cddl/control.cddl`, byte
    /// for byte. These are the `control-envelope` `roundtrip` cases.
    #[test]
    #[allow(clippy::too_many_lines)] // One table row per message type.
    fn every_body_is_byte_exact() {
        let dev = "48 020000fffe000001";
        let sys = format!("50 {SYSTEM_HEX}");
        let ep = "50 11111111111111111111111111111111";
        let addr = "82 44 c0a8010a 19 1415";
        let cases: Vec<(Message, String)> = vec![
            (Message::Ack, "a0".into()),
            (
                Message::Error(ErrorBody {
                    detail: Some("x".into()),
                    device: Some(MASTER),
                    master: Some(ADDR),
                    accepted_epoch: Some(Epoch(7)),
                    ..ErrorCode::StaleEpoch.into()
                }),
                format!("a5 00 06 01 61 78 02 {dev} 03 {addr} 04 07"),
            ),
            (
                Message::Chunk(Chunk {
                    snapshot: 1,
                    total: 3,
                    offset: 0,
                    data: vec![1, 2, 3],
                }),
                "a4 00 01 01 03 02 00 03 43 010203".into(),
            ),
            (Message::Identify, "a0".into()),
            (
                Message::IdentifyReply(IdentifyReply {
                    info: info(),
                    capabilities: capabilities(),
                    state: AdoptionState::Adopted,
                    system: Some(SYSTEM),
                }),
                format!("a4 00 {INFO_HEX} 01 {CAPABILITIES_HEX} 02 01 03 {sys}"),
            ),
            (
                Message::CreateSystem(CreateSystem {
                    sample_rate: SampleRate::Hz48000,
                    ptp_domain: Some(84),
                }),
                "a2 00 19 bb80 01 18 54".into(),
            ),
            (
                Message::CreateSystemReply(CreateSystemReply { system: SYSTEM }),
                format!("a1 00 {sys}"),
            ),
            (
                Message::AdoptRequest(AdoptRequest {
                    device: MASTER,
                    address: ADDR,
                }),
                format!("a2 00 {dev} 01 {addr}"),
            ),
            (
                Message::AdoptOffer(AdoptOffer {
                    system: SYSTEM,
                    public: X25519Public([9; 32]),
                }),
                format!("a2 00 {sys} 01 58 20 {}", "09".repeat(32)),
            ),
            (
                Message::AdoptAccept(AdoptAccept {
                    public: X25519Public([9; 32]),
                }),
                format!("a1 00 58 20 {}", "09".repeat(32)),
            ),
            (
                Message::AdoptKey(AdoptKey {
                    sealed: vec![0xaa; 17],
                }),
                format!("a1 00 51 {}", "aa".repeat(17)),
            ),
            (Message::AdoptDone, "a0".into()),
            (
                Message::ReleaseRequest(ReleaseRequest { device: MASTER }),
                format!("a1 00 {dev}"),
            ),
            (Message::Release, "a0".into()),
            (
                Message::Register(Registration {
                    info: info(),
                    capabilities: capabilities(),
                    addresses: addresses(),
                    config_version: 7,
                    endpoint_count: 2,
                    table_version: TableVersion::default(),
                }),
                format!(
                    "a6 00 {INFO_HEX} 01 {CAPABILITIES_HEX} 02 {ADDRESSES_HEX} 03 07 04 02 05 82 00 00"
                ),
            ),
            (
                Message::ReadEndpoints(ReadRequest {
                    offset: 1024,
                    snapshot: Some(5),
                }),
                "a2 00 19 0400 01 05".into(),
            ),
            (
                Message::Status(Status {
                    config_version: 7,
                    table_version: TableVersion {
                        epoch: Epoch(1),
                        txn: TxnId(2),
                    },
                    clock_state: ClockState::Locked,
                    offset_ns: -5,
                    rx_stats: vec![],
                    links: LinkState { a: true, b: None },
                    counters: None,
                    protection: Vec::new(),
                }),
                "a6 00 07 01 82 01 02 02 02 03 24 04 80 05 81 f5".into(),
            ),
            (
                Message::StatusAck(StatusAck { registered: true }),
                "a1 00 f5".into(),
            ),
            (
                Message::Stage(Stage {
                    txn: TxnId(3),
                    total: 2,
                    offset: 0,
                    data: vec![1, 2],
                }),
                "a4 00 03 01 02 02 00 03 42 0102".into(),
            ),
            (
                Message::StageAck(StageAck {
                    txn: TxnId(3),
                    next: 2,
                }),
                "a2 00 03 01 02".into(),
            ),
            (
                Message::Commit(Commit {
                    txn: TxnId(3),
                    at: MediaTime(96_000),
                }),
                "a2 00 03 01 1a 00017700".into(),
            ),
            (
                Message::CommitAck(CommitAck {
                    txn: TxnId(3),
                    late: false,
                }),
                "a2 00 03 01 f4".into(),
            ),
            (Message::Cancel(Cancel { txn: TxnId(3) }), "a1 00 03".into()),
            (
                Message::ReadTable(ReadRequest::default()),
                "a1 00 00".into(),
            ),
            (
                Message::RouteRequest(RouteRequest {
                    ops: vec![RouteOp {
                        kind: RouteOpKind::Add,
                        range: RouteRange {
                            source: ENDPOINT,
                            source_first: 0,
                            sink: EndpointId([0x22; 16]),
                            sink_first: 4,
                            count: NonZeroU16::new(2).unwrap(),
                        },
                    }],
                }),
                format!("a1 00 81 82 00 85 {ep} 00 50 {} 04 02", "22".repeat(16)),
            ),
            (
                Message::TxnReply(TxnReply {
                    txn: TxnId(1),
                    at: MediaTime(24_000),
                    budget: Some(20),
                }),
                "a3 00 01 01 19 5dc0 02 14".into(),
            ),
            (
                Message::SetActive(SetActive {
                    endpoint: ENDPOINT,
                    device: MASTER,
                }),
                format!("a2 00 {ep} 01 {dev}"),
            ),
            (
                Message::SetRoles(RoleChanges {
                    backup: Some(BackupChange::Clear),
                    ..RoleChanges::default()
                }),
                "a1 01 f6".into(),
            ),
            (
                Message::SetSystemConfig(SetSystemConfig {
                    config: SystemConfig::defaults(SampleRate::Hz96000),
                }),
                "a1 00 a7 00 10 01 18 90 02 82 44 ef540000 10 03 18 2e 04 18 22 05 00 06 01".into(),
            ),
            (
                Message::SetRoutePolicy(SetRoutePolicy {
                    policy: RoutePolicy::Rules(PolicyRules::from_iter([
                        (ENDPOINT, SinkGrant::Endpoint(EndpointId([0x22; 16]))),
                        (ENDPOINT, SinkGrant::Device(MASTER)),
                    ])),
                }),
                format!(
                    "a1 00 81 a3 00 {ep} 01 81 50 {} 02 81 {dev}",
                    "22".repeat(16)
                ),
            ),
            (
                Message::Query(Query {
                    offset: 0,
                    snapshot: None,
                    kind: QueryKind::Devices,
                    device: Some(MASTER),
                }),
                format!("a3 00 00 02 01 03 {dev}"),
            ),
            (
                Message::ResolveEndpoint(ResolveEndpoint { endpoint: ENDPOINT }),
                format!("a1 00 {ep}"),
            ),
            (
                Message::ResolveReply(ResolveReply {
                    endpoint: ENDPOINT,
                    host: MASTER,
                    a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5142),
                    b: None,
                }),
                format!("a3 00 {ep} 01 {dev} 02 82 44 c0a8010a 19 1416"),
            ),
            (
                Message::RunPreflight(RunPreflight {
                    devices: Some(vec![MASTER]),
                }),
                format!("a1 00 81 {dev}"),
            ),
            (
                Message::ProtectReport(ProtectReport {
                    group: GroupId::new(5).unwrap(),
                    at: MediaTime(96_000),
                }),
                "a2 00 05 01 1a 00017700".into(),
            ),
            (
                Message::ProtectSwitch(ProtectSide {
                    group: GroupId::new(5).unwrap(),
                    side: Side::Backup,
                }),
                "a2 00 05 01 01".into(),
            ),
            (
                Message::ProtectSelect(ProtectSide {
                    group: GroupId::new(300).unwrap(),
                    side: Side::Main,
                }),
                "a2 00 19 012c 01 00".into(),
            ),
            (
                Message::SetProtection(SetProtection {
                    groups: ProtectGroups::new(vec![tunnel_types::ProtectGroup {
                        id: GroupId::new(1).unwrap(),
                        main: ENDPOINT,
                        backup: EndpointId([0x22; 16]),
                    }])
                    .unwrap(),
                }),
                format!("a1 00 81 a3 00 01 01 {ep} 02 50 {}", "22".repeat(16)),
            ),
        ];
        let mut covered: Vec<MessageType> = cases.iter().map(|(m, _)| m.message_type()).collect();
        covered.sort();
        assert_eq!(covered, MessageType::ALL);
        for (message, expected) in cases {
            let expected = hex(&expected);
            assert_eq!(message.encode_body(), expected, "{message:?}");
            assert_eq!(
                Message::decode(message.message_type().code(), &expected),
                Ok(message)
            );
        }
    }

    /// [CTL-21]: an unknown key is ignored, so the round trip drops it.
    #[test]
    fn unknown_key_is_ignored() {
        let body = hex("a2 00 f5 18 63 00");
        let message = Message::decode(MessageType::StatusAck.code(), &body).unwrap();
        assert_eq!(message, Message::StatusAck(StatusAck { registered: true }));
        assert_eq!(message.encode_body(), hex("a1 00 f5"));
        assert_eq!(
            Message::decode(MessageType::Ack.code(), &hex("a1 00 00")),
            Ok(Message::Ack)
        );
    }

    /// Steps 9 to 11 of CTL-20 on bodies.
    #[test]
    fn body_errors() {
        let cases = [
            // Steps 9 and 11: unknown type, and unknown enum values (a query
            // kind, an adoption state). An unlisted error code is not one
            // (CTL-48, below).
            (5, "a0", BodyError::UnknownType),
            (101, "a2 00 00 02 09", BodyError::UnknownValue),
            (
                17,
                &format!("a3 00 {INFO_HEX} 01 {CAPABILITIES_HEX} 02 07"),
                BodyError::UnknownValue,
            ),
            // Step 10: not deterministic (a long-form integer, keys out of
            // order), a missing key, sizes and ranges outside the CDDL.
            (65, "a1 00 18 05", BodyError::Malformed),
            (28, "a2 01 05 00 00", BodyError::Malformed),
            (65, "a0", BodyError::Malformed),
            (65, "80", BodyError::Malformed),
            (66, "a4 00 03 01 02 02 00 03 40", BodyError::Malformed),
            (96, "a1 00 80", BodyError::Malformed),
            // ROUTE-77: a policy rule with no grant; key 0 missing.
            (
                95,
                &format!("a1 00 81 a1 00 50 {}", "11".repeat(16)),
                BodyError::Malformed,
            ),
            (95, "a0", BodyError::Malformed),
            // A Commit time T that is not a multiple of 24 (TIME-04).
            (68, "a2 00 03 01 18 19", BodyError::Malformed),
            (18, "a2 00 19 bb80 01 18 80", BodyError::Malformed),
            (
                23,
                &format!("a1 00 50 {}", "aa".repeat(16)),
                BodyError::Malformed,
            ),
            (
                22,
                &format!("a1 00 58 1f {}", "09".repeat(31)),
                BodyError::Malformed,
            ),
        ];
        for (code, body, expected) in cases {
            assert_eq!(
                Message::decode(code, &hex(body)),
                Err(expected),
                "type {code}: {body}"
            );
        }
        // CTL-48: an Error code that 04 section 8 does not list decodes, and
        // the body re-encodes unchanged.
        let unlisted = hex("a1 00 18 63");
        assert_eq!(
            Message::decode(MessageType::Error.code(), &unlisted).map(|m| m.encode_body()),
            Ok(unlisted)
        );
        let too_long = format!("a4 00 00 01 00 02 00 03 59 0401 {}", "00".repeat(1025));
        assert_eq!(
            Message::decode(3, &hex(&too_long)),
            Err(BodyError::Malformed)
        );
    }
}
