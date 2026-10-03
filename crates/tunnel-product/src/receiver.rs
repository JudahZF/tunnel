//! Receiver lane state (07 section 8).

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::mem;
use core::net::SocketAddrV4;
use core::ops::Range;

use tunnel_types::Instant;
use tunnel_types::constants::{MAX_PRODUCT_MESSAGE, PRODUCT_WINDOW_BYTES, PRODUCT_WINDOW_MESSAGES};

use crate::time::LANE_IDLE_TIMEOUT;
use crate::wire::{AckBody, DataBody, Partial, SessionId, fragment_mask, fragment_range};

/// Receive slots per lane: slot *k* holds message `next + k`.
const SLOTS: usize = PRODUCT_WINDOW_MESSAGES;

/// Ended sessions that a lane remembers ([PROD-33] step 1).
const ENDED_SESSIONS: usize = 4;

/// The result of steps 2 to 7 of [PROD-33].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Accept {
    /// Steps 3 and 4: an old message, or one beyond the window. Ack only.
    Ack,
    /// Step 7: the fragment is stored, or is a duplicate.
    Stored,
    /// Step 5: send error `malformed`.
    Malformed,
    /// Step 6: send error `no-resources`.
    NoResources,
}

/// One message at or above `next` with at least one fragment held.
#[derive(Debug)]
struct Slot {
    length: usize,
    received: u64,
    /// The message bytes. Empty after the message is given to the product,
    /// which then holds them until it takes the message.
    buffer: Vec<u8>,
    /// True after an [`crate::Output::Ready`] gave this message out.
    given: bool,
}

impl Slot {
    fn is_complete(&self) -> bool {
        self.received == fragment_mask(self.length)
    }
}

/// A message that [`ReceiveLane::give_front`] gives out ([PROD-36]).
#[derive(Debug)]
pub(crate) struct Given {
    pub(crate) session: SessionId,
    pub(crate) sequence: u64,
    pub(crate) session_start: bool,
    pub(crate) message: Vec<u8>,
}

/// Where a fragment goes, after the checks of [PROD-18].
struct Place {
    length: usize,
    index: usize,
    range: Range<usize>,
}

/// Lane state of 07 section 8.1.
#[derive(Debug)]
pub(crate) struct ReceiveLane {
    pub(crate) session: SessionId,
    ended: VecDeque<SessionId>,
    next: u64,
    slots: [Option<Slot>; SLOTS],
    session_start: bool,
    ack_pending: bool,
    pub(crate) last_receive: Instant,
    /// The source address of the last data datagram. Acks go there
    /// ([PROD-04]).
    pub(crate) peer: SocketAddrV4,
}

impl ReceiveLane {
    /// Makes lane state for `session` with `next` = base, empty slots and
    /// session start set ([PROD-33] step 1).
    pub(crate) fn new(session: SessionId, base: u64, now: Instant, peer: SocketAddrV4) -> Self {
        Self {
            session,
            ended: VecDeque::new(),
            next: base,
            slots: Default::default(),
            session_start: true,
            ack_pending: false,
            last_receive: now,
            peer,
        }
    }

    /// True when `session` is one of the last 4 sessions that this state
    /// replaced ([PROD-33] step 1).
    pub(crate) fn has_ended(&self, session: SessionId) -> bool {
        self.ended.contains(&session)
    }

    /// Replaces the state with a new session: keeps the old session in the
    /// ended list and deletes the rest ([PROD-33] step 1).
    pub(crate) fn restart(&mut self, session: SessionId, base: u64) {
        if self.ended.len() == ENDED_SESSIONS {
            self.ended.pop_front();
        }
        self.ended.push_back(self.session);
        self.session = session;
        self.next = base;
        self.slots = Default::default();
        self.session_start = true;
        self.ack_pending = false;
    }

    /// When the lane is deleted for lack of data ([PROD-34]).
    pub(crate) fn idle_deadline(&self) -> Instant {
        self.last_receive.saturating_add(LANE_IDLE_TIMEOUT)
    }

    /// Steps 2 to 7 of [PROD-33] for a data body of this lane's session.
    /// Sets ack pending in steps 3, 4 and 9.
    pub(crate) fn accept(&mut self, data: &DataBody<'_>) -> Accept {
        // Step 2: base.
        if data.base > self.next {
            self.skip_to(data.base);
        }
        // Steps 3 and 4: old message, window. Sequence 2^64 − 1 is never
        // accepted: after it, `next` would not fit in the ack.
        let slot_index = data
            .sequence
            .checked_sub(self.next)
            .and_then(|offset| usize::try_from(offset).ok())
            .filter(|&offset| offset < SLOTS && data.sequence != u64::MAX);
        let Some(slot_index) = slot_index else {
            self.ack_pending = true;
            return Accept::Ack;
        };
        // Step 5: check.
        let Some(place) = check(data, self.slots[slot_index].as_ref()) else {
            return Accept::Malformed;
        };
        // Step 6: buffer.
        let buffered: usize = self.slots.iter().flatten().map(|slot| slot.length).sum();
        let slot = match &mut self.slots[slot_index] {
            Some(slot) => slot,
            empty => {
                if buffered + place.length > PRODUCT_WINDOW_BYTES {
                    return Accept::NoResources;
                }
                let mut buffer = Vec::new();
                if buffer.try_reserve_exact(place.length).is_err() {
                    return Accept::NoResources;
                }
                buffer.resize(place.length, 0);
                empty.insert(Slot {
                    length: place.length,
                    received: 0,
                    buffer,
                    given: false,
                })
            }
        };
        // Step 7: store. A duplicate keeps the stored bytes. A given slot is
        // complete, so it never takes a copy.
        let bit = 1 << place.index;
        if slot.received & bit == 0
            && let Some(target) = slot.buffer.get_mut(place.range)
        {
            target.copy_from_slice(data.fragment);
            slot.received |= bit;
        }
        // Step 9: ack.
        self.ack_pending = true;
        Accept::Stored
    }

    /// Step 2 of [PROD-33]: deletes slots below `base`, sets `next` to
    /// `base` and sets session start.
    fn skip_to(&mut self, base: u64) {
        match usize::try_from(base - self.next) {
            Ok(shift) if shift < SLOTS => {
                self.slots.rotate_left(shift);
                self.slots[SLOTS - shift..].fill_with(|| None);
            }
            _ => self.slots = Default::default(),
        }
        self.next = base;
        self.session_start = true;
    }

    /// Gives out the message at `next` when it is complete and not given
    /// yet ([PROD-33] step 8, [PROD-36]). The slot stays occupied until
    /// [`Self::take_front`].
    pub(crate) fn give_front(&mut self) -> Option<Given> {
        let slot = self.slots[0]
            .as_mut()
            .filter(|slot| !slot.given && slot.is_complete())?;
        slot.given = true;
        Some(Given {
            session: self.session,
            sequence: self.next,
            session_start: self.session_start,
            message: mem::take(&mut slot.buffer),
        })
    }

    /// The product takes the given message `sequence` of `session`: adds 1
    /// to `next`, empties the slot, clears session start and sets ack
    /// pending ([PROD-36]). Returns false, and does nothing, unless that
    /// message is the one given out at `next` of the current session.
    pub(crate) fn take_front(&mut self, session: SessionId, sequence: u64) -> bool {
        let given = self.slots[0].as_ref().is_some_and(|slot| slot.given);
        if !given || self.session != session || self.next != sequence {
            return false;
        }
        self.slots.rotate_left(1);
        self.slots[SLOTS - 1] = None;
        // The front slot never holds sequence 2^64 − 1 (see `accept`).
        self.next = self.next.saturating_add(1);
        self.session_start = false;
        self.ack_pending = true;
        true
    }

    /// Returns the ack when ack pending is set, and clears it. The ack holds
    /// `next` and one partial entry per occupied slot ([PROD-38]).
    pub(crate) fn take_ack(&mut self) -> Option<AckBody> {
        if !mem::take(&mut self.ack_pending) {
            return None;
        }
        let partial = self
            .slots
            .iter()
            .zip(0..)
            .filter_map(|(slot, offset)| {
                Some(Partial {
                    sequence: self.next.checked_add(offset)?,
                    received: slot.as_ref()?.received,
                })
            })
            .collect();
        Some(AckBody {
            session: self.session,
            next: self.next,
            partial,
        })
    }
}

/// The checks of [PROD-18] for a data body and the slot of its sequence.
/// Returns `None` when the body is malformed.
fn check(data: &DataBody<'_>, slot: Option<&Slot>) -> Option<Place> {
    let length = usize::try_from(data.length)
        .ok()
        .filter(|&length| length <= MAX_PRODUCT_MESSAGE)?;
    let index = usize::try_from(data.index).ok()?;
    let range = fragment_range(length, index)?;
    let fits = range.len() == data.fragment.len() && slot.is_none_or(|slot| slot.length == length);
    fits.then_some(Place {
        length,
        index,
        range,
    })
}
