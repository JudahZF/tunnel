//! Sender lane state (07 section 7).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use tunnel_types::constants::{PRODUCT_WINDOW_BYTES, PRODUCT_WINDOW_MESSAGES};
use tunnel_types::{DeviceId, Instant};

use crate::channel::{FailureReason, Location, MessageHandle, Outbox};
use crate::time::{LANE_IDLE_TIMEOUT, RELOOKUP_COUNT, RETRANSMIT_TIMEOUTS};
use crate::wire::{AckBody, Body, DataBody, LaneKey, SessionId, fragment_count, fragment_mask};

/// Who sent a message, and so who gets its `delivered` or `failed` report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The product, through [`crate::ProductChannel::send`].
    Product(MessageHandle),
    /// The echo handler of namespace 1. Its reports are dropped
    /// ([PROD-45]).
    Echo,
}

/// A message that the sender holds.
#[derive(Debug)]
pub(crate) struct Message {
    pub(crate) origin: Origin,
    pub(crate) bytes: Vec<u8>,
}

/// A message in flight: its sequence and the acked bit map.
#[derive(Debug)]
struct InFlight {
    sequence: u64,
    message: Message,
    acked: u64,
}

impl InFlight {
    fn fragments(&self) -> usize {
        fragment_count(self.message.bytes.len())
    }

    fn body(&self, session: SessionId, base: u64, index: usize) -> Option<Body<'_>> {
        DataBody::new(session, self.sequence, base, &self.message.bytes, index).map(Body::Data)
    }
}

/// The state of a lane that is not `Closed` ([PROD-32]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaneState {
    /// Waits for a lookup. `invalidated` is the host of the location that
    /// error `not-here` invalidated, for the check of [PROD-29].
    Resolving { invalidated: Option<DeviceId> },
    /// Sends to this location.
    Open(Location),
}

/// What a timer expiry does ([PROD-26]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expiry {
    /// Retransmit when `Open`, and resolve again when `relookup`.
    Retry { relookup: bool },
    /// The 7th timeout with no progress.
    GiveUp,
}

/// Lane state of 07 section 7.1. The base is not stored: it is the sequence
/// of the oldest message in flight, or the next sequence when nothing is in
/// flight.
#[derive(Debug)]
pub(crate) struct SendLane {
    pub(crate) state: LaneState,
    pub(crate) session: SessionId,
    pub(crate) queue: VecDeque<Message>,
    next_sequence: u64,
    in_flight: VecDeque<InFlight>,
    timeouts: u8,
    pub(crate) deadline: Option<Instant>,
    /// The last send, ack or error in the lane.
    pub(crate) last_activity: Instant,
}

impl SendLane {
    /// Makes the lane when it leaves `Closed`: next sequence 0, base 0
    /// ([PROD-32]).
    pub(crate) fn new(session: SessionId, state: LaneState, now: Instant) -> Self {
        Self {
            state,
            session,
            queue: VecDeque::new(),
            next_sequence: 0,
            in_flight: VecDeque::new(),
            timeouts: 0,
            deadline: None,
            last_activity: now,
        }
    }

    pub(crate) fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    fn base(&self) -> u64 {
        self.in_flight
            .front()
            .map_or(self.next_sequence, |entry| entry.sequence)
    }

    pub(crate) fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// When an `Open` lane with nothing in flight or queued is deleted
    /// ([PROD-32], last rows).
    pub(crate) fn idle_deadline(&self) -> Option<Instant> {
        let idle = matches!(self.state, LaneState::Open(_))
            && self.in_flight.is_empty()
            && self.queue.is_empty();
        idle.then(|| self.last_activity.saturating_add(LANE_IDLE_TIMEOUT))
    }

    /// Moves queued messages into flight while the window permits, gives each
    /// the next sequence, sends every fragment once and starts the timer if
    /// it is not running. Implements [PROD-19] and [PROD-22]. Does nothing
    /// unless the lane is `Open`. Returns true when it sent a datagram.
    pub(crate) fn pump(&mut self, lane: LaneKey, outbox: &mut Outbox, now: Instant) -> bool {
        let LaneState::Open(location) = self.state else {
            return false;
        };
        let mut sent = false;
        while let Some(message) = self.queue.front() {
            let bytes_in_flight: usize = self
                .in_flight
                .iter()
                .map(|entry| entry.message.bytes.len())
                .sum();
            if self.in_flight.len() >= PRODUCT_WINDOW_MESSAGES
                || bytes_in_flight + message.bytes.len() > PRODUCT_WINDOW_BYTES
            {
                break;
            }
            let Some(message) = self.queue.pop_front() else {
                break;
            };
            // A session cannot send 2^64 messages, so this does not overflow.
            let sequence = self.next_sequence;
            self.next_sequence += 1;
            self.in_flight.push_back(InFlight {
                sequence,
                message,
                acked: 0,
            });
            let base = self.base();
            if let Some(entry) = self.in_flight.back() {
                for index in 0..entry.fragments() {
                    if let Some(body) = entry.body(self.session, base, index) {
                        outbox.transmit(location.addr, lane, body);
                    }
                }
            }
            sent = true;
            self.deadline
                .get_or_insert(now.saturating_add(RETRANSMIT_TIMEOUTS[0]));
        }
        if sent {
            self.last_activity = now;
        }
        sent
    }

    /// Sends again every fragment with a clear acked bit, of every message in
    /// flight, in sequence and then fragment order. When every fragment is
    /// acked, sends the last fragment of the oldest message as a probe.
    /// Implements [PROD-27]. Does nothing unless the lane is `Open`. Returns
    /// true when it sent a datagram.
    pub(crate) fn retransmit(&mut self, lane: LaneKey, outbox: &mut Outbox, now: Instant) -> bool {
        let LaneState::Open(location) = self.state else {
            return false;
        };
        let base = self.base();
        let mut sent = false;
        for entry in &self.in_flight {
            for index in 0..entry.fragments() {
                if entry.acked & (1 << index) == 0
                    && let Some(body) = entry.body(self.session, base, index)
                {
                    outbox.transmit(location.addr, lane, body);
                    sent = true;
                }
            }
        }
        if !sent
            && let Some(oldest) = self.in_flight.front()
            && let Some(body) = oldest.body(self.session, base, oldest.fragments() - 1)
        {
            outbox.transmit(location.addr, lane, body);
            sent = true;
        }
        if sent {
            self.last_activity = now;
        }
        sent
    }

    /// Steps 1 to 3 of [PROD-24] for an ack of the current session whose
    /// `next` is not above the next sequence ([PROD-25] is the caller's
    /// check). Reports `delivered` in sequence order.
    pub(crate) fn on_ack(&mut self, ack: &AckBody, outbox: &mut Outbox, now: Instant) {
        self.last_activity = now;
        let mut progress = false;
        while self
            .in_flight
            .front()
            .is_some_and(|entry| entry.sequence < ack.next)
        {
            if let Some(entry) = self.in_flight.pop_front() {
                outbox.delivered(entry.message.origin);
                progress = true;
            }
        }
        for partial in &ack.partial {
            if let Some(entry) = self
                .in_flight
                .iter_mut()
                .find(|entry| entry.sequence == partial.sequence)
            {
                let new =
                    partial.received & fragment_mask(entry.message.bytes.len()) & !entry.acked;
                if new != 0 {
                    entry.acked |= new;
                    progress = true;
                }
            }
        }
        if progress {
            self.timeouts = 0;
            self.deadline = self
                .has_in_flight()
                .then(|| now.saturating_add(RETRANSMIT_TIMEOUTS[0]));
        }
    }

    /// Adds 1 to the timeout count and sets the next deadline ([PROD-26]).
    /// The caller retransmits, resolves again or gives up as the result says.
    pub(crate) fn expire(&mut self, now: Instant) -> Expiry {
        self.timeouts += 1;
        match RETRANSMIT_TIMEOUTS.get(usize::from(self.timeouts)) {
            Some(&wait) => {
                self.deadline = Some(now.saturating_add(wait));
                Expiry::Retry {
                    relookup: self.timeouts == RELOOKUP_COUNT
                        && matches!(self.state, LaneState::Open(_)),
                }
            }
            None => Expiry::GiveUp,
        }
    }

    /// Reports `failed` with `reason` for every message in flight and then
    /// every queued message, in sequence order, and ends the lane. Implements
    /// [PROD-30].
    pub(crate) fn give_up(self, reason: FailureReason, outbox: &mut Outbox) {
        let in_flight = self.in_flight.into_iter().map(|entry| entry.message);
        for message in in_flight.chain(self.queue) {
            outbox.failed(message.origin, reason);
        }
    }
}
