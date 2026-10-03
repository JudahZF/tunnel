//! Tunnel v0 protocol core: one `no_std` facade over the sans-IO Tunnel
//! crates.
//!
//! Every Rust implementation of Tunnel (the host library, Qubit firmware,
//! endpoint products and the conformance suite) uses this crate. It holds
//! no protocol logic of its own: it re-exports the layer crates under short
//! names.
//!
//! # Layering
//!
//! ```text
//!                         tunnel-core (this facade)
//!     ┌───────────┬───────────┬─────────────┬─────────────┬─────────────┐
//!   media        ptp       control       routing       product
//!     └───────────┴───────────┴──────┬──────┴─────────────┴─────────────┘
//!                                  types
//! ```
//!
//! - [`types`]: the shared data model. Identifiers, media time and PTP time,
//!   the CBOR records of `cddl/common.cddl` and the shared records of
//!   `cddl/control.cddl`, protocol constants, and the HMAC tag. Every other
//!   layer depends on it, and on nothing else in Tunnel.
//! - [`media`]: the media plane. Header, payload, packetiser, receive
//!   buffers and A/B merge (01, 03).
//! - [`ptp`]: the Tunnel PTP profile. Messages, Tunnel Announce TLV, BMCA
//!   and the clock state machine (02).
//! - [`control`]: control datagrams. Envelope, message bodies, retries,
//!   duplicate cache and adoption crypto (04, 06).
//! - [`routing`]: authority. Flow building, latency budget, staged commit
//!   and the master and device state machines (05, 08).
//! - [`product`]: the product channel. Reliable endpoint-to-endpoint
//!   messages (07).
//!
//! The layer crates do not depend on each other. An integration (for
//! example the host library) connects them: it feeds received datagrams
//! and timer expiries into the state machines, and sends what they return.
//!
//! # Sans-IO
//!
//! No crate opens a socket, reads a clock, starts a thread or makes random
//! bytes. The caller passes time and random values in. State machines take
//! events and return actions, and say when their next deadline is. Every
//! timer of every layer uses one monotonic clock type, [`types::Instant`],
//! so the caller reads its clock once and gives the same value to each
//! machine.

#![no_std]

pub use tunnel_control as control;
pub use tunnel_media as media;
pub use tunnel_product as product;
pub use tunnel_ptp as ptp;
pub use tunnel_routing as routing;
pub use tunnel_types as types;
