//! Shared Tunnel v0 types: identifiers, media time, the CBOR data model,
//! constants and HMAC tags.
//!
//! This crate is the data model that the other Tunnel core crates
//! (`tunnel-media`, `tunnel-ptp`, `tunnel-control`, `tunnel-routing`,
//! `tunnel-product`) share. It is `no_std` with `alloc`, and it does no I/O.
//! A type is here only when more than one of those crates needs it.
//!
//! - Identifiers of README "Identifiers": [`SystemId`], [`DeviceId`],
//!   [`ClientId`], [`SenderId`], [`EndpointId`], [`FlowId`], [`Epoch`],
//!   [`TxnId`], [`RequestId`], [`Generation`].
//! - Time of 02-timing.md section 2: [`SampleRate`], [`PacketTime`],
//!   [`MediaTime`] and [`PtpTimestamp`], with the exact integer conversions
//!   of [TIME-02] and the alignment rules of [TIME-03] and [TIME-04].
//! - [`Instant`]: the caller's monotonic clock, the one time input of every
//!   sans-IO timer (control, PTP, routing and product).
//! - [`Grandmaster`] and [`ControlAddresses`]: the grandmaster G of
//!   [ROUTE-09], which the PTP clock state machine makes and the routing
//!   and control layers take.
//! - Every record of `cddl/common.cddl`, and the records of
//!   `cddl/control.cddl` that both the control layer and the routing state
//!   machines use. These include the bodies that routing gives or takes as
//!   they are: [`ErrorBody`], [`Stage`], [`TxnReply`], [`ResolveReply`],
//!   [`Registration`], [`Status`] and [`RoleChanges`]. The envelope and the
//!   other bodies stay in `tunnel-control`.
//! - [`RoutePolicy`]: the optional route policy of 05 section 8.6, which
//!   the master checks and every device stores with its table.
//! - Protected flows of 03 section 9 and 05 section 8.8: [`GroupId`],
//!   [`Side`], [`ProtectRef`] (`flow-rx` key 10), [`ProtectGroups`]
//!   (`device-table` key 7), [`ProtectState`] (`status` key 7) and
//!   [`ProtectRecord`] (Query kind protection).
//! - [`constants`]: README "Constants" and "Versions".
//! - [`SystemKey`] and [`Tag`]: HMAC-SHA256 truncated to 16 bytes, with a
//!   constant-time check.
//! - [`cbor`]: encode and decode helpers with a typed error, a check of the
//!   deterministic encoding, and the `decode_with` helpers for CDDL size and
//!   non-empty rules that the minicbor derive cannot express.
//!
//! # CBOR
//!
//! Types derive `minicbor::Encode` and `minicbor::Decode` (or implement them
//! by hand where the derive cannot express the CDDL). A CDDL map is a Rust
//! struct whose fields are the map keys in ascending order; a CDDL array is
//! a struct encoded as an array; optional keys are `Option` fields that are
//! left out when `None`. Encoding is deterministic (RFC 8949 section
//! 4.2.1). Decoding ignores unknown map keys, reports unknown enum values
//! as [`cbor::CborError::UnknownValue`], and reports values that break a
//! CDDL constraint (size, range, non-empty array) as
//! [`cbor::CborError::Malformed`].
//!
//! Maintainer note: the minicbor derive decodes an unknown enum value in an
//! `Option` field as `None`. No optional field here holds an enum, so every
//! unknown value is an error. Keep it that way, or decode such a field by
//! hand.

#![no_std]

extern crate alloc;

mod auth;
pub mod cbor;
mod common;
mod config;
pub mod constants;
mod error_code;
mod grandmaster;
mod id;
mod instant;
mod policy;
mod protect;
mod registry;
mod request;
mod status;
mod table;
mod time;

pub use auth::{SystemKey, Tag, TagMismatch, wipe};
pub use common::{
    Capabilities, ChannelRef, ClockState, Destination, EndpointDecl, EndpointKind, FlowRx, FlowTx,
    LatencyClass, Path, Route, RxMap,
};
pub use config::{Dscp, MulticastRange, SystemConfig};
pub use error_code::{ErrorBody, ErrorBodyCode, ErrorCode};
pub use grandmaster::{ControlAddresses, Grandmaster};
pub use id::{
    ClientId, DeviceId, EndpointId, Epoch, FlowId, Generation, RequestId, SenderId, SystemId, TxnId,
};
pub use instant::Instant;
pub use policy::{PolicyRules, RoutePolicy, RuleGrants, SinkGrant};
pub use protect::{
    GroupId, ProtectGroup, ProtectGroups, ProtectRecord, ProtectRef, ProtectState, Side,
};
pub use registry::{
    DeviceAddresses, DeviceInfo, DeviceRecord, DeviceState, EndpointRecord, FlowRecord, Interface,
    PreflightRecord, PreflightResult, PreflightState, PreflightVerdict, QueryKind, Registration,
    SystemRecord, TelemetryRecord,
};
pub use request::{
    BackupChange, ResolveReply, RoleChanges, RouteOp, RouteOpKind, RouteRange, TxnReply,
};
pub use status::{DeviceCounters, LinkState, RxMore, RxStats, Status};
pub use table::{Change, ClockRole, DeviceTable, Stage, StageChanges, TableVersion};
pub use time::{MediaTime, PacketTime, PtpTimestamp, Reciprocal, SampleRate, TimeError};
