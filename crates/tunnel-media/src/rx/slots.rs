//! Slot records of one RX flow: A/B merge state and lost counting
//! ([AB-09], [TIME-47]).

use alloc::vec;
use alloc::vec::Vec;

use super::ring::ring_index;

/// Every packet time is a multiple of 3, so slot timestamps are too.
const GRANULE: u64 = 3;

/// The state of one slot (flow ID, media timestamp).
#[derive(Clone, Copy, Debug)]
pub(super) struct SlotRecord {
    timestamp: u64,
    /// A copy was accepted ([AB-09] row 3).
    pub(super) accepted: bool,
    /// A copy that passed drop rule steps 1 to 8 arrived by L samples after
    /// the presentation time ([TIME-47]).
    pub(super) seen: bool,
}

/// Slot records in a ring indexed by `timestamp / 3`, and the lost-counting
/// cursor.
#[derive(Debug, Default)]
pub(super) struct SlotTracker {
    records: Vec<Option<SlotRecord>>,
    /// The next slot that waits for its lost decision. `None` until the
    /// first accepted packet: lost counting starts there ([TIME-47]).
    pub(super) cursor: Option<u64>,
}

impl SlotTracker {
    /// Makes the ring cover at least `span` samples. Keeps its records.
    /// Allocates only when it grows.
    pub(super) fn reserve(&mut self, span: u64) {
        let len = usize::try_from(span / GRANULE + 1).unwrap_or(usize::MAX);
        if len <= self.records.len() {
            return;
        }
        let old = core::mem::replace(&mut self.records, vec![None; len]);
        for record in old.into_iter().flatten() {
            if let Some(slot) = self.place(record.timestamp) {
                *slot = Some(record);
            }
        }
    }

    /// Returns the ring place of a timestamp, if it holds nothing newer.
    fn place(&mut self, timestamp: u64) -> Option<&mut Option<SlotRecord>> {
        if self.records.is_empty() {
            return None;
        }
        let index = ring_index(timestamp / GRANULE, self.records.len());
        let place = self.records.get_mut(index)?;
        match place {
            Some(record) if record.timestamp > timestamp => None,
            _ => Some(place),
        }
    }

    /// Returns the record of the slot, made empty if the ring held an older
    /// slot in its place. Returns `None` when a newer slot holds the place:
    /// that slot is older than the ring covers.
    pub(super) fn entry(&mut self, timestamp: u64) -> Option<&mut SlotRecord> {
        let place = self.place(timestamp)?;
        if place.is_none_or(|record| record.timestamp != timestamp) {
            *place = Some(SlotRecord {
                timestamp,
                accepted: false,
                seen: false,
            });
        }
        place.as_mut()
    }

    /// Returns true when a copy of the slot arrived in time to keep it from
    /// being lost.
    fn is_seen(&self, timestamp: u64) -> bool {
        if self.records.is_empty() {
            return false;
        }
        let index = ring_index(timestamp / GRANULE, self.records.len());
        self.records
            .get(index)
            .copied()
            .flatten()
            .is_some_and(|record| record.timestamp == timestamp && record.seen)
    }

    /// Returns how many of the `count` slots `start`, `start + n`, … have no
    /// seen copy.
    pub(super) fn unseen(&self, start: u64, n: u64, count: u64) -> u64 {
        let in_ring = u64::try_from(self.records.len()).unwrap_or(u64::MAX);
        if count <= in_ring {
            return (0..count)
                .filter(|k| !self.is_seen(start.saturating_add(k * n)))
                .count() as u64;
        }
        // A long gap: most slots have no record. Count the seen ones.
        let end = start.saturating_add(count * n);
        let seen = self
            .records
            .iter()
            .flatten()
            .filter(|r| {
                r.seen
                    && (start..end).contains(&r.timestamp)
                    && (r.timestamp - start).is_multiple_of(n)
            })
            .count() as u64;
        count - seen
    }

    /// Forgets every slot and stops lost counting until the next accepted
    /// packet ([TIME-36]).
    pub(super) fn clear(&mut self) {
        self.records.fill(None);
        self.cursor = None;
    }
}
