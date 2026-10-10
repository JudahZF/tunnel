//! The product driver.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex, PoisonError};

use tunnel_product::{MessageHandle, Namespace, Output, ProductChannel, SendError, SessionId};
use tunnel_types::constants::DSCP_CONTROL_DEFAULT;
use tunnel_types::{Dscp, EndpointId, Instant, MediaTime, Path, SampleRate};

use super::messages::{AppCommand, Lookup, ProductCommand, ProductDriverEnds, ProductEvent};
use crate::driver::Driver;
use crate::net::{BindAt, BindSpec, MAX_DATAGRAM, Net, NetError, SocketId};
use crate::ptp_clock::PtpClock;
use crate::random::Random;

/// The random source of session IDs, shared by the channels of one driver
/// ([PROD-23]).
type SessionSource = Box<dyn FnMut() -> SessionId + Send>;

/// Runs `tunnel_product::ProductChannel` on the product socket of path A
/// ([PROD-01]).
///
/// It drains the channel's outputs after every input: transmits go out on
/// the socket, lookups go to the control driver, and deliveries, failures
/// and ready messages go to the app's port with the port's handles. It
/// applies endpoint changes and DSCP changes when the PTP clock reaches
/// their commit time, and calls `handle_timer` at the channel's deadline.
/// Before [`super::messages::ProductCommand::Start`] and after `Stop`, it
/// sends nothing and drops every datagram ([PROD-05]); the app's sends are
/// rejected with `not-active`.
pub struct ProductDriver {
    socket: SocketId,
    ends: ProductDriverEnds,
    clock: PtpClock,
    random: Arc<Mutex<Box<dyn Random>>>,
    channel: Option<Channel>,
    /// The app's handlers: they carry over to each new channel.
    handlers: BTreeSet<(EndpointId, Namespace)>,
    /// Changes that wait for their commit time, in arrival order.
    scheduled: Vec<(MediaTime, Change)>,
    dscp: Dscp,
}

/// The channel of one adoption, and its handles' port handles.
struct Channel {
    machine: ProductChannel<SessionSource>,
    /// The system rate of the commit times.
    rate: SampleRate,
    /// Channel handle to port handle, for messages in flight
    /// ([PROD-46]).
    handles: BTreeMap<MessageHandle, MessageHandle>,
}

/// A committed change that applies at its commit time ([PROD-35],
/// [NET-04]).
#[derive(Clone, Copy, Debug)]
enum Change {
    Active { endpoint: EndpointId, active: bool },
    Dscp(Dscp),
}

impl fmt::Debug for ProductDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProductDriver")
            .field("socket", &self.socket)
            .field(
                "channel",
                &self.channel.as_ref().map(|channel| &channel.machine),
            )
            .field("handlers", &self.handlers)
            .field("scheduled", &self.scheduled)
            .field("dscp", &self.dscp)
            .finish_non_exhaustive()
    }
}

impl ProductDriver {
    /// Binds the product socket on path A at `port`. `random` gives the
    /// session IDs ([PROD-23]).
    ///
    /// # Errors
    ///
    /// [`NetError::Bind`] when the port cannot be bound ([PROF-29]).
    pub fn new(
        net: &mut dyn Net,
        port: u16,
        ends: ProductDriverEnds,
        clock: PtpClock,
        random: Box<dyn Random>,
    ) -> Result<Self, NetError> {
        let socket = net.bind(&BindSpec {
            at: BindAt::Path(Path::A),
            port,
            dscp: DSCP_CONTROL_DEFAULT,
            multicast_ttl: NonZeroU8::MIN,
            dont_fragment: false,
            wake: true,
            precise: false,
            batch: None,
        })?;
        Ok(Self {
            socket,
            ends,
            clock,
            random: Arc::new(Mutex::new(random)),
            channel: None,
            handlers: BTreeSet::new(),
            scheduled: Vec::new(),
            dscp: DSCP_CONTROL_DEFAULT,
        })
    }

    /// A session source that draws from the driver's random source.
    fn sessions(&self) -> SessionSource {
        let random = Arc::clone(&self.random);
        Box::new(move || {
            let mut random = random.lock().unwrap_or_else(PoisonError::into_inner);
            let random: &mut dyn Random = &mut **random;
            loop {
                if let Some(session) = SessionId::new(u64::from_le_bytes(random.array())) {
                    return session;
                }
            }
        })
    }

    fn command(&mut self, now: Instant, net: &mut dyn Net, command: ProductCommand) {
        match command {
            ProductCommand::Start { config, dscp, rate } => {
                self.release();
                let mut machine = ProductChannel::new(config, self.sessions());
                for &(endpoint, namespace) in &self.handlers {
                    // The port checked each handler, and the set has no
                    // duplicates.
                    let _ = machine.register_handler(endpoint, namespace);
                }
                self.channel = Some(Channel {
                    machine,
                    rate,
                    handles: BTreeMap::new(),
                });
                self.set_dscp(net, dscp);
            }
            ProductCommand::Stop => self.release(),
            ProductCommand::SetEndpointActive {
                endpoint,
                active,
                at,
            } => self
                .scheduled
                .push((at, Change::Active { endpoint, active })),
            ProductCommand::LookupResult { endpoint, result } => {
                if let Some(channel) = &mut self.channel {
                    channel.machine.handle_lookup(endpoint, result, now);
                }
            }
            ProductCommand::SetDscp { dscp, at } => self.scheduled.push((at, Change::Dscp(dscp))),
        }
        self.drain(net);
    }

    fn app_command(&mut self, now: Instant, net: &mut dyn Net, command: AppCommand) {
        match command {
            AppCommand::Register {
                endpoint,
                namespace,
            } => {
                self.handlers.insert((endpoint, namespace));
                if let Some(channel) = &mut self.channel {
                    let _ = channel.machine.register_handler(endpoint, namespace);
                }
            }
            AppCommand::Unregister {
                endpoint,
                namespace,
            } => {
                self.handlers.remove(&(endpoint, namespace));
                if let Some(channel) = &mut self.channel {
                    channel.machine.unregister_handler(endpoint, namespace);
                }
            }
            AppCommand::Send {
                handle,
                lane,
                message,
            } => {
                let sent = match &mut self.channel {
                    Some(channel) => channel.machine.send(lane, message, now).map(|own| {
                        channel.handles.insert(own, handle);
                    }),
                    None => Err(SendError::NotActive),
                };
                if let Err(reason) = sent {
                    self.ends
                        .app_events
                        .send(ProductEvent::Rejected { handle, reason });
                }
            }
            AppCommand::Take {
                lane,
                session,
                sequence,
            } => {
                if let Some(channel) = &mut self.channel {
                    channel.machine.take(lane, session, sequence, now);
                }
            }
        }
        self.drain(net);
    }

    /// Release ([PROD-05]): every queued or in-flight message fails with
    /// `released`, and the channel and the changes that wait go.
    fn release(&mut self) {
        if let Some(mut channel) = self.channel.take() {
            channel.machine.release();
            while let Some(output) = channel.machine.poll_output() {
                if let Output::Failed { handle, reason } = output
                    && let Some(handle) = channel.handles.remove(&handle)
                {
                    self.ends
                        .app_events
                        .send(ProductEvent::Failed { handle, reason });
                }
            }
        }
        self.scheduled.clear();
    }

    /// Applies the changes whose commit time the PTP clock has reached.
    /// Returns when the next one is due on the host's clock. Changes wait
    /// only while a channel runs: `Start` and `Stop` drop them.
    fn apply_due(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let rate = self.channel.as_ref()?.rate;
        let mapping = self.clock.mapping();
        let clock = mapping.ptp(now)?;
        let mut wake = None;
        let mut index = 0;
        while let Some(&(at, change)) = self.scheduled.get(index) {
            // A commit time past the PTP range never comes.
            let Ok(due) = at.instant(rate) else {
                self.scheduled.remove(index);
                continue;
            };
            if due > clock {
                wake = mapping.mono(due).into_iter().chain(wake).min();
                index += 1;
                continue;
            }
            self.scheduled.remove(index);
            match change {
                Change::Active { endpoint, active } => {
                    if let Some(channel) = &mut self.channel {
                        channel.machine.set_endpoint_active(endpoint, active);
                    }
                }
                Change::Dscp(dscp) => self.set_dscp(net, dscp),
            }
        }
        self.drain(net);
        wake
    }

    /// Marks product datagrams with `system-config` key 5 ([PROD-02]).
    fn set_dscp(&mut self, net: &mut dyn Net, dscp: Dscp) {
        if dscp != self.dscp && net.set_dscp(self.socket, dscp).is_ok() {
            self.dscp = dscp;
        }
    }

    /// Applies every output of the channel, in order.
    fn drain(&mut self, net: &mut dyn Net) {
        let Some(channel) = &mut self.channel else {
            return;
        };
        while let Some(output) = channel.machine.poll_output() {
            match output {
                Output::Transmit { to, datagram } => {
                    // A lost datagram is retransmitted by the channel.
                    let _ = net.send(self.socket, to, &datagram);
                }
                Output::Lookup { endpoint } => {
                    self.ends.lookups.send(Lookup { endpoint });
                }
                Output::Delivered { handle } => {
                    if let Some(handle) = channel.handles.remove(&handle) {
                        self.ends.app_events.send(ProductEvent::Delivered(handle));
                    }
                }
                Output::Failed { handle, reason } => {
                    if let Some(handle) = channel.handles.remove(&handle) {
                        self.ends
                            .app_events
                            .send(ProductEvent::Failed { handle, reason });
                    }
                }
                Output::Ready {
                    lane,
                    session,
                    sequence,
                    session_start,
                    message,
                } => {
                    self.ends.app_events.send(ProductEvent::Ready {
                        lane,
                        session,
                        sequence,
                        session_start,
                        message,
                    });
                }
            }
        }
    }
}

impl Driver for ProductDriver {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        while let Some(command) = self.ends.commands.try_recv() {
            self.command(now, net, command);
        }
        let scheduled = self.apply_due(now, net);
        while let Some(command) = self.ends.app_commands.try_recv() {
            self.app_command(now, net, command);
        }
        let mut buf = [0; MAX_DATAGRAM];
        while let Ok(Some(received)) = net.recv(self.socket, &mut buf) {
            if let Some(channel) = &mut self.channel {
                channel
                    .machine
                    .handle_datagram(received.from, &buf[..received.len], now);
                self.drain(net);
            }
        }
        let channel = self.channel.as_mut()?;
        if channel
            .machine
            .next_deadline()
            .is_some_and(|due| due <= now)
        {
            channel.machine.handle_timer(now);
            self.drain(net);
        }
        let timer = self.channel.as_ref()?.machine.next_deadline();
        timer.into_iter().chain(scheduled).min()
    }
}
