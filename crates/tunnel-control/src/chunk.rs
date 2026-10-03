//! Chunked transfer of values larger than one datagram
//! (04-control-protocol.md section 9).
//!
//! - Chunked read (`ReadEndpoints`, `ReadTable`, Query): [`read_chunk`] on
//!   the responder, [`ChunkedRead`] on the reader.
//! - Chunked write (Stage): [`StageWriter`] on the master,
//!   [`StageAssembler`] on the device.

use alloc::vec::Vec;

use tunnel_types::constants::MAX_CHUNK_DATA;
use tunnel_types::{ErrorCode, Stage, StageChanges, TxnId, cbor};

use crate::body::{Chunk, ReadRequest, StageAck};

/// Why a reader or the master rejects a chunk or an acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ChunkError {
    /// The offset is not the next expected one.
    #[error("unexpected offset")]
    Offset,
    /// The data length is not `min(1024, total - offset)` ([CTL-40]).
    #[error("unexpected data length")]
    Length,
    /// The snapshot differs from the first chunk's ([CTL-42]).
    #[error("snapshot changed")]
    Snapshot,
    /// The total length differs from the first chunk's.
    #[error("total length changed")]
    Total,
    /// The value is larger than the reader accepts, or than a `u32` length.
    #[error("value is too large")]
    TooLarge,
    /// The acknowledgement names another transaction.
    #[error("acknowledgement for another transaction")]
    Txn,
}

/// The most data bytes in one chunk ([CTL-39]).
const MAX_CHUNK: u32 = 1024;
const _: () = assert!(MAX_CHUNK as usize == MAX_CHUNK_DATA);

/// The data length of the chunk at `offset` of a `total`-byte value:
/// `min(1024, total - offset)` ([CTL-40]). `offset` is at most `total`.
fn chunk_len(total: u32, offset: u32) -> u32 {
    (total - offset).min(MAX_CHUNK)
}

/// Answers one read of a chunked value on the responder: [CTL-40],
/// [CTL-42], [CTL-43]. `value` is the deterministic encoding of the value
/// ([CTL-39], [CTL-44]); `snapshot` is its current snapshot counter
/// ([CTL-41]).
///
/// A read with no snapshot and an offset above 0 is served: 04 gives the
/// responder no rule for it, and the reader checks the snapshot of each
/// chunk.
///
/// # Errors
///
/// `SNAPSHOT_CHANGED` when the read carries another snapshot, `BAD_CHUNK`
/// when the offset is past the end, and `TOO_LARGE` when the value is longer
/// than a `u32` length.
pub fn read_chunk(value: &[u8], snapshot: u32, read: ReadRequest) -> Result<Chunk, ErrorCode> {
    if read.snapshot.is_some_and(|s| s != snapshot) {
        return Err(ErrorCode::SnapshotChanged);
    }
    let total = u32::try_from(value.len()).map_err(|_| ErrorCode::TooLarge)?;
    if read.offset > total {
        return Err(ErrorCode::BadChunk);
    }
    let start = read.offset as usize;
    let end = start + chunk_len(total, read.offset) as usize;
    Ok(Chunk {
        snapshot,
        total,
        offset: read.offset,
        data: value[start..end].to_vec(),
    })
}

/// The result of a chunk that [`ChunkedRead`] accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadProgress {
    /// Send this read next.
    Next(ReadRequest),
    /// The read is complete: the whole encoded value ([CTL-43]).
    Done(Vec<u8>),
}

/// The reader side of one chunked read: [CTL-40], [CTL-42], [CTL-43]. The
/// caller sends one read at a time ([CTL-25], [CTL-42]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkedRead {
    max_len: u32,
    first: Option<(u32, u32)>,
    data: Vec<u8>,
}

impl ChunkedRead {
    /// Starts a read of a value of at most `max_len` bytes.
    pub fn new(max_len: u32) -> Self {
        Self {
            max_len,
            first: None,
            data: Vec::new(),
        }
    }

    /// The read to send now: offset 0 and no snapshot at first, then the
    /// next offset with the snapshot of the first chunk.
    pub fn request(&self) -> ReadRequest {
        ReadRequest {
            offset: self.offset(),
            snapshot: self.first.map(|(snapshot, _)| snapshot),
        }
    }

    fn offset(&self) -> u32 {
        // `data` never holds more than `max_len` bytes, a `u32`.
        u32::try_from(self.data.len()).unwrap_or(u32::MAX)
    }

    /// Starts again at offset 0, after `SNAPSHOT_CHANGED` ([CTL-42]).
    pub fn restart(&mut self) {
        self.first = None;
        self.data.clear();
    }

    /// Takes the chunk that answers [`Self::request`].
    ///
    /// # Errors
    ///
    /// [`ChunkError`] when the chunk does not fit the read. The read then
    /// restarts at offset 0.
    pub fn on_chunk(&mut self, chunk: &Chunk) -> Result<ReadProgress, ChunkError> {
        let result = self.accept(chunk);
        if result.is_err() {
            self.restart();
        }
        result
    }

    fn accept(&mut self, chunk: &Chunk) -> Result<ReadProgress, ChunkError> {
        let offset = self.offset();
        if chunk.offset != offset {
            return Err(ChunkError::Offset);
        }
        match self.first {
            None if chunk.total > self.max_len => return Err(ChunkError::TooLarge),
            None => self.first = Some((chunk.snapshot, chunk.total)),
            Some((snapshot, _)) if snapshot != chunk.snapshot => return Err(ChunkError::Snapshot),
            Some((_, total)) if total != chunk.total => return Err(ChunkError::Total),
            Some(_) => {}
        }
        if chunk.data.len() != chunk_len(chunk.total, offset) as usize {
            return Err(ChunkError::Length);
        }
        self.data.extend_from_slice(&chunk.data);
        if self.data.len() == chunk.total as usize {
            self.first = None;
            Ok(ReadProgress::Done(core::mem::take(&mut self.data)))
        } else {
            Ok(ReadProgress::Next(self.request()))
        }
    }
}

/// The result of a `StageAck` that [`StageWriter`] accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteProgress {
    /// Send this chunk next.
    Next(Stage),
    /// The device has validated and staged the transaction: the ack's next
    /// offset equals the total.
    Staged,
}

/// The master side of a chunked write of one `stage-changes` to one device:
/// [CTL-45]. It sends the next chunk only after the `StageAck` of the last
/// one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageWriter {
    txn: TxnId,
    encoded: Vec<u8>,
    offset: u32,
}

impl StageWriter {
    /// Encodes `changes` deterministically for transaction `txn` ([CTL-39]).
    ///
    /// # Errors
    ///
    /// [`ChunkError::TooLarge`] when the encoding is longer than a `u32`
    /// length.
    pub fn new(txn: TxnId, changes: &StageChanges) -> Result<Self, ChunkError> {
        let encoded = cbor::encode(changes);
        u32::try_from(encoded.len()).map_err(|_| ChunkError::TooLarge)?;
        Ok(Self {
            txn,
            encoded,
            offset: 0,
        })
    }

    fn total(&self) -> u32 {
        // Checked in `new`.
        u32::try_from(self.encoded.len()).unwrap_or(u32::MAX)
    }

    /// The chunk to send now. Its offset is 0 at first.
    pub fn chunk(&self) -> Stage {
        let total = self.total();
        let start = self.offset as usize;
        let end = start + chunk_len(total, self.offset) as usize;
        Stage {
            txn: self.txn,
            total,
            offset: self.offset,
            data: self.encoded[start..end].to_vec(),
        }
    }

    /// Takes the `StageAck` of the last chunk.
    ///
    /// # Errors
    ///
    /// [`ChunkError::Txn`] for another transaction, and
    /// [`ChunkError::Offset`] when the next offset is not the end of the
    /// last chunk. The master then cancels the transaction (ROUTE-48).
    pub fn on_ack(&mut self, ack: &StageAck) -> Result<WriteProgress, ChunkError> {
        if ack.txn != self.txn {
            return Err(ChunkError::Txn);
        }
        let total = self.total();
        let next = self.offset + chunk_len(total, self.offset);
        if ack.next != next {
            return Err(ChunkError::Offset);
        }
        if next == total {
            Ok(WriteProgress::Staged)
        } else {
            self.offset = next;
            Ok(WriteProgress::Next(self.chunk()))
        }
    }
}

/// The result of a Stage chunk that [`StageAssembler`] accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageProgress {
    /// More chunks follow: reply this `StageAck`.
    Partial(StageAck),
    /// The last chunk arrived. Decode and validate `encoded` (ROUTE-52),
    /// then reply `StageAck` with `next` = its length, or an Error.
    Complete {
        /// The transaction.
        txn: TxnId,
        /// The whole encoded `stage-changes`.
        encoded: Vec<u8>,
    },
}

/// The device side of a chunked write: reassembles the Stage chunks of one
/// transaction. Implements [CTL-46] and [CTL-47].
///
/// The device state machine of ROUTE-51 stays with the caller: it checks
/// for a stale transaction (`STALE_TXN`) and for the `COMMIT_WAIT` state
/// (`BUSY`) before it passes a chunk here, and calls [`Self::clear`] on
/// Cancel, on expiry and on a master change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StageAssembler {
    receiving: Option<(TxnId, u32)>,
    data: Vec<u8>,
}

impl StageAssembler {
    /// The transaction being received, if any.
    pub fn txn(&self) -> Option<TxnId> {
        self.receiving.map(|(txn, _)| txn)
    }

    /// Discards the transaction being received.
    pub fn clear(&mut self) {
        self.receiving = None;
        self.data.clear();
    }

    /// Takes one Stage chunk. A chunk with offset 0 starts a transaction and
    /// discards the one being received. `capacity` is the largest encoded
    /// `stage-changes` that the device can hold; it must allow a value that
    /// replaces the full table at the declared limits ([CTL-47]).
    ///
    /// # Errors
    ///
    /// `TOO_LARGE` on a first chunk whose total is above `capacity`
    /// ([CTL-47]); `BAD_CHUNK` when the offset is not the next expected
    /// offset of the transaction, when the total changes, or when the data
    /// goes past the total ([CTL-46]). Nothing changes on an error.
    pub fn receive(&mut self, stage: &Stage, capacity: u32) -> Result<StageProgress, ErrorCode> {
        let end = stage
            .offset
            .checked_add(u32::try_from(stage.data.len()).map_err(|_| ErrorCode::BadChunk)?)
            .filter(|&end| end <= stage.total)
            .ok_or(ErrorCode::BadChunk)?;
        if stage.offset == 0 {
            if stage.total > capacity {
                return Err(ErrorCode::TooLarge);
            }
            self.clear();
            self.receiving = Some((stage.txn, stage.total));
        } else if self.receiving != Some((stage.txn, stage.total))
            || stage.offset as usize != self.data.len()
        {
            return Err(ErrorCode::BadChunk);
        }
        self.data.extend_from_slice(&stage.data);
        if end == stage.total {
            self.receiving = None;
            Ok(StageProgress::Complete {
                txn: stage.txn,
                encoded: core::mem::take(&mut self.data),
            })
        } else {
            Ok(StageProgress::Partial(StageAck {
                txn: stage.txn,
                next: end,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn value(len: usize) -> Vec<u8> {
        (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
    }

    /// [CTL-40] to [CTL-43]: a 2500-byte value reads as 1024 + 1024 + 452,
    /// and the pages join to give the value.
    #[test]
    fn chunked_read_round_trip() {
        let value = value(2500);
        let mut reader = ChunkedRead::new(4096);
        assert_eq!(
            reader.request(),
            ReadRequest {
                offset: 0,
                snapshot: None
            }
        );
        let mut lengths = Vec::new();
        let done = loop {
            let chunk = read_chunk(&value, 9, reader.request()).unwrap();
            lengths.push(chunk.data.len());
            match reader.on_chunk(&chunk).unwrap() {
                ReadProgress::Next(next) => assert_eq!(next.snapshot, Some(9)),
                ReadProgress::Done(done) => break done,
            }
        };
        assert_eq!(lengths, [1024, 1024, 452]);
        assert_eq!(done, value);
    }

    /// [CTL-42], [CTL-43]: the responder's errors, and an empty last chunk
    /// at offset = total.
    #[test]
    fn read_chunk_errors() {
        let value = value(10);
        let read = |offset, snapshot| ReadRequest { offset, snapshot };
        assert_eq!(
            read_chunk(&value, 2, read(0, Some(1))),
            Err(ErrorCode::SnapshotChanged)
        );
        assert_eq!(
            read_chunk(&value, 2, read(11, Some(2))),
            Err(ErrorCode::BadChunk)
        );
        assert_eq!(read_chunk(&value, 2, read(10, Some(2))).unwrap().data, []);
        assert_eq!(read_chunk(&[], 0, read(0, None)).unwrap().total, 0);
    }

    /// The reader rejects a chunk that does not fit, and restarts at 0.
    #[test]
    fn reader_checks_chunks() {
        let value = value(2000);
        let first = read_chunk(&value, 1, ReadRequest::default()).unwrap();
        let mut reader = ChunkedRead::new(1999);
        assert_eq!(reader.on_chunk(&first), Err(ChunkError::TooLarge));

        let mut reader = ChunkedRead::new(4096);
        reader.on_chunk(&first).unwrap();
        let mut second = read_chunk(&value, 1, reader.request()).unwrap();
        second.snapshot = 2;
        assert_eq!(reader.on_chunk(&second), Err(ChunkError::Snapshot));
        assert_eq!(reader.request(), ReadRequest::default());

        let mut short = first.clone();
        short.data.pop();
        assert_eq!(reader.on_chunk(&short), Err(ChunkError::Length));
        let mut skipped = first;
        skipped.offset = 1024;
        assert_eq!(reader.on_chunk(&skipped), Err(ChunkError::Offset));

        let empty = read_chunk(&[], 5, ReadRequest::default()).unwrap();
        assert_eq!(reader.on_chunk(&empty), Ok(ReadProgress::Done(vec![])));
    }

    /// [CTL-45] to [CTL-47]: the master's chunks reassemble on the device,
    /// one ack at a time.
    #[test]
    fn chunked_write_round_trip() {
        use tunnel_types::{Change, EndpointId};
        let changes = StageChanges(
            (0..120u8)
                .map(|i| Change::SetActive(EndpointId([i; 16]), i % 2 == 0))
                .collect(),
        );
        let encoded = cbor::encode(&changes);
        assert!(encoded.len() > 2 * MAX_CHUNK_DATA);

        let txn = TxnId(3);
        let mut writer = StageWriter::new(txn, &changes).unwrap();
        let mut device = StageAssembler::default();
        let mut stage = writer.chunk();
        let staged = loop {
            match device.receive(&stage, 4096).unwrap() {
                StageProgress::Partial(ack) => match writer.on_ack(&ack).unwrap() {
                    WriteProgress::Next(next) => stage = next,
                    WriteProgress::Staged => unreachable!("partial ack before the end"),
                },
                StageProgress::Complete { txn: done, encoded } => {
                    assert_eq!(done, txn);
                    let ack = StageAck {
                        txn,
                        next: stage.total,
                    };
                    assert_eq!(writer.on_ack(&ack), Ok(WriteProgress::Staged));
                    break encoded;
                }
            }
        };
        assert_eq!(staged, encoded);
        assert_eq!(
            writer.on_ack(&StageAck {
                txn: TxnId(4),
                next: 0
            }),
            Err(ChunkError::Txn)
        );
    }

    /// CT-CTL-09: an offset that skips ahead and data past the total get
    /// `BAD_CHUNK`; a total above the capacity gets `TOO_LARGE` on the first
    /// chunk. Errors change nothing.
    #[test]
    fn assembler_errors() {
        let stage = |offset: u32, total: u32, len: usize| Stage {
            txn: TxnId(1),
            total,
            offset,
            data: vec![0xaa; len],
        };
        let mut device = StageAssembler::default();
        assert_eq!(
            device.receive(&stage(0, 5000, 1024), 4096),
            Err(ErrorCode::TooLarge)
        );
        assert_eq!(device.txn(), None);
        assert_eq!(
            device.receive(&stage(0, 100, 101), 4096),
            Err(ErrorCode::BadChunk)
        );

        assert!(matches!(
            device.receive(&stage(0, 2000, 1024), 4096),
            Ok(StageProgress::Partial(StageAck { next: 1024, .. }))
        ));
        assert_eq!(
            device.receive(&stage(1500, 2000, 100), 4096),
            Err(ErrorCode::BadChunk)
        );
        assert_eq!(
            device.receive(&stage(1024, 2000, 977), 4096),
            Err(ErrorCode::BadChunk)
        );
        assert_eq!(
            device.receive(&stage(1024, 2001, 976), 4096),
            Err(ErrorCode::BadChunk)
        );
        let mut other = stage(1024, 2000, 976);
        other.txn = TxnId(2);
        assert_eq!(device.receive(&other, 4096), Err(ErrorCode::BadChunk));
        assert!(matches!(
            device.receive(&stage(1024, 2000, 976), 4096),
            Ok(StageProgress::Complete { encoded, .. }) if encoded.len() == 2000
        ));
    }
}
