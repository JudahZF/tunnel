//! Example apps: silence, the loopback and test pattern of the DUT test
//! mode (10 section 2.3, [CONF-08]), and a recorder for tests.
//!
//! Every app here follows the real-time rules of [`AudioApp::process`]:
//! no allocation, no lock, no I/O ([PROF-36]).

use rtrb::{Consumer, Producer, RingBuffer};
use tunnel_media::test_pattern;
use tunnel_types::{MediaTime, SampleRate};

use super::{AudioApp, Block, MAX_FRAMES};

/// An app that sends silence and ignores what it receives.
#[derive(Clone, Copy, Debug, Default)]
pub struct Silence;

impl AudioApp for Silence {
    fn process(&mut self, _block: &mut Block<'_>) {}
}

/// The `loopback` test source of [CONF-08]: source channel k at media time
/// m carries the sample that sink channel k presents at m, so it adds no
/// samples of delay.
#[derive(Clone, Copy, Debug)]
pub struct Loopback {
    sink: usize,
    source: usize,
}

impl Loopback {
    /// Loops the sink endpoint at position `sink` of the device's
    /// declarations back to the source endpoint at position `source`.
    pub const fn new(sink: usize, source: usize) -> Self {
        Self { sink, source }
    }
}

impl AudioApp for Loopback {
    /// Copies each channel that both endpoints have. A source channel with
    /// no sink channel keeps its zeros.
    fn process(&mut self, block: &mut Block<'_>) {
        let mut samples = [0; MAX_FRAMES];
        for channel in 0.. {
            let Some(sink) = block.sink(self.sink, channel) else {
                break;
            };
            let frames = sink.len();
            samples[..frames].copy_from_slice(sink);
            let Some(source) = block.source(self.source, channel) else {
                break;
            };
            source.copy_from_slice(&samples[..frames]);
        }
    }
}

/// The test pattern source of 10 section 2.4: channel k at media time m
/// carries v(k, m). With a marker rate it is the `impulse` source of
/// [CONF-08]: channel 0 carries 0x7FFFFF when m mod rate = 0, else 0.
#[derive(Clone, Copy, Debug)]
pub struct TestPattern {
    source: usize,
    marker: Option<SampleRate>,
}

impl TestPattern {
    /// The pattern on the source endpoint at position `source`, with the
    /// impulse marker on channel 0 when `marker` is the system rate.
    pub const fn new(source: usize, marker: Option<SampleRate>) -> Self {
        Self { source, marker }
    }
}

impl AudioApp for TestPattern {
    fn process(&mut self, block: &mut Block<'_>) {
        let start = block.time().0;
        for channel in 0.. {
            let marker = self.marker.filter(|_| channel == 0);
            let Some(source) = block.source(self.source, channel) else {
                break;
            };
            for (time, sample) in (start..).zip(source.iter_mut()) {
                *sample = match marker {
                    Some(rate) if time % u64::from(rate.hz()) == 0 => 0x7F_FFFF,
                    Some(_) => 0,
                    None => test_pattern(channel, MediaTime(time)).get(),
                };
            }
        }
    }
}

/// One cycle that a [`Recorder`] saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedBlock {
    /// The media time c of the cycle.
    pub time: MediaTime,
    /// The samples, channel after channel, B per channel.
    pub samples: Vec<i32>,
}

/// An app that records what a sink endpoint presents, for tests. It hands
/// the samples to its [`Recording`] through a lock-free ring.
#[derive(Debug)]
pub struct Recorder {
    sink: usize,
    channels: u16,
    samples: Producer<i32>,
    blocks: Producer<(MediaTime, usize)>,
}

/// The reading side of a [`Recorder`].
#[derive(Debug)]
pub struct Recording {
    channels: u16,
    samples: Consumer<i32>,
    blocks: Consumer<(MediaTime, usize)>,
}

impl Recorder {
    /// Records the `channels` channels of the sink endpoint at position
    /// `sink`, keeping up to `blocks` cycles that the reader has not taken.
    /// Later cycles are dropped until the reader takes some.
    pub fn new(sink: usize, channels: u16, blocks: usize) -> (Self, Recording) {
        let (samples, sample_reader) = RingBuffer::new(blocks * MAX_FRAMES * usize::from(channels));
        let (times, time_reader) = RingBuffer::new(blocks);
        (
            Self {
                sink,
                channels,
                samples,
                blocks: times,
            },
            Recording {
                channels,
                samples: sample_reader,
                blocks: time_reader,
            },
        )
    }
}

impl AudioApp for Recorder {
    /// Writes the block's samples, then its time: the reader sees a block
    /// only when its samples are in. A missing sink channel records zeros.
    fn process(&mut self, block: &mut Block<'_>) {
        let frames = block.frames();
        if self.blocks.is_full() {
            return;
        }
        let Ok(chunk) = self
            .samples
            .write_chunk_uninit(frames * usize::from(self.channels))
        else {
            return;
        };
        let block = &*block;
        let sink = self.sink;
        chunk.fill_from_iter((0..self.channels).flat_map(|channel| {
            let samples = block.sink(sink, channel);
            (0..frames).map(move |frame| samples.map_or(0, |samples| samples[frame]))
        }));
        // There is room: the ring was not full above.
        let _ = self.blocks.push((block.time(), frames));
    }
}

impl Recording {
    /// Every cycle recorded since the last call, in time order.
    pub fn take(&mut self) -> Vec<RecordedBlock> {
        std::iter::from_fn(|| {
            let (time, frames) = self.blocks.pop().ok()?;
            let samples = self
                .samples
                .read_chunk(frames * usize::from(self.channels))
                .map(|chunk| chunk.into_iter().collect())
                .unwrap_or_default();
            Some(RecordedBlock { time, samples })
        })
        .collect()
    }
}
