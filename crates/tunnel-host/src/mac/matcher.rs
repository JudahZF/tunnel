//! Sans-IO matching of MAC timestamp records with frames
//! (`fpga/mac/README.md`, "Matching").
//!
//! The cookie of a record is the frame's index on its stream: on RX the
//! position on the PS receive stream, on TX the position among PS frames
//! sent. The frame port reports both indices, so the driver matches by
//! index first and then checks the PTP fields the MAC captured. Nothing is
//! dropped silently: each frame or record that does not match increments
//! one counter.
//!
//! RX order: the MAC pushes a record when it commits the frame to the PS
//! buffer, so a record is in the queue before the PS can read its frame.
//! The bridge drains the RX queue before it reads frames. TX order: the
//! MAC pushes a record after it sends the frame's FCS, so the frame is
//! known first.

use std::collections::VecDeque;

use tunnel_types::{Path, PtpTimestamp};

use super::frame::{EventKey, event_key};
use super::record::TimestampRecord;

/// Records (RX) or frames (TX) that wait for their partner. Above this the
/// oldest is counted and dropped. The MAC queue depth is 16 by default and
/// its 4 KiB PS buffer holds at most 47 event frames.
pub const MAX_WAITING: usize = 64;

/// A frame with its hardware timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Matched {
    /// The MAC's path.
    pub path: Path,
    /// The PTP fields of the frame.
    pub key: EventKey,
    /// The timestamp on the fabric clock.
    pub time: PtpTimestamp,
    /// `ptp_timeline` at capture; the PTP driver uses only records of the
    /// current timeline.
    pub timeline: u64,
    /// The frame index (cookie).
    pub index: u32,
}

/// What happened to frames and records, per direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchCounts {
    /// Event frames with their record.
    pub matched: u64,
    /// Event frames without a record: the MAC queue was full (its lost
    /// counter), timestamps were off, or a flush discarded it.
    pub missing: u64,
    /// Records whose cookie matched a frame whose PTP fields, path or
    /// class differ.
    pub mismatched: u64,
    /// Records with no frame: an index the driver did not see, or a TX
    /// record of a media frame.
    pub orphaned: u64,
    /// Records that the MAC marked out of range ([`TimestampRecord::time`]).
    pub out_of_range: u64,
}

/// `a` is before `b` in the 32-bit wrapping index order.
fn before(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) > u32::MAX / 2
}

/// Checks a record against the frame it belongs to and counts the result.
fn check(
    path: Path,
    record: &TimestampRecord,
    key: EventKey,
    counts: &mut MatchCounts,
) -> Option<Matched> {
    let fields = EventKey {
        message_type: record.message_type,
        sequence_id: record.sequence_id,
        source: record.source,
    };
    if record.path != path || record.media || fields != key {
        counts.mismatched += 1;
        return None;
    }
    let Some(time) = record.time() else {
        counts.out_of_range += 1;
        return None;
    };
    counts.matched += 1;
    Some(Matched {
        path,
        key,
        time,
        timeline: record.timeline,
        index: record.index,
    })
}

/// Matches the RX queue with frames read from the frame port.
#[derive(Debug)]
pub struct RxMatcher {
    path: Path,
    records: VecDeque<TimestampRecord>,
    counts: MatchCounts,
}

impl RxMatcher {
    /// A matcher for the MAC of `path`.
    pub fn new(path: Path) -> Self {
        Self {
            path,
            records: VecDeque::with_capacity(MAX_WAITING),
            counts: MatchCounts::default(),
        }
    }

    /// A record popped from the RX queue, in queue order.
    pub fn record(&mut self, record: TimestampRecord) {
        if self.records.len() == MAX_WAITING {
            self.records.pop_front();
            self.counts.orphaned += 1;
        }
        self.records.push_back(record);
    }

    /// Frame `index` from the frame port. Returns its timestamp when it is
    /// an event frame with a matching record.
    pub fn frame(&mut self, index: u32, frame: &[u8]) -> Option<Matched> {
        while self
            .records
            .front()
            .is_some_and(|record| before(record.index, index))
        {
            self.records.pop_front();
            self.counts.orphaned += 1;
        }
        let record = self
            .records
            .front()
            .is_some_and(|record| record.index == index)
            .then(|| self.records.pop_front())
            .flatten();
        match (event_key(frame), record) {
            (Some(key), Some(record)) => check(self.path, &record, key, &mut self.counts),
            (Some(_), None) => {
                self.counts.missing += 1;
                None
            }
            (None, Some(_)) => {
                self.counts.mismatched += 1;
                None
            }
            (None, None) => None,
        }
    }

    /// The counters.
    pub fn counts(&self) -> MatchCounts {
        self.counts
    }
}

/// Matches frames sent through the frame port with the TX queue.
#[derive(Debug)]
pub struct TxMatcher {
    path: Path,
    sent: VecDeque<(u32, EventKey)>,
    counts: MatchCounts,
}

impl TxMatcher {
    /// A matcher for the MAC of `path`.
    pub fn new(path: Path) -> Self {
        Self {
            path,
            sent: VecDeque::with_capacity(MAX_WAITING),
            counts: MatchCounts::default(),
        }
    }

    /// Frame `index` was given to the frame port.
    pub fn frame(&mut self, index: u32, frame: &[u8]) {
        let Some(key) = event_key(frame) else {
            return;
        };
        if self.sent.len() == MAX_WAITING {
            self.sent.pop_front();
            self.counts.missing += 1;
        }
        self.sent.push_back((index, key));
    }

    /// A record popped from the TX queue. Returns the timestamp of the sent
    /// frame it belongs to.
    pub fn record(&mut self, record: &TimestampRecord) -> Option<Matched> {
        if record.media {
            self.counts.orphaned += 1;
            return None;
        }
        while self
            .sent
            .front()
            .is_some_and(|(index, _)| before(*index, record.index))
        {
            self.sent.pop_front();
            self.counts.missing += 1;
        }
        match self.sent.front() {
            Some(&(index, key)) if index == record.index => {
                self.sent.pop_front();
                check(self.path, record, key, &mut self.counts)
            }
            _ => {
                self.counts.orphaned += 1;
                None
            }
        }
    }

    /// Frames that wait for a record.
    pub fn waiting(&self) -> usize {
        self.sent.len()
    }

    /// The counters.
    pub fn counts(&self) -> MatchCounts {
        self.counts
    }
}

#[cfg(test)]
mod tests {
    use tunnel_ptp::PortIdentity;
    use tunnel_types::DeviceId;

    use super::*;
    use crate::mac::frame::tests::{ptp_message, udp_frame};

    const CLOCK: u64 = 0x0200_00ff_fe00_0001;

    fn sync(sequence_id: u16) -> Vec<u8> {
        udp_frame(None, 319, &ptp_message(0, 2, sequence_id, CLOCK))
    }

    fn record(index: u32, message_type: u8, sequence_id: u16, nanoseconds: u32) -> TimestampRecord {
        TimestampRecord {
            seconds: 1_790_000_037,
            nanoseconds,
            fraction: 0,
            valid: true,
            index,
            media: false,
            sequence_id,
            message_type,
            path: Path::A,
            source: PortIdentity {
                clock: DeviceId(CLOCK.to_be_bytes()),
                port: 1,
            },
            epoch: 1,
            timeline: 2,
        }
    }

    /// A recorded RX sequence: two event frames around an ARP frame, a
    /// lost record (queue full in the MAC), a record whose sequenceId does
    /// not match its frame, and a record for a frame the driver never read.
    #[test]
    fn rx_matches_by_cookie_and_counts_the_rest() {
        let mut rx = RxMatcher::new(Path::A);
        rx.record(record(0, 0, 10, 100));
        rx.record(record(2, 0, 11, 300));
        rx.record(record(4, 0, 99, 500));
        rx.record(record(5, 0, 14, 600));

        let first = rx.frame(0, &sync(10)).expect("frame 0 has its record");
        assert_eq!(first.time, PtpTimestamp::new(1_790_000_037, 100).unwrap());
        assert_eq!((first.index, first.timeline), (0, 2));
        assert_eq!(rx.frame(1, &[0xff; 60]), None);
        assert!(rx.frame(2, &sync(11)).is_some());
        assert_eq!(rx.frame(3, &sync(12)), None, "record lost in the MAC");
        assert_eq!(rx.frame(4, &sync(13)), None, "sequenceId differs");
        // Frame 5 was dropped by the driver; frame 6 has no record either.
        assert_eq!(rx.frame(6, &sync(15)), None);
        assert_eq!(
            rx.counts(),
            MatchCounts {
                matched: 2,
                missing: 2,
                mismatched: 1,
                orphaned: 1,
                out_of_range: 0,
            }
        );
    }

    /// The index wraps at 2^32 without a false orphan or match.
    #[test]
    fn rx_index_wraps() {
        let mut rx = RxMatcher::new(Path::A);
        rx.record(record(u32::MAX, 0, 1, 1));
        rx.record(record(0, 0, 2, 2));
        assert!(rx.frame(u32::MAX, &sync(1)).is_some());
        assert!(rx.frame(0, &sync(2)).is_some());
        assert_eq!(rx.counts().matched, 2);
    }

    /// A record of the other path or of a non-event frame is a mismatch.
    #[test]
    fn rx_checks_path_and_class() {
        let mut rx = RxMatcher::new(Path::A);
        let mut other = record(0, 0, 1, 1);
        other.path = Path::B;
        rx.record(other);
        rx.record(record(1, 0, 2, 2));
        assert_eq!(rx.frame(0, &sync(1)), None);
        assert_eq!(rx.frame(1, &[0; 60]), None);
        assert_eq!(rx.counts().mismatched, 2);
    }

    /// TX: a Sync and a `Delay_Req` sent, the Sync's record lost, a media
    /// record, and a record for a frame not sent by this driver.
    #[test]
    fn tx_matches_sent_frames_and_counts_the_rest() {
        let mut tx = TxMatcher::new(Path::A);
        let delay_req = udp_frame(None, 319, &ptp_message(1, 2, 7, CLOCK));
        tx.frame(0, &sync(6));
        tx.frame(1, &[0; 60]);
        tx.frame(2, &delay_req);
        assert_eq!(tx.waiting(), 2);
        let mut media = record(0, 0, 0, 0);
        media.media = true;
        assert_eq!(tx.record(&media), None);
        let matched = tx.record(&record(2, 1, 7, 88)).expect("Delay_Req record");
        assert_eq!(matched.key.message_type, 1);
        assert_eq!(matched.time.nanoseconds(), 88);
        assert_eq!(tx.record(&record(9, 0, 1, 1)), None);
        assert_eq!(tx.waiting(), 0);
        assert_eq!(
            tx.counts(),
            MatchCounts {
                matched: 1,
                missing: 1,
                mismatched: 0,
                orphaned: 2,
                out_of_range: 0,
            }
        );
    }

    /// A full backlog drops and counts the oldest; nothing grows without
    /// bound.
    #[test]
    fn waiting_is_bounded() {
        let mut rx = RxMatcher::new(Path::A);
        let mut tx = TxMatcher::new(Path::A);
        for index in 0..u32::try_from(MAX_WAITING).unwrap() + 3 {
            rx.record(record(index, 0, 1, 1));
            tx.frame(index, &sync(1));
        }
        assert_eq!(rx.counts().orphaned, 3);
        assert_eq!(tx.counts().missing, 3);
        assert_eq!(tx.waiting(), MAX_WAITING);
    }

    /// A record that the MAC marked out of range is counted, not used.
    #[test]
    fn out_of_range_is_counted() {
        let mut rx = RxMatcher::new(Path::A);
        let mut wrapped = record(0, 0, 1, 1);
        wrapped.valid = false;
        wrapped.seconds = PtpTimestamp::MAX_SECONDS;
        rx.record(wrapped);
        assert_eq!(rx.frame(0, &sync(1)), None);
        assert_eq!(rx.counts().out_of_range, 1);
    }
}
