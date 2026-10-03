//! The app's port to the product channel.

use std::collections::BTreeSet;
use std::time::Duration;

use tunnel_product::{HandlerError, LaneKey, MessageHandle, Namespace, SessionId};
use tunnel_types::EndpointId;

use super::messages::{AppCommand, ProductEvent};
use crate::link::{Inbox, Mailbox};

/// The app's side of the product channel of one device (07). Get it from
/// the device. It is not `Clone`: one owner sends, so its handles count
/// in send order.
///
/// Every method returns at once. Results come as [`ProductEvent`]s:
/// production apps wait with [`ProductPort::wait_event`]; simulation tests
/// run the scheduler, then read with [`ProductPort::poll_event`].
///
/// Handles are the port's: they count from 0 for the life of the port,
/// across adoptions, one per [`ProductPort::send`] ([PROD-46]).
#[derive(Debug)]
pub struct ProductPort {
    commands: Mailbox<AppCommand>,
    events: Inbox<ProductEvent>,
    handlers: BTreeSet<(EndpointId, Namespace)>,
    next_handle: u64,
}

impl ProductPort {
    pub(super) fn new(commands: Mailbox<AppCommand>, events: Inbox<ProductEvent>) -> Self {
        Self {
            commands,
            events,
            handlers: BTreeSet::new(),
            next_handle: 0,
        }
    }

    /// Registers a handler for `namespace` on `endpoint` ([PROD-44]). Its
    /// messages come as [`ProductEvent::Ready`]. A namespace 1 handler
    /// replaces the built-in echo on that endpoint ([PROD-45]).
    ///
    /// # Errors
    ///
    /// [`HandlerError::ReservedNamespace`] for namespace 0, and
    /// [`HandlerError::AlreadyRegistered`].
    pub fn register(
        &mut self,
        endpoint: EndpointId,
        namespace: Namespace,
    ) -> Result<(), HandlerError> {
        if namespace == Namespace::RESERVED {
            return Err(HandlerError::ReservedNamespace);
        }
        if !self.handlers.insert((endpoint, namespace)) {
            return Err(HandlerError::AlreadyRegistered);
        }
        self.commands.send(AppCommand::Register {
            endpoint,
            namespace,
        });
        Ok(())
    }

    /// Removes a handler. Returns false when it was not registered.
    pub fn unregister(&mut self, endpoint: EndpointId, namespace: Namespace) -> bool {
        let removed = self.handlers.remove(&(endpoint, namespace));
        if removed {
            self.commands.send(AppCommand::Unregister {
                endpoint,
                namespace,
            });
        }
        removed
    }

    /// Sends `message` on `lane` ([PROD-21]). The result comes as
    /// `Delivered`, `Failed` or `Rejected` with the returned handle.
    pub fn send(&mut self, lane: LaneKey, message: Vec<u8>) -> MessageHandle {
        let handle = MessageHandle(self.next_handle);
        self.next_handle += 1;
        self.commands.send(AppCommand::Send {
            handle,
            lane,
            message,
        });
        handle
    }

    /// Takes the message of a [`ProductEvent::Ready`] ([PROD-36]). Name the
    /// lane, session and sequence of that event.
    pub fn take(&mut self, lane: LaneKey, session: SessionId, sequence: u64) {
        self.commands.send(AppCommand::Take {
            lane,
            session,
            sequence,
        });
    }

    /// The next event, or `None` when none waits.
    pub fn poll_event(&mut self) -> Option<ProductEvent> {
        self.events.try_recv()
    }

    /// The next event, waiting up to `timeout`. Production only.
    pub fn wait_event(&mut self, timeout: Duration) -> Option<ProductEvent> {
        self.events.recv_timeout(timeout)
    }
}
