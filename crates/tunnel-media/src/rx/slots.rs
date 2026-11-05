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
    /// Allocates only when it grows. Physical capacity rounds up to a power
    /// of two; the caller keeps the required receive window unchanged.
    pub(super) fn reserve(&mut self, span: u64) {
        let len = usize::try_from(span / GRANULE + 1).expect("slot ring capacity exceeds usize");
        if len <= self.records.len() {
            return;
        }
        // A mask replaces division on targets without a hardware divider.
        let len = len
            .checked_next_power_of_two()
            .expect("slot ring capacity exceeds usize");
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

    /// Returns true when a copy of the slot was accepted: it passed every
    /// drop rule by its deadline ([AB-09], 03 AB-23).
    pub(super) fn is_accepted(&self, timestamp: u64) -> bool {
        if self.records.is_empty() {
            return false;
        }
        let index = ring_index(timestamp / GRANULE, self.records.len());
        self.records
            .get(index)
            .copied()
            .flatten()
            .is_some_and(|record| record.timestamp == timestamp && record.accepted)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_capacity_keeps_high_tags_through_growth_and_clear() {
        for base in [u64::from(u32::MAX), 171_840_000_000_000, u64::MAX - 3_072] {
            let mut slots = SlotTracker::default();
            slots.reserve(528);
            assert_eq!(slots.records.len(), 256);
            let record = slots.entry(base).unwrap();
            record.accepted = true;
            record.seen = true;
            assert!(slots.entry(base).unwrap().accepted);
            assert!(slots.is_seen(base));

            let newer = base + 3 * slots.records.len() as u64;
            slots.entry(newer).unwrap().seen = true;
            assert!(slots.entry(base).is_none());
            assert!(!slots.is_seen(base));
            assert!(slots.is_seen(newer));

            slots.reserve(768);
            assert_eq!(slots.records.len(), 512);
            assert!(slots.is_seen(newer));
            assert!(!slots.entry(newer).unwrap().accepted);
            slots.reserve(528);
            assert_eq!(slots.records.len(), 512);
            slots.cursor = Some(newer);
            slots.clear();
            assert_eq!(slots.cursor, None);
            assert!(slots.records.iter().all(Option::is_none));
            assert_eq!(slots.records.len(), 512);
            assert!(!slots.entry(newer).unwrap().seen);
        }
    }

    #[test]
    fn unseen_counts_sparse_slots_on_both_sides_of_scan_threshold() {
        for base in [96_000, 171_840_000_000_000] {
            let mut slots = SlotTracker::default();
            slots.reserve(528);
            for offset in [0, 12, 24, 48, 60] {
                slots.entry(base + offset).unwrap().seen = true;
            }
            // These records are outside the requested packet grid or range.
            slots.entry(base + 3).unwrap().seen = true;
            slots.entry(base - 3).unwrap().seen = true;
            for count in [4, 177, 178, 256, 257, 1_024] {
                let seen = [0, 12, 24, 48, 60]
                    .into_iter()
                    .filter(|offset| *offset < count * 12)
                    .count() as u64;
                assert_eq!(slots.unseen(base, 12, count), count - seen);
            }
        }
    }
}
