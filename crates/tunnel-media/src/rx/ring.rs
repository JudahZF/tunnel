//! The receive ring of one RX flow: raw sample frames indexed by media time.

use alloc::vec;
use alloc::vec::Vec;

use tunnel_types::constants::BYTES_PER_SAMPLE;

/// The smallest memory page of the targets: [`SampleRing::reserve`] writes
/// one byte in each.
const PAGE: usize = 4_096;

/// Returns `value mod len` as an index. `len` is not 0.
pub(super) fn ring_index(value: u64, len: usize) -> usize {
    let len = u64::try_from(len).unwrap_or(u64::MAX);
    // The remainder is below `len`, which came from a usize.
    let index = if len.is_power_of_two() {
        value & (len - 1)
    } else {
        value % len
    };
    usize::try_from(index).unwrap_or_default()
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
        // A mask replaces division on targets without a hardware divider.
        let frames = frames
            .max(self.tags.len())
            .max(1)
            .checked_next_power_of_two()
            .expect("sample ring capacity exceeds usize");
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

    /// The words of sample frame `time`, or `None` if the ring does not
    /// hold it. One lookup serves all map entries of a presentation.
    pub(super) fn frame(&self, time: u64) -> Option<&[[u8; BYTES_PER_SAMPLE]]> {
        if self.tags.is_empty() {
            return None;
        }
        let index = ring_index(time, self.tags.len());
        if *self.tags.get(index)? != Some(time) {
            return None;
        }
        let start = index * self.stride;
        let frame = self.data.get(start..start + self.stride)?;
        Some(frame.as_chunks::<BYTES_PER_SAMPLE>().0)
    }

    /// Forgets every frame ([TIME-36]).
    pub(super) fn clear(&mut self) {
        self.tags.fill(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::Sample;

    #[test]
    fn frame_words_keep_time_tags_and_position_bounds_across_wraps() {
        let values = [
            Sample::MIN,
            Sample::MAX,
            Sample::ZERO,
            Sample::new(-1).unwrap(),
            Sample::new(1).unwrap(),
            Sample::new(12345).unwrap(),
        ];
        let payload: Vec<_> = values
            .iter()
            .flat_map(|sample| sample.to_be_bytes())
            .collect();
        for base in [u64::from(u32::MAX) - 1, 171_840_000_000_000] {
            let mut ring = SampleRing::default();
            assert!(ring.frame(base).is_none());
            ring.reserve(3, 2);
            assert_eq!(ring.tags.len(), 4);
            ring.write(base, 6, &payload);
            for offset in 0..3 {
                let frame = ring.frame(base + offset as u64).unwrap();
                assert_eq!(frame.len(), 2);
                assert_eq!(
                    frame
                        .iter()
                        .map(|word| Sample::from_be_bytes(*word))
                        .collect::<Vec<_>>(),
                    values[offset * 2..offset * 2 + 2]
                );
                assert!(frame.get(2).is_none());
            }
            ring.reserve(5, 3);
            assert_eq!(ring.tags.len(), 8);
            for offset in 0..3 {
                let frame = ring.frame(base + offset as u64).unwrap();
                assert_eq!(Sample::from_be_bytes(frame[0]), values[offset * 2]);
                assert_eq!(Sample::from_be_bytes(frame[1]), values[offset * 2 + 1]);
            }
            assert!(ring.frame(base + 8).is_none());
            ring.write(base + 8, 6, &payload[..6]);
            assert!(ring.frame(base).is_none());
            assert_eq!(ring.frame(base + 8).unwrap()[0], Sample::MIN.to_be_bytes());
            ring.clear();
            assert!(ring.frame(base + 1).is_none());
            assert!(ring.frame(base + 8).is_none());
        }
    }

    #[test]
    fn indices_match_remainders_for_masked_and_general_capacities() {
        for len in [1, 3, 4, 169, 240, 256] {
            for time in [
                0,
                1,
                239,
                240,
                u64::from(u32::MAX),
                171_840_000_000_000,
                u64::MAX,
            ] {
                assert_eq!(ring_index(time, len) as u64, time % len as u64);
            }
        }
    }
}
