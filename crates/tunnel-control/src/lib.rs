//! Tunnel v0 control plane: the envelope and its tag, every message of
//! `cddl/control.cddl`, the receive procedure, retries, the duplicate
//! response cache, chunked transfer, discovery TXT records, system creation
//! and adoption (04-control-protocol.md, 06-discovery-and-adoption.md).
//!
//! The crate is `no_std` with `alloc`, and sans-IO: it opens no socket and
//! reads no clock or random source. The caller passes each datagram with
//! its source address and a [`tunnel_types::Instant`], supplies random
//! bytes where 04 and 06 need them, and sends the datagrams that come back. Each state machine
//! with a timer has a `next_deadline` query.
//!
//! - [`seal`] and [`open`]: the datagram layout and the tag (04 sections 2
//!   and 3) and steps 1 to 6 of the receive procedure.
//! - [`Message`] and the body types: every message of `cddl/control.cddl`.
//!   [`MessageType`] is the registry of 04 section 7.
//! - [`Control`]: the whole receive procedure ([CTL-20]) with the role and
//!   authority checks ([`AuthorityView`]), the [`RequestTracker`] (retries,
//!   deadlines and response matching) and the [`DuplicateCache`].
//! - [`read_chunk`], [`ChunkedRead`], [`StageWriter`], [`StageAssembler`]:
//!   chunked transfer (04 section 9).
//! - [`MasterAdoption`], [`DeviceAdoption`] and the adoption crypto
//!   (06 sections 4 and 6).
//! - [`TxtRecord`]: the mDNS TXT record (06 section 1).
//! - [`register_destinations`]: where a device sends Register (06 section
//!   5).
//!
//! The records that routing also uses are in `tunnel_types`: the bodies
//! `ErrorBody`, `Stage`, `TxnReply`, `ResolveReply`, `Registration`,
//! `Status` and `RoleChanges`, the encoded values `DeviceTable` and
//! `StageChanges`, `ErrorCode`, and the grandmaster G (`Grandmaster`,
//! `ControlAddresses`) that [`AuthorityView`] and [`register_destinations`]
//! take.
//!
//! # Test vectors (vectors/README.md sections 3.5 and 3.6)
//!
//! - `control-envelope` `seal`: [`seal`] with a [`Header`], the type code,
//!   the body bytes and the key; [`SealedDatagram::envelope`],
//!   [`SealedDatagram::tag`] and [`SealedDatagram::as_bytes`] give the three
//!   outputs.
//! - `open`: [`open`], then [`Opened::message`] for the type and value
//!   checks. Error names: [`OpenError::vector_code`] and
//!   [`BodyError::vector_code`].
//! - `roundtrip`: [`Message::decode`], then [`Message::encode_body`].
//! - `adoption` `exchange`: [`X25519Secret::from_bytes`],
//!   [`X25519Secret::public_key`], [`X25519Secret::agree`],
//!   [`AdoptionKey::derive`], [`AdoptAad::new`], `tunnel_types::cbor::encode`
//!   of an [`AdoptSecret`], and [`AdoptionKey::seal`].
//! - `open-key`: [`AdoptionKey::from_bytes`], then [`AdoptionKey::open`];
//!   [`AdoptError::vector_code`]. The AAD needs both device IDs and both
//!   public keys, which the set's inputs do not list yet.

#![no_std]

extern crate alloc;

mod adoption;
mod body;
mod cache;
mod cbor_util;
mod chunk;
mod control;
mod envelope;
mod register;
mod registry;
mod tracker;
mod txt;

#[cfg(test)]
mod test_util;

pub use adoption::{
    ADOPT_AAD_LEN, ADOPT_INFO, ADOPTION_TIMEOUT, AdoptAad, AdoptError, AdoptSecret, AdoptedSystem,
    AdoptingSystem, AdoptionKey, DeviceAdoption, Identified, MasterAdoption, MasterStep, NewSystem,
    OutboundRequest, SharedSecret, SystemSeed, X25519Public, X25519Secret,
};
pub use body::{
    AdoptAccept, AdoptKey, AdoptOffer, AdoptRequest, AdoptionState, BodyError, Cancel, Chunk,
    Commit, CommitAck, CreateSystem, CreateSystemReply, IdentifyReply, Message, ProtectReport,
    ProtectSide, Query, ReadRequest, ReleaseRequest, ResolveEndpoint, RouteRequest, RunPreflight,
    SetActive, SetProtection, SetRoutePolicy, SetSystemConfig, StageAck, StatusAck,
};
pub use cache::{CACHE_HOLD, CacheFull, CacheLookup, DuplicateCache};
pub use chunk::{
    ChunkError, ChunkedRead, ReadProgress, StageAssembler, StageProgress, StageWriter,
    WriteProgress, read_chunk,
};
pub use control::{
    AuthorityView, Control, DropReason, InboundRequest, Local, MatchedResponse, Received,
    RespondError, Role, Transmit,
};
pub use envelope::{Header, Membership, OpenError, Opened, SealError, SealedDatagram, open, seal};
pub use register::{REGISTER_RETRY, register_destinations};
pub use registry::{Auth, DeadlineClass, Kind, MessageType};
pub use tracker::{FailedRequest, RequestError, RequestEvent, RequestTracker};
pub use txt::{TxtAdoption, TxtError, TxtRecord};
