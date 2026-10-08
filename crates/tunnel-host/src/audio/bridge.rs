//! A bridge between the network thread and an app that has its own audio
//! thread, for example a sound card (09 section 4.6).
//!
//! [`BridgeApp`] runs on the network thread. In each cycle it writes what
//! the capture endpoint (a sink of the device) presents into the capture
//! ring, and fills the playback endpoint (a source of the device) from the
//! playback ring. The app's audio thread holds the other ends:
//! [`CaptureReader`] and [`PlaybackWriter`].
//!
//! Both rings are indexed by media time, so the threads share no read or
//! write position and need no handshake. The app reads the frames of the
//! media times that its own cycle covers, and writes each frame that the
//! network sends at the media time that it chooses. A frame that is not in
//! the ring when a side needs it reads as zero ([TIME-48]) and is counted
//! in [`BridgeStats`].
//!
//! The samples are atomics with relaxed access: the hot path has no lock,
//! no allocation and no system call ([PROF-36]), and every page is touched
//! when the bridge is made.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering, fence};

use tunnel_types::MediaTime;

use super::{AudioApp, Block, MAX_FRAMES};

/// Interleaved frames indexed by media time: one writer, one reader.
///
/// The frames from `start` to `end` − 1 form the current run: the writer
/// wrote them in order. A write that does not continue the run (the app or
/// the network moved to a new place on the timeline) starts a new one. A
/// reader gets only frames of the current run that the writer has not
/// overwritten.
#[derive(Debug)]
struct Ring {
    channels: usize,
    /// The capacity in frames, less one: the capacity is a power of two.
    mask: u64,
    samples: Box<[AtomicI32]>,
    /// A sequence lock on new runs: odd while `start` changes.
    run: AtomicU64,
    start: AtomicU64,
    end: AtomicU64,
    /// The end of the write in progress: its frames can overwrite older
    /// frames before `end` moves.
    claim: AtomicU64,
}

impl Ring {
    /// A ring of at least `frames` frames, rounded up to a power of two.
    fn new(channels: u16, frames: usize) -> Self {
        let frames = frames.max(1).next_power_of_two();
        let channels = usize::from(channels);
        Self {
            channels,
            mask: u64::try_from(frames - 1).unwrap_or(u64::MAX),
            // Collecting stores every zero: it touches every page.
            samples: (0..frames * channels).map(|_| AtomicI32::new(0)).collect(),
            run: AtomicU64::new(0),
            start: AtomicU64::new(0),
            end: AtomicU64::new(0),
            claim: AtomicU64::new(0),
        }
    }

    fn capacity(&self) -> u64 {
        self.mask + 1
    }

    /// The index of the first sample of the frame at media time `time`.
    fn slot(&self, time: u64) -> usize {
        usize::try_from(time & self.mask).unwrap_or_default() * self.channels
    }

    /// Writes interleaved `samples` from media time `at`. Only the writer
    /// calls it. Writes at most the ring's capacity.
    fn write(&self, at: MediaTime, samples: &[i32]) {
        let frames = (samples.len() / self.channels)
            .min(usize::try_from(self.capacity()).unwrap_or(usize::MAX));
        let end =
            at.0.saturating_add(u64::try_from(frames).unwrap_or(u64::MAX));
        let run = self.run.load(Ordering::Relaxed);
        let new_run = at.0 != self.end.load(Ordering::Relaxed);
        if new_run {
            self.run.store(run.wrapping_add(1), Ordering::Relaxed);
            fence(Ordering::Release);
            self.start.store(at.0, Ordering::Relaxed);
        }
        self.claim.store(end, Ordering::Relaxed);
        fence(Ordering::Release);
        for (time, frame) in (at.0..).zip(samples.chunks_exact(self.channels).take(frames)) {
            let slot = self.slot(time);
            for (atomic, sample) in self.samples[slot..slot + self.channels].iter().zip(frame) {
                atomic.store(*sample, Ordering::Relaxed);
            }
        }
        self.end.store(end, Ordering::Release);
        if new_run {
            self.run.store(run.wrapping_add(2), Ordering::Release);
        }
    }

    /// Reads interleaved frames from media time `at` into `out`. Only the
    /// reader calls it. A frame that is not in the current run, or that the
    /// writer overwrote, reads as zeros. Returns the number of such frames.
    fn read(&self, at: MediaTime, out: &mut [i32]) -> u64 {
        let frames = u64::try_from(out.len() / self.channels).unwrap_or(u64::MAX);
        let run = self.run.load(Ordering::Acquire);
        let start = self.start.load(Ordering::Relaxed);
        let end = self.end.load(Ordering::Acquire);
        let from = at.0.max(start).max(end.saturating_sub(self.capacity()));
        let to = at.0.saturating_add(frames).min(end);
        out.fill(0);
        if run & 1 == 1 || from >= to {
            return frames;
        }
        let first = usize::try_from(from - at.0).unwrap_or_default() * self.channels;
        let outs = out[first..].chunks_exact_mut(self.channels);
        for (time, frame) in (from..to).zip(outs) {
            let slot = self.slot(time);
            for (sample, atomic) in frame
                .iter_mut()
                .zip(&self.samples[slot..slot + self.channels])
            {
                *sample = atomic.load(Ordering::Relaxed);
            }
        }
        fence(Ordering::Acquire);
        let overwritten = self.claim.load(Ordering::Relaxed) > from.saturating_add(self.capacity());
        if overwritten || self.run.load(Ordering::Relaxed) != run {
            out.fill(0);
            return frames;
        }
        frames - (to - from)
    }
}

/// The write end of a ring.
#[derive(Debug)]
struct RingWriter(Arc<Ring>);

/// The read end of a ring.
#[derive(Debug)]
struct RingReader(Arc<Ring>);

/// A ring and its two ends.
fn ring(channels: u16, frames: usize) -> (RingWriter, RingReader) {
    let ring = Arc::new(Ring::new(channels, frames));
    (RingWriter(Arc::clone(&ring)), RingReader(ring))
}

/// One endpoint that the bridge carries: its position in the device's
/// endpoint declarations and its channel count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeEndpoint {
    /// The position in `DeviceConfig::endpoints`.
    pub position: usize,
    /// The channel count of the endpoint.
    pub channels: u16,
}

/// Frames that a side needed and the ring did not have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    /// Capture frames that the app read before the network presented them,
    /// or after they were overwritten.
    pub capture_missing: u64,
    /// Playback frames that the network sent before the app wrote them: it
    /// sent zeros. While the app does not run, every frame counts.
    pub playback_missing: u64,
}

#[derive(Debug, Default)]
struct Counters {
    capture_missing: AtomicU64,
    playback_missing: AtomicU64,
}

/// A reader of the bridge's counters, for any thread.
#[derive(Clone, Debug)]
pub struct BridgeCounters(Arc<Counters>);

impl BridgeCounters {
    /// The counts since the bridge was made.
    pub fn read(&self) -> BridgeStats {
        BridgeStats {
            capture_missing: self.0.capture_missing.load(Ordering::Relaxed),
            playback_missing: self.0.playback_missing.load(Ordering::Relaxed),
        }
    }
}

/// The app's reader of the capture ring: the network's audio.
#[derive(Debug)]
pub struct CaptureReader {
    ring: RingReader,
    channels: u16,
    counters: Arc<Counters>,
}

impl CaptureReader {
    /// The channel count: the frames are interleaved.
    pub const fn channels(&self) -> u16 {
        self.channels
    }

    /// Reads interleaved frames with presentation times from `at` into
    /// `out`. A frame that the network has not presented reads as zeros.
    /// Returns the number of such frames. Real-time safe.
    pub fn read(&self, at: MediaTime, out: &mut [i32]) -> u64 {
        let missing = self.ring.0.read(at, out);
        self.counters
            .capture_missing
            .fetch_add(missing, Ordering::Relaxed);
        missing
    }
}

/// The app's writer of the playback ring: the audio for the network.
#[derive(Debug)]
pub struct PlaybackWriter {
    ring: RingWriter,
    channels: u16,
}

impl PlaybackWriter {
    /// The channel count: the frames are interleaved.
    pub const fn channels(&self) -> u16 {
        self.channels
    }

    /// Writes interleaved frames that the network sends with media
    /// timestamps from `at`. Real-time safe.
    pub fn write(&self, at: MediaTime, samples: &[i32]) {
        self.ring.0.write(at, samples);
    }
}

/// The app's ends of a bridge.
#[derive(Debug)]
pub struct BridgePort {
    /// The capture ring, when the bridge has a capture endpoint.
    pub capture: Option<CaptureReader>,
    /// The playback ring, when the bridge has a playback endpoint.
    pub playback: Option<PlaybackWriter>,
    /// The counters of both rings.
    pub counters: BridgeCounters,
}

/// One endpoint on the network thread's side.
#[derive(Debug)]
struct Side<R> {
    position: usize,
    channels: u16,
    ring: R,
}

/// The network thread's side of a bridge.
#[derive(Debug)]
pub struct BridgeApp {
    capture: Option<Side<RingWriter>>,
    playback: Option<Side<RingReader>>,
    /// One cycle of interleaved frames.
    scratch: Vec<i32>,
    counters: Arc<Counters>,
}

/// Makes a bridge whose rings hold at least `frames` frames each: the
/// device's sink endpoint `capture` goes to the app, and the app's audio
/// goes to its source endpoint `playback`.
///
/// `frames` must cover the app's cycle and its offset from the network
/// cycle, with room to spare: a reader gets only frames that are less than
/// one capacity old.
pub fn bridge(
    capture: Option<BridgeEndpoint>,
    playback: Option<BridgeEndpoint>,
    frames: usize,
) -> (BridgeApp, BridgePort) {
    let counters = Arc::<Counters>::default();
    let most = [capture, playback]
        .into_iter()
        .flatten()
        .map(|endpoint| usize::from(endpoint.channels))
        .max()
        .unwrap_or(0);
    let capture = capture.map(|endpoint| {
        let (writer, reader) = ring(endpoint.channels, frames);
        let side = Side {
            position: endpoint.position,
            channels: endpoint.channels,
            ring: writer,
        };
        let reader = CaptureReader {
            ring: reader,
            channels: endpoint.channels,
            counters: Arc::clone(&counters),
        };
        (side, reader)
    });
    let playback = playback.map(|endpoint| {
        let (writer, reader) = ring(endpoint.channels, frames);
        let side = Side {
            position: endpoint.position,
            channels: endpoint.channels,
            ring: reader,
        };
        let writer = PlaybackWriter {
            ring: writer,
            channels: endpoint.channels,
        };
        (side, writer)
    });
    let (capture_side, capture_reader) = capture.unzip();
    let (playback_side, playback_writer) = playback.unzip();
    let app = BridgeApp {
        capture: capture_side,
        playback: playback_side,
        scratch: vec![0; MAX_FRAMES * most],
        counters: Arc::clone(&counters),
    };
    let port = BridgePort {
        capture: capture_reader,
        playback: playback_writer,
        counters: BridgeCounters(counters),
    };
    (app, port)
}

impl AudioApp for BridgeApp {
    /// Writes the capture endpoint's samples into the capture ring at their
    /// presentation times, and fills the playback endpoint from the
    /// playback ring at the cycle's media timestamps.
    fn process(&mut self, block: &mut Block<'_>) {
        let time = block.time();
        let frames = block.frames();
        if let Some(capture) = &self.capture {
            let channels = usize::from(capture.channels);
            let samples = &mut self.scratch[..frames * channels];
            samples.fill(0);
            for (index, channel) in (0..capture.channels).enumerate() {
                let Some(sink) = block.sink(capture.position, channel) else {
                    break;
                };
                for (frame, sample) in samples[index..].iter_mut().step_by(channels).zip(sink) {
                    *frame = *sample;
                }
            }
            capture.ring.0.write(time, samples);
        }
        if let Some(playback) = &self.playback {
            let channels = usize::from(playback.channels);
            let samples = &mut self.scratch[..frames * channels];
            let missing = playback.ring.0.read(time, samples);
            self.counters
                .playback_missing
                .fetch_add(missing, Ordering::Relaxed);
            for (index, channel) in (0..playback.channels).enumerate() {
                let Some(source) = block.source(playback.position, channel) else {
                    break;
                };
                for (out, sample) in source
                    .iter_mut()
                    .zip(samples[index..].iter().step_by(channels))
                {
                    *out = *sample;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tunnel_types::{EndpointDecl, EndpointId, EndpointKind};

    use super::*;
    use crate::audio::{AudioBuffers, AudioLayout};

    /// A frame of `channels` samples that names its media time and channel.
    fn frame(time: u64, channels: u64) -> Vec<i32> {
        (0..channels)
            .map(|channel| i32::try_from(time * 10 + channel).unwrap())
            .collect()
    }

    fn frames(from: u64, count: u64, channels: u64) -> Vec<i32> {
        (from..from + count)
            .flat_map(|time| frame(time, channels))
            .collect()
    }

    /// The reader gets frames by media time, and zeros (counted) for the
    /// part of a read that the writer has not reached.
    #[test]
    fn reads_by_media_time() {
        let (writer, reader) = ring(2, 64);
        writer.0.write(MediaTime(100), &frames(100, 10, 2));
        writer.0.write(MediaTime(110), &frames(110, 10, 2));

        let mut out = vec![0; 8 * 2];
        assert_eq!(reader.0.read(MediaTime(104), &mut out), 0);
        assert_eq!(out, frames(104, 8, 2));

        assert_eq!(reader.0.read(MediaTime(116), &mut out), 4);
        assert_eq!(out[..8], frames(116, 4, 2)[..]);
        assert_eq!(out[8..], [0; 8]);
    }

    /// A write that does not continue the run starts a new one: the frames
    /// of the old run, which share slots with the new timeline, never read
    /// as the new run's.
    #[test]
    fn a_jump_starts_a_new_run() {
        let (writer, reader) = ring(1, 16);
        writer.0.write(MediaTime(0), &frames(0, 16, 1));
        writer.0.write(MediaTime(1_000), &frames(1_000, 4, 1));

        let mut out = vec![0; 8];
        assert_eq!(reader.0.read(MediaTime(996), &mut out), 4);
        assert_eq!(out[..4], [0; 4]);
        assert_eq!(out[4..], frames(1_000, 4, 1)[..]);
    }

    /// Frames older than one capacity are gone, not read from the slots of
    /// newer frames.
    #[test]
    fn overwritten_frames_read_as_missing() {
        let (writer, reader) = ring(1, 16);
        for start in (0..64).step_by(8) {
            writer.0.write(MediaTime(start), &frames(start, 8, 1));
        }
        let mut out = vec![0; 8];
        assert_eq!(reader.0.read(MediaTime(44), &mut out), 4);
        assert_eq!(out[..4], [0; 4]);
        assert_eq!(out[4..], frames(48, 4, 1)[..]);
    }

    /// On the network thread the app writes the capture endpoint at the
    /// cycle's presentation times and fills the playback endpoint from the
    /// playback ring; a playback frame that the app did not write is sent
    /// as zero and counted.
    #[test]
    fn app_moves_both_directions() {
        let endpoints = [
            EndpointDecl {
                id: EndpointId([1; 16]),
                kind: EndpointKind::Source,
                channel_count: 2,
                label: String::from("to network"),
                channel_labels: None,
            },
            EndpointDecl {
                id: EndpointId([2; 16]),
                kind: EndpointKind::Sink,
                channel_count: 3,
                label: String::from("from network"),
                channel_labels: None,
            },
        ];
        let layout = AudioLayout::new(&endpoints);
        let (mut app, port) = bridge(
            Some(BridgeEndpoint {
                position: 1,
                channels: 3,
            }),
            Some(BridgeEndpoint {
                position: 0,
                channels: 2,
            }),
            256,
        );
        let capture = port.capture.unwrap();
        let playback = port.playback.unwrap();
        playback.write(MediaTime(48), &frames(48, 6, 2));

        let mut buffers = AudioBuffers::new(&layout);
        for channel in 0..3 {
            let samples = (0..12).map(|i| i32::try_from(480 + i * 10 + channel).unwrap());
            for (out, sample) in buffers.sink_mut(channel).unwrap().iter_mut().zip(samples) {
                *out = sample;
            }
        }
        app.process(&mut buffers.block(&layout, MediaTime(48), 12));

        let mut out = vec![0; 12 * 3];
        assert_eq!(capture.read(MediaTime(48), &mut out), 0);
        assert_eq!(out, frames(48, 12, 3));

        let sent: Vec<i32> = buffers.source(1).unwrap()[..12].to_vec();
        let expected: Vec<i32> = (48..54).map(|time| time * 10 + 1).chain([0; 6]).collect();
        assert_eq!(sent, expected);
        assert_eq!(
            port.counters.read(),
            BridgeStats {
                capture_missing: 0,
                playback_missing: 6,
            }
        );
    }
}
