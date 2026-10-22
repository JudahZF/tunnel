//! The table between the frame bridge (which matches MAC records) and the
//! PTP driver (which reads datagrams from its sockets).
//!
//! The bridge publishes an RX timestamp before it gives the frame to
//! Linux, so it is in the table when the PTP driver reads the datagram.
//! The PTP driver finds it by path and PTP fields. A TX timestamp arrives
//! after the frame was sent; the PTP driver polls for it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use tunnel_types::Path;

use super::frame::EventKey;
use super::matcher::Matched;

/// Timestamps per direction that wait to be taken. Above this the oldest
/// is dropped and counted: its datagram did not reach the PTP driver
/// (another domain, a stack drop) or the driver did not ask for it.
pub const CAPACITY: usize = 64;

/// What happened in the table, and what the PTP driver missed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableCounts {
    /// RX timestamps taken by the PTP driver.
    pub rx_taken: u64,
    /// RX timestamps dropped unused.
    pub rx_evicted: u64,
    /// TX timestamps taken.
    pub tx_taken: u64,
    /// TX timestamps dropped unused.
    pub tx_evicted: u64,
    /// Event datagrams that the PTP driver received without a timestamp
    /// (the machine gets none for them).
    pub rx_missing: u64,
    /// Sent event messages whose TX timestamp did not come in time.
    pub tx_missing: u64,
    /// Timestamps of another fabric timeline, refused by the PTP driver.
    pub stale: u64,
    /// Fabric clock commands that the clock refused.
    pub clock_errors: u64,
}

/// A miss that the PTP driver reports into the table's counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    /// [`TableCounts::rx_missing`].
    Rx,
    /// [`TableCounts::tx_missing`].
    Tx,
    /// [`TableCounts::stale`].
    Stale,
    /// [`TableCounts::clock_errors`].
    ClockError,
}

#[derive(Debug, Default)]
struct Table {
    rx: VecDeque<Matched>,
    tx: VecDeque<Matched>,
    counts: TableCounts,
}

/// A shared handle; clones share the table. One bridge per MAC port
/// publishes, the PTP driver takes.
#[derive(Clone, Debug, Default)]
pub struct HardwareTimestamps(Arc<Mutex<Table>>);

impl HardwareTimestamps {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        // A panic in another holder leaves the table consistent: every
        // operation is one push or one removal.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// An RX timestamp from the bridge.
    pub fn publish_rx(&self, matched: Matched) {
        let mut table = self.table();
        if table.rx.len() == CAPACITY {
            table.rx.pop_front();
            table.counts.rx_evicted += 1;
        }
        table.rx.push_back(matched);
    }

    /// A TX timestamp from the bridge.
    pub fn publish_tx(&self, matched: Matched) {
        let mut table = self.table();
        if table.tx.len() == CAPACITY {
            table.tx.pop_front();
            table.counts.tx_evicted += 1;
        }
        table.tx.push_back(matched);
    }

    /// Takes the oldest RX timestamp of the event message `key` on `path`.
    pub fn take_rx(&self, path: Path, key: &EventKey) -> Option<Matched> {
        let mut table = self.table();
        let at = table
            .rx
            .iter()
            .position(|m| m.path == path && m.key == *key)?;
        table.counts.rx_taken += 1;
        table.rx.remove(at)
    }

    /// Takes the oldest TX timestamp of a message this device sent on
    /// `path` with `message_type` and `sequence_id` (the clock machine's
    /// `TxTimestampKey`).
    pub fn take_tx(&self, path: Path, message_type: u8, sequence_id: u16) -> Option<Matched> {
        let mut table = self.table();
        let at = table.tx.iter().position(|m| {
            m.path == path && m.key.message_type == message_type && m.key.sequence_id == sequence_id
        })?;
        table.counts.tx_taken += 1;
        table.tx.remove(at)
    }

    /// Counts a miss of the PTP driver.
    pub fn note(&self, miss: Miss) {
        let counts = &mut self.table().counts;
        match miss {
            Miss::Rx => counts.rx_missing += 1,
            Miss::Tx => counts.tx_missing += 1,
            Miss::Stale => counts.stale += 1,
            Miss::ClockError => counts.clock_errors += 1,
        }
    }

    /// The counters.
    pub fn counts(&self) -> TableCounts {
        self.table().counts
    }
}

#[cfg(test)]
mod tests {
    use tunnel_ptp::PortIdentity;
    use tunnel_types::{DeviceId, PtpTimestamp};

    use super::*;

    fn matched(path: Path, sequence_id: u16, clock: u8) -> Matched {
        Matched {
            path,
            key: EventKey {
                message_type: 0,
                sequence_id,
                source: PortIdentity {
                    clock: DeviceId([clock; 8]),
                    port: 1,
                },
            },
            time: PtpTimestamp::new(5, u32::from(sequence_id)).unwrap(),
            timeline: 1,
            index: u32::from(sequence_id),
        }
    }

    /// The same sequenceId from two masters and on two paths are different
    /// timestamps; each is taken once.
    #[test]
    fn take_matches_path_and_identity() {
        let table = HardwareTimestamps::new();
        table.publish_rx(matched(Path::A, 3, 1));
        table.publish_rx(matched(Path::A, 3, 2));
        table.publish_rx(matched(Path::B, 3, 1));
        let key = matched(Path::A, 3, 2).key;
        assert_eq!(table.take_rx(Path::A, &key), Some(matched(Path::A, 3, 2)));
        assert_eq!(table.take_rx(Path::A, &key), None);
        assert_eq!(
            table.take_rx(Path::B, &matched(Path::B, 3, 1).key),
            Some(matched(Path::B, 3, 1))
        );
        table.publish_tx(matched(Path::A, 9, 1));
        assert_eq!(table.take_tx(Path::A, 1, 9), None, "messageType differs");
        assert!(table.take_tx(Path::A, 0, 9).is_some());
        assert_eq!(table.counts().rx_taken, 2);
        assert_eq!(table.counts().tx_taken, 1);
    }

    #[test]
    fn eviction_is_counted() {
        let table = HardwareTimestamps::new();
        for n in 0..u16::try_from(CAPACITY).unwrap() + 2 {
            table.publish_rx(matched(Path::A, n, 1));
        }
        assert_eq!(table.counts().rx_evicted, 2);
        assert_eq!(table.take_rx(Path::A, &matched(Path::A, 0, 1).key), None);
        assert!(
            table
                .take_rx(Path::A, &matched(Path::A, 2, 1).key)
                .is_some()
        );
    }
}
