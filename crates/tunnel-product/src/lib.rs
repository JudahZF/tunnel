//! Tunnel v0 product channel: reliable endpoint-to-endpoint messages
//! (sans-IO). The spec is `07-product-channel.md` and `cddl/product.cddl`.
//!
//! The crate has two layers:
//!
//! - **Wire format** (07 sections 4 and 5): [`Datagram`] and its
//!   [`Envelope`] and [`Body`] encode one product datagram, and
//!   [`Datagram::seal`] adds the HMAC tag. [`open`] runs receive steps 1 to 5
//!   of [PROD-10], and [`Opened::body`] decodes the body. [`seal_message`],
//!   [`fragment_count`] and [`fragment_range`] give the fragments of
//!   [PROD-17].
//! - **State machine** (07 sections 6 to 11): one [`ProductChannel`] per
//!   device holds every sender lane, receiver lane and the location cache.
//!   It takes the inputs of [PROD-46] as method calls, queues the outputs
//!   ([`Output`], read them with [`ProductChannel::poll_output`]) and
//!   answers [`ProductChannel::next_deadline`].
//!
//! # Sans-IO
//!
//! The crate does no I/O, reads no clock and makes no random numbers. The
//! caller gives the time as a [`tunnel_types::Instant`] with each input. It
//! makes it from its microsecond clock with `Instant::from_micros`
//! ([PROD-46]). The caller gives the random session IDs of [PROD-23]
//! through the closure that [`ProductChannel::new`] takes. All maps are ordered, so the same inputs
//! give the same outputs in the same order ([PROD-47]).
//!
//! # Things the caller does
//!
//! - Sends each [`Output::Transmit`] from the product socket on path A, with
//!   the control and product DSCP ([PROD-01], [PROD-02]).
//! - Answers each [`Output::Lookup`] with `ResolveEndpoint` and gives the
//!   result back with [`ProductChannel::handle_lookup`] ([PROD-40]).
//! - Gives [`ProductChannel::set_endpoint_active`] at the commit media time
//!   of each transaction that changes an endpoint ([PROD-31], [PROD-35]).
//! - Calls [`ProductChannel::release`] when the device is released, and
//!   makes a new machine at the next adoption ([PROD-05]).

#![no_std]

extern crate alloc;

mod channel;
mod receiver;
mod sender;
mod time;
mod wire;

pub use channel::{
    Config, DropCounters, FailureReason, HandlerError, Location, LookupResult, MessageHandle,
    Output, ProductChannel, SendError,
};
pub use time::{LANE_IDLE_TIMEOUT, LOCATION_IDLE_TIMEOUT, MIN_RECEIVE_LANES, RETRANSMIT_TIMEOUTS};
pub use wire::{
    AckBody, Body, BodyError, BrokenData, DataBody, Datagram, DropReason, Envelope, ErrorBody,
    LaneKey, MAX_FRAGMENTS, MAX_PARTIAL, MessageTooLarge, MessageType, Namespace, Opened, Partial,
    ProductError, SessionId, fragment_count, fragment_range, open, seal_message,
};
