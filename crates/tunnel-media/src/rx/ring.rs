//! The receive ring of one RX flow: raw sample frames indexed by media time.

use alloc::vec;
use alloc::vec::Vec;

use tunnel_types::constants::BYTES_PER_SAMPLE;

use crate::sample::Sample;

/// The smallest memory page of the targets: [`SampleRing::reserve`] writes
/// one byte in each.
const PAGE: usize = 4_096;

/// Returns `value mod len` as an index. `len` is not 0.
pub(super) fn ring_index(value: u64, len: usize) -> usize {
    let len = u64::try_from(len).unwrap_or(u64::MAX);
    // The remainder is below `len`, which came from a usize.
    usize::try_from(value % len).unwrap_or_default()
}

/// Sample frames of one flow. Frame `t mod frames` holds flow sample `t`
/// for every flow position, as the 3-byte words of the payload.
///
/// Each frame has a tag with its media time, so a read never returns a
/// sample of another time: a frame that a later packet overwrote reads as
/// missing.
#[derive(Debug, Default)]
pub(super) struct SampleRing {
    /// Bytes per frame: 3 × the largest channel count of the held maps.
    stride: usize,
    /// The media time of each frame, or `None` when empty.
    tags: Vec<Option<u64>>,
    data: Vec<u8>,
}

impl SampleRing {
    /// Makes the ring hold at least `frames` frames of `channels` channels.
    /// Keeps the frames it holds. Allocates only when it grows.
    ///
    /// New memory is zeroed by the allocator, which on most systems maps
    /// its pages only at their first write. A write to each page here makes
    /// that happen now, off the real-time path, and not as page faults in
    /// the first cycles of the network thread ([PROF-36]).
    pub(super) fn reserve(&mut self, frames: usize, channels: u16) {
        let stride = BYTES_PER_SAMPLE * usize::from(channels);
        if frames <= self.tags.len() && stride <= self.stride {
            return;
        }
        let frames = frames.max(self.tags.len()).max(1);
        let stride = stride.max(self.stride);
        let mut grown = Self {
            stride,
            tags: vec![None; frames],
            data: vec![0; frames * stride],
        };
        for byte in grown.data.iter_mut().step_by(PAGE) {
            // `black_box` keeps the compiler from removing a write of the
            // value that the memory already holds.
            *core::hint::black_box(byte) = 0;
        }
        for (index, tag) in self.tags.iter().enumerate() {
            if let (Some(time), Some(frame)) = (
                tag,
                self.data
                    .get(index * self.stride..(index + 1) * self.stride),
            ) {
                grown.write_frame(*time, frame);
            }
        }
        *self = grown;
    }

    /// Stores one frame of sample `time`.
    fn write_frame(&mut self, time: u64, frame: &[u8]) {
        let index = ring_index(time, self.tags.len());
        let start = index * self.stride;
        if let (Some(tag), Some(slot)) = (
            self.tags.get_mut(index),
            self.data.get_mut(start..start + frame.len()),
        ) {
            *tag = Some(time);
            slot.copy_from_slice(frame);
        }
    }

    /// Stores the payload of an accepted packet with timestamp `timestamp`:
    /// N frames of `frame_len` bytes. The caller has checked that
    /// `timestamp + N` fits in 64 bits.
    pub(super) fn write(&mut self, timestamp: u64, frame_len: usize, payload: &[u8]) {
        if frame_len == 0 || frame_len > self.stride {
            return;
        }
        // The chunks come first, so the time range stops at timestamp + N.
        for (frame, time) in payload.chunks_exact(frame_len).zip(timestamp..) {
            self.write_frame(time, frame);
        }
    }

    /// Returns flow sample `time` at flow position `position`, or `None` if
    /// the ring does not hold it.
    pub(super) fn read(&self, time: u64, position: u16) -> Option<Sample> {
        if self.tags.is_empty() {
            return None;
        }
        let index = ring_index(time, self.tags.len());
        if *self.tags.get(index)? != Some(time) {
            return None;
        }
        let start = index * self.stride + BYTES_PER_SAMPLE * usize::from(position);
        let word = self.data.get(start..start + BYTES_PER_SAMPLE)?;
        word.try_into().ok().map(Sample::from_be_bytes)
    }

    /// Forgets every frame ([TIME-36]).
    pub(super) fn clear(&mut self) {
        self.tags.fill(None);
    }
}
