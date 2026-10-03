//! Messages of the product driver: the seam between tunnel-host and
//! tunnel-device.
//!
//! The product driver runs `tunnel_product::ProductChannel` on the product
//! socket of path A ([PROD-01]). Three parties talk to it:
//!
//! - the control driver: start and stop with adoption and release
//!   ([PROD-05]), endpoint changes at commit times ([PROD-35]), and the
//!   answers to lookups, which it sends to the master as `ResolveEndpoint`
//!   ([PROD-40]);
//! - the app, through its [`ProductPort`];
//! - the network.

use std::task::Waker;

use tunnel_product::{
    Config, FailureReason, LaneKey, LookupResult, MessageHandle, Namespace, SendError, SessionId,
};
use tunnel_types::{Dscp, EndpointId, MediaTime, SampleRate};

use super::port::ProductPort;
use crate::link::{self, Inbox, Mailbox};

/// A command from the control driver.
#[derive(Clone, Debug)]
pub enum ProductCommand {
    /// Adoption or system creation: run a new channel with `config`, and
    /// mark datagrams with `dscp` (`system-config` key 5, [PROD-02]).
    /// Replaces a channel that runs. The app's handlers carry over.
    Start {
        /// The channel's configuration.
        config: Config,
        /// The control and product DSCP.
        dscp: Dscp,
        /// The system rate: commit times are media times at this rate
        /// ([TIME-03]).
        rate: SampleRate,
    },
    /// Release: every queued or in-flight message fails with `released`,
    /// and the channel goes ([PROD-05]).
    Stop,
    /// From commit time `at`, `endpoint` is active (or not) on this device
    /// ([PROD-06], [PROD-35]). The driver applies it when the PTP clock
    /// reaches `at`, or at once when `at` has passed.
    SetEndpointActive {
        /// The endpoint.
        endpoint: EndpointId,
        /// Active from `at`.
        active: bool,
        /// The commit time T.
        at: MediaTime,
    },
    /// The answer to a [`Lookup`] ([PROD-40]): `ResolveReply` gives
    /// `Found`, `UNKNOWN_ENDPOINT` gives `NotFound`, anything else gives
    /// `Failed`.
    LookupResult {
        /// The endpoint of the lookup.
        endpoint: EndpointId,
        /// The result.
        result: LookupResult,
    },
    /// A committed `system-config` key 5, from its commit time `at`
    /// ([NET-04]).
    SetDscp {
        /// The new DSCP.
        dscp: Dscp,
        /// The commit time T.
        at: MediaTime,
    },
}

/// A request from the product driver to the control driver: resolve this
/// endpoint with the master (`ResolveEndpoint`, [PROD-40]). Answer it with
/// [`ProductCommand::LookupResult`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Lookup {
    /// The endpoint.
    pub endpoint: EndpointId,
}

/// A command from the app's [`ProductPort`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppCommand {
    /// Register a handler ([PROD-44]); the port checked it already.
    Register {
        /// The endpoint.
        endpoint: EndpointId,
        /// The namespace.
        namespace: Namespace,
    },
    /// Remove a handler.
    Unregister {
        /// The endpoint.
        endpoint: EndpointId,
        /// The namespace.
        namespace: Namespace,
    },
    /// Send a message ([PROD-21]). `handle` is the port's handle.
    Send {
        /// The port's handle of the message.
        handle: MessageHandle,
        /// The lane.
        lane: LaneKey,
        /// The message bytes.
        message: Vec<u8>,
    },
    /// Take the message of a [`ProductEvent::Ready`] ([PROD-36]).
    Take {
        /// The lane.
        lane: LaneKey,
        /// The session of the message.
        session: SessionId,
        /// The sequence of the message.
        sequence: u64,
    },
}

/// An event for the app. Handles are the port's handles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProductEvent {
    /// The next message of a lane, for a registered handler. Take it with
    /// [`ProductPort::take`] ([PROD-36]).
    Ready {
        /// The lane.
        lane: LaneKey,
        /// The sender's session.
        session: SessionId,
        /// The sequence number.
        sequence: u64,
        /// True for the first message of a session, and after a gap.
        session_start: bool,
        /// The message bytes.
        message: Vec<u8>,
    },
    /// The receiving product took the message ([PROD-24]).
    Delivered(MessageHandle),
    /// The message cannot be delivered (07 section 7.6).
    Failed {
        /// The message.
        handle: MessageHandle,
        /// Why.
        reason: FailureReason,
    },
    /// The send was rejected at once, with no datagram ([PROD-21]).
    Rejected {
        /// The message.
        handle: MessageHandle,
        /// Why.
        reason: SendError,
    },
}

/// The control driver's ends of the product channels.
#[derive(Debug)]
pub struct ProductControlEnds {
    /// Commands to the product driver.
    pub commands: Mailbox<ProductCommand>,
    /// Lookups from the product driver.
    pub lookups: Inbox<Lookup>,
}

/// The product driver's ends of the product channels.
#[derive(Debug)]
pub struct ProductDriverEnds {
    /// Commands from the control driver.
    pub commands: Inbox<ProductCommand>,
    /// Lookups to the control driver.
    pub lookups: Mailbox<Lookup>,
    /// Commands from the app's port.
    pub app_commands: Inbox<AppCommand>,
    /// Events to the app's port.
    pub app_events: Mailbox<ProductEvent>,
}

/// Makes the product channels. `product` wakes the product driver;
/// `control` wakes the control driver. The app reads its port without a
/// waker.
pub fn wire(
    product: Waker,
    control: Waker,
) -> (ProductControlEnds, ProductDriverEnds, ProductPort) {
    let (command_box, command_inbox) = link::channel(product.clone());
    let (lookup_box, lookup_inbox) = link::channel(control);
    let (app_box, app_inbox) = link::channel(product);
    let (event_box, event_inbox) = link::channel(Waker::noop().clone());
    (
        ProductControlEnds {
            commands: command_box,
            lookups: lookup_inbox,
        },
        ProductDriverEnds {
            commands: command_inbox,
            lookups: lookup_box,
            app_commands: app_inbox,
            app_events: event_box,
        },
        ProductPort::new(app_box, event_inbox),
    )
}
