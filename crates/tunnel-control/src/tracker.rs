//! The request tracker: request IDs, retries, deadlines and response
//! matching (04-control-protocol.md section 5).

use alloc::vec::Vec;
use core::net::SocketAddrV4;

use tunnel_types::{Epoch, Instant, RequestId, SenderId};

use crate::body::Message;
use crate::control::{Local, Transmit};
use crate::envelope::{Header, Membership, SealError, seal};
use crate::registry::{Auth, DeadlineClass, MessageType};

/// A request that waits for a response.
#[derive(Clone, Debug)]
struct Pending {
    id: RequestId,
    message_type: MessageType,
    class: DeadlineClass,
    destination: SocketAddrV4,
    peer: Option<SenderId>,
    datagram: Vec<u8>,
    first: Instant,
    /// Transmissions made so far.
    sent: u32,
}

impl Pending {
    fn fails_at(&self) -> Instant {
        self.first.saturating_add(self.class.deadline())
    }

    fn next_transmission(&self) -> Option<Instant> {
        self.class
            .transmission(self.sent)
            .map(|offset| self.first.saturating_add(offset))
    }
}

/// A request that got no matching response before its deadline: "no
/// response" for the caller ([CTL-24]). It is not an error from the
/// destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FailedRequest {
    /// The request ID.
    pub id: RequestId,
    /// The request type.
    pub message_type: MessageType,
    /// Where the request went.
    pub destination: SocketAddrV4,
    /// The `to` of the request.
    pub peer: Option<SenderId>,
}

/// A timer event of the [`RequestTracker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestEvent {
    /// Send the same datagram bytes again ([CTL-23]).
    Retransmit(Transmit),
    /// The request failed with no response ([CTL-24]).
    Failed(FailedRequest),
}

/// Why [`RequestTracker::send`] cannot send a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    /// The message is a response type.
    #[error("{0:?} is not a request")]
    NotARequest(MessageType),
    /// The request must be tagged, and this node holds no system key.
    #[error("the request needs a system key")]
    NotAMember,
    /// A master command needs the receiver's ID in `to` ([CTL-09]).
    #[error("a master command needs the receiver's ID")]
    NoRecipient,
    /// The datagram cannot be sealed.
    #[error(transparent)]
    Seal(#[from] SealError),
}

/// Tracks the requests that this node sent: allocates request IDs, resends
/// at the times of the deadline class, fails requests at their deadline and
/// matches responses. Implements [CTL-22] to [CTL-27].
///
/// It is sans-IO: [`Self::send`] and [`Self::poll`] return datagrams for the
/// caller to send, and [`Self::next_deadline`] tells the caller when to
/// call [`Self::poll`] again.
#[derive(Clone, Debug)]
pub struct RequestTracker {
    next: RequestId,
    pending: Vec<Pending>,
}

impl RequestTracker {
    /// Makes a tracker whose first request ID is `initial`. The caller picks
    /// `initial` at random at start-up ([CTL-22]).
    pub fn new(initial: RequestId) -> Self {
        Self {
            next: initial,
            pending: Vec::new(),
        }
    }

    /// Seals `message` as a new request to `destination` and starts to track
    /// it. Returns its request ID and the first transmission. The next
    /// request gets the next ID (mod 2^32, [CTL-22]).
    ///
    /// `to` is the receiver's ID, or `None` when this node does not know it
    /// ([CTL-09]); then any sender ID matches the response ([CTL-26]).
    /// Pre-adoption types go with a null system and epoch 0; every other
    /// request is tagged with the system key and carries `local.epoch`
    /// ([CTL-10]).
    ///
    /// # Errors
    ///
    /// [`RequestError`] when `message` is not a request, when it needs a
    /// key that `local` does not hold, when a master command has no `to`, or
    /// when the datagram is too large.
    pub fn send(
        &mut self,
        now: Instant,
        local: &Local<'_>,
        destination: SocketAddrV4,
        to: Option<SenderId>,
        message: &Message,
    ) -> Result<(RequestId, Transmit), RequestError> {
        let message_type = message.message_type();
        let class = message_type
            .deadline()
            .ok_or(RequestError::NotARequest(message_type))?;
        if to.is_none() && message_type.auth() == Auth::MasterCommand {
            return Err(RequestError::NoRecipient);
        }
        let (system, key, epoch) = match (message_type.auth(), local.membership) {
            (Auth::PreAdoption, _) => (None, None, Epoch(0)),
            (_, Membership::Member { system, key }) => (Some(system), Some(key), local.epoch),
            (_, Membership::Unadopted) => return Err(RequestError::NotAMember),
        };
        let id = self.next;
        let header = Header {
            system,
            sender: local.id,
            to,
            epoch,
            request: id,
        };
        let datagram =
            seal(&header, message_type.code(), &message.encode_body(), key)?.into_bytes();
        self.next = id.wrapping_next();
        self.pending.push(Pending {
            id,
            message_type,
            class,
            destination,
            peer: to,
            datagram: datagram.clone(),
            first: now,
            sent: 1,
        });
        Ok((
            id,
            Transmit {
                destination,
                datagram,
            },
        ))
    }

    /// The number of pending requests.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// True when no request is pending.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// True when request `id` waits for a response.
    pub fn is_pending(&self, id: RequestId) -> bool {
        self.pending.iter().any(|pending| pending.id == id)
    }

    /// Stops tracking request `id`, with no event. Returns false when it was
    /// not pending. The receive procedure calls it when it accepts a
    /// response, so retries stop and later responses drop ([CTL-27]).
    pub fn cancel(&mut self, id: RequestId) -> bool {
        let before = self.pending.len();
        self.pending.retain(|pending| pending.id != id);
        self.pending.len() != before
    }

    /// Returns the next timer event due at `now`, or `None`. Call it until
    /// it returns `None`.
    ///
    /// A request fails at its deadline ([CTL-24]). Before that, each due
    /// transmission gives one retransmission of the same bytes ([CTL-23]);
    /// when the caller polls late, the missed transmissions merge into one.
    pub fn poll(&mut self, now: Instant) -> Option<RequestEvent> {
        if let Some(i) = self.pending.iter().position(|p| now >= p.fails_at()) {
            let failed = self.pending.remove(i);
            return Some(RequestEvent::Failed(FailedRequest {
                id: failed.id,
                message_type: failed.message_type,
                destination: failed.destination,
                peer: failed.peer,
            }));
        }
        let pending = self
            .pending
            .iter_mut()
            .find(|p| p.next_transmission().is_some_and(|at| now >= at))?;
        while pending.next_transmission().is_some_and(|at| now >= at) {
            pending.sent += 1;
        }
        Some(RequestEvent::Retransmit(Transmit {
            destination: pending.destination,
            datagram: pending.datagram.clone(),
        }))
    }

    /// The time of the next retransmission or failure, or `None` when no
    /// request is pending.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .map(|p| p.next_transmission().unwrap_or_else(|| p.fails_at()))
            .min()
    }

    /// Finds the pending request that a response answers ([CTL-26]):
    /// the same request ID, a response type listed for the request type,
    /// the sender ID that the request named (when it named one), and the
    /// request's destination IP address as source. Returns the request type.
    pub(crate) fn matching(
        &self,
        header: &Header,
        response: MessageType,
        source: SocketAddrV4,
    ) -> Option<MessageType> {
        self.pending
            .iter()
            .find(|p| {
                p.id == header.request
                    && p.message_type.responses().contains(&response)
                    && p.peer.is_none_or(|peer| peer == header.sender)
                    && p.destination.ip() == source.ip()
            })
            .map(|p| p.message_type)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use tunnel_types::{MediaTime, TxnId};

    use super::*;
    use tunnel_types::Stage;

    use crate::body::Commit;
    use crate::test_util::{DEVICE, DEVICE_ADDR, MASTER, SYSTEM, at_ms, system_key};

    /// Runs the tracker from 0 to 6 s and returns the retransmission times
    /// in ms and the failure time.
    fn schedule(message: &Message) -> (Vec<u64>, u64) {
        let key = system_key();
        let local = Local {
            id: MASTER.into(),
            membership: Membership::Member {
                system: SYSTEM,
                key: &key,
            },
            epoch: Epoch(1),
        };
        let mut tracker = RequestTracker::new(RequestId(u32::MAX));
        let (id, first) = tracker
            .send(at_ms(0), &local, DEVICE_ADDR, Some(DEVICE.into()), message)
            .unwrap();
        assert_eq!(id, RequestId(u32::MAX));
        let mut retransmits = Vec::new();
        while let Some(at) = tracker.next_deadline() {
            let ms = at.as_nanos() / 1_000_000;
            match tracker.poll(at).unwrap() {
                RequestEvent::Retransmit(again) => {
                    assert_eq!(again, first);
                    retransmits.push(ms);
                }
                RequestEvent::Failed(failed) => {
                    assert_eq!(failed.id, id);
                    assert_eq!(tracker.poll(at), None);
                    // CTL-22: the next request ID wraps to 0.
                    let (next, _) = tracker
                        .send(at, &local, DEVICE_ADDR, Some(DEVICE.into()), message)
                        .unwrap();
                    assert_eq!(next, RequestId(0));
                    return (retransmits, ms);
                }
            }
        }
        unreachable!("the request never failed")
    }

    /// [CTL-23], [CTL-24], CT-CTL-06: the exact transmission times of each
    /// class, with the same bytes each time.
    #[test]
    fn retry_schedule() {
        let commit = Message::Commit(Commit {
            txn: TxnId(1),
            at: MediaTime(24),
        });
        assert_eq!(
            schedule(&commit),
            (
                Vec::from([
                    50, 100, 200, 400, 800, 1200, 1600, 2000, 2400, 2800, 3200, 3600, 4000, 4400,
                    4800
                ]),
                5000
            )
        );
        let stage = Message::Stage(Stage {
            txn: TxnId(1),
            total: 1,
            offset: 0,
            data: alloc::vec![0],
        });
        assert_eq!(schedule(&stage), (Vec::from([50, 100, 200, 400]), 800));
        let status = Message::Status(tunnel_types::Status {
            config_version: 0,
            table_version: tunnel_types::TableVersion::default(),
            clock_state: tunnel_types::ClockState::Listening,
            offset_ns: 0,
            rx_stats: Vec::new(),
            links: tunnel_types::LinkState { a: true, b: None },
            counters: None,
            protection: Vec::new(),
        });
        assert_eq!(schedule(&status), (Vec::new(), 1000));
    }

    /// A late poll sends one copy for the missed transmissions.
    #[test]
    fn late_poll_merges_retransmissions() {
        let key = system_key();
        let local = Local {
            id: MASTER.into(),
            membership: Membership::Member {
                system: SYSTEM,
                key: &key,
            },
            epoch: Epoch(1),
        };
        let mut tracker = RequestTracker::new(RequestId(1));
        let stage = Message::Stage(Stage {
            txn: TxnId(1),
            total: 1,
            offset: 0,
            data: alloc::vec![0],
        });
        tracker
            .send(at_ms(0), &local, DEVICE_ADDR, Some(DEVICE.into()), &stage)
            .unwrap();
        assert!(matches!(
            tracker.poll(at_ms(250)),
            Some(RequestEvent::Retransmit(_))
        ));
        assert_eq!(tracker.poll(at_ms(250)), None);
        assert_eq!(tracker.next_deadline(), Some(at_ms(400)));
    }

    #[test]
    fn send_errors() {
        let mut tracker = RequestTracker::new(RequestId(1));
        let unadopted = Local {
            id: MASTER.into(),
            membership: Membership::Unadopted,
            epoch: Epoch(0),
        };
        let cancel = Message::Cancel(crate::body::Cancel { txn: TxnId(1) });
        let send = |tracker: &mut RequestTracker, to, message: &Message| {
            tracker
                .send(at_ms(0), &unadopted, DEVICE_ADDR, to, message)
                .map(|_| ())
        };
        assert_eq!(
            send(&mut tracker, None, &Message::Ack),
            Err(RequestError::NotARequest(MessageType::Ack))
        );
        assert_eq!(
            send(&mut tracker, None, &cancel),
            Err(RequestError::NoRecipient)
        );
        assert_eq!(
            send(&mut tracker, Some(DEVICE.into()), &cancel),
            Err(RequestError::NotAMember)
        );
        // Pre-adoption requests need no key.
        assert_eq!(send(&mut tracker, None, &Message::Identify), Ok(()));
        assert!(
            tracker.is_pending(RequestId(1)) && tracker.cancel(RequestId(1)) && tracker.is_empty()
        );
    }
}
