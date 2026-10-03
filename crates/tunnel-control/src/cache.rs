//! The duplicate response cache (04-control-protocol.md section 6).

use alloc::vec::Vec;
use core::time::Duration;

use tunnel_types::{Instant, RequestId, SenderId};

use crate::registry::DeadlineClass;

/// How long an entry lives after its response, and after the deadline of
/// an entry that stays in progress ([CTL-33]).
pub const CACHE_HOLD: Duration = Duration::from_secs(10);

/// The state of a cache entry for a request key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheLookup<'a> {
    /// No entry: process the request.
    Miss,
    /// The request is being processed: drop the repeat ([CTL-32]).
    InProgress,
    /// Resend these response bytes, and do not process the request again
    /// ([CTL-32]).
    Stored(&'a [u8]),
}

/// Every entry is in progress, so the cache cannot take the request. The
/// receiver replies `BUSY` and does not cache it ([CTL-34]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("duplicate cache is full of requests in progress")]
pub struct CacheFull;

#[derive(Clone, Debug)]
enum EntryState {
    InProgress { expires: Instant },
    Stored { sent: Instant, datagram: Vec<u8> },
}

#[derive(Clone, Debug)]
struct Entry {
    sender: SenderId,
    request: RequestId,
    state: EntryState,
}

impl Entry {
    fn expires(&self) -> Instant {
        match self.state {
            EntryState::InProgress { expires } => expires,
            EntryState::Stored { sent, .. } => sent.saturating_add(CACHE_HOLD),
        }
    }
}

/// The duplicate response cache of a receiver, keyed by (sender ID, request
/// ID). Implements [CTL-31] to [CTL-34].
///
/// Expired entries are removed lazily, on each call that takes `now`.
#[derive(Clone, Debug)]
pub struct DuplicateCache {
    capacity: usize,
    entries: Vec<Entry>,
}

impl DuplicateCache {
    /// The smallest capacity of a device ([CTL-34]).
    pub const DEVICE_ENTRIES: usize = 32;
    /// The smallest capacity of a master ([CTL-34]).
    pub const MASTER_ENTRIES: usize = 256;

    /// Makes an empty cache that holds `capacity` entries. Use at least
    /// [`Self::DEVICE_ENTRIES`] on a device and [`Self::MASTER_ENTRIES`] on a
    /// master-capable device.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::with_capacity(capacity),
        }
    }

    /// The number of live entries, as of the last call that took `now`.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the cache holds no entry.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn purge(&mut self, now: Instant) {
        self.entries.retain(|entry| now < entry.expires());
    }

    fn position(&self, sender: SenderId, request: RequestId) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.sender == sender && entry.request == request)
    }

    /// Looks up a request key: step 8 of [CTL-20], [CTL-32].
    pub fn lookup(
        &mut self,
        now: Instant,
        sender: SenderId,
        request: RequestId,
    ) -> CacheLookup<'_> {
        self.purge(now);
        match self
            .position(sender, request)
            .map(|i| &self.entries[i].state)
        {
            None => CacheLookup::Miss,
            Some(EntryState::InProgress { .. }) => CacheLookup::InProgress,
            Some(EntryState::Stored { datagram, .. }) => CacheLookup::Stored(datagram),
        }
    }

    /// Creates the "in progress" entry before the receiver processes a
    /// request ([CTL-33]). It expires [`CACHE_HOLD`] after the deadline of
    /// `class`. When the cache is full, the oldest entry with a stored
    /// response makes room ([CTL-34]).
    ///
    /// # Errors
    ///
    /// [`CacheFull`] when every entry is in progress.
    pub fn begin(
        &mut self,
        now: Instant,
        sender: SenderId,
        request: RequestId,
        class: DeadlineClass,
    ) -> Result<(), CacheFull> {
        self.purge(now);
        if let Some(i) = self.position(sender, request) {
            self.entries.swap_remove(i);
        }
        if self.entries.len() >= self.capacity {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| match entry.state {
                    EntryState::Stored { sent, .. } => Some((sent, i)),
                    EntryState::InProgress { .. } => None,
                })
                .min()
                .ok_or(CacheFull)?;
            self.entries.swap_remove(oldest.1);
        }
        self.entries.push(Entry {
            sender,
            request,
            state: EntryState::InProgress {
                expires: now
                    .saturating_add(class.deadline())
                    .saturating_add(CACHE_HOLD),
            },
        });
        Ok(())
    }

    /// Stores the exact response bytes when the receiver sends the response
    /// ([CTL-33]). Returns false when the key has no entry (for example a
    /// request that got `BUSY`); then nothing is stored.
    pub fn store(
        &mut self,
        now: Instant,
        sender: SenderId,
        request: RequestId,
        datagram: Vec<u8>,
    ) -> bool {
        self.purge(now);
        match self.position(sender, request) {
            Some(i) => {
                self.entries[i].state = EntryState::Stored {
                    sent: now,
                    datagram,
                };
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    const SENDER: SenderId = SenderId([2, 0, 0, 0, 0, 0, 0, 1]);

    fn at(ms: u64) -> Instant {
        Instant::from_nanos(ms * 1_000_000)
    }

    /// [CTL-32], [CTL-33]: in progress, then stored, then expired 10 s after
    /// the response.
    #[test]
    fn entry_life() {
        let mut cache = DuplicateCache::new(DuplicateCache::DEVICE_ENTRIES);
        let id = RequestId(7);
        assert_eq!(cache.lookup(at(0), SENDER, id), CacheLookup::Miss);
        cache
            .begin(at(0), SENDER, id, DeadlineClass::Short)
            .unwrap();
        assert_eq!(cache.lookup(at(10), SENDER, id), CacheLookup::InProgress);
        assert!(cache.store(at(100), SENDER, id, vec![1, 2, 3]));
        assert_eq!(
            cache.lookup(at(10_099), SENDER, id),
            CacheLookup::Stored(&[1, 2, 3])
        );
        assert_eq!(cache.lookup(at(10_100), SENDER, id), CacheLookup::Miss);
        assert!(!cache.store(at(10_100), SENDER, id, vec![4]));
    }

    /// [CTL-33]: an entry that stays in progress expires 10 s after the
    /// deadline of its class.
    #[test]
    fn in_progress_expiry() {
        let mut cache = DuplicateCache::new(4);
        cache
            .begin(at(0), SENDER, RequestId(1), DeadlineClass::Long)
            .unwrap();
        assert_eq!(
            cache.lookup(at(14_999), SENDER, RequestId(1)),
            CacheLookup::InProgress
        );
        assert_eq!(
            cache.lookup(at(15_000), SENDER, RequestId(1)),
            CacheLookup::Miss
        );
    }

    /// [CTL-34]: a full cache evicts the oldest stored response; a cache full
    /// of entries in progress refuses the request.
    #[test]
    fn eviction_and_busy() {
        let mut cache = DuplicateCache::new(2);
        cache
            .begin(at(0), SENDER, RequestId(1), DeadlineClass::Short)
            .unwrap();
        cache
            .begin(at(0), SENDER, RequestId(2), DeadlineClass::Short)
            .unwrap();
        assert_eq!(
            cache.begin(at(1), SENDER, RequestId(3), DeadlineClass::Short),
            Err(CacheFull)
        );
        cache.store(at(20), SENDER, RequestId(2), vec![2]);
        cache.store(at(30), SENDER, RequestId(1), vec![1]);
        cache
            .begin(at(40), SENDER, RequestId(3), DeadlineClass::Short)
            .unwrap();
        assert_eq!(
            cache.lookup(at(40), SENDER, RequestId(2)),
            CacheLookup::Miss
        );
        assert_eq!(
            cache.lookup(at(40), SENDER, RequestId(1)),
            CacheLookup::Stored(&[1])
        );
        assert_eq!(cache.len(), 2);
    }
}
