//! The app audio API. Example apps are in [`apps`].
//!
//! The network thread calls the app's [`AudioApp::process`] once per host
//! cycle (09 section 4.6, [PROF-38] steps 3 and 4), with a [`Block`]:
//!
//! - the cycle's media time c and block size B;
//! - for each sink channel of the device's endpoints, the B samples that the
//!   network presents at c to c + B − 1 (zero where nothing is presented,
//!   [TIME-48]);
//! - for each source channel, B samples for the app to fill: they get the
//!   media timestamps c to c + B − 1 ([TIME-38]);
//! - the withhold mark: an app of a protected sender calls
//!   [`Block::withhold`] for a cycle that it did not render (03 AB-25).
//!
//! Samples are `i32` values that hold 24-bit two's complement audio,
//! from −8 388 608 to 8 388 607 ([WIRE-12]). [`to_f32`] and [`from_f32`]
//! convert blocks of them.
//!
//! An app with its own audio thread, for example a sound card, runs a
//! [`bridge`] on the network thread.

pub mod apps;
pub mod bridge;

use tunnel_types::{ChannelRef, EndpointDecl, EndpointId, EndpointKind, MediaTime};

/// The largest block: B is at most the largest packet time, 24 samples.
pub const MAX_FRAMES: usize = 24;

/// Full scale of a 24-bit sample: 2^23.
pub const FULL_SCALE: f32 = 8_388_608.0;

/// The app's audio processing.
pub trait AudioApp: Send {
    /// Processes one cycle: reads the sink channels and fills the source
    /// channels of `block`.
    ///
    /// It runs on the network thread. It MUST NOT allocate, take a lock
    /// that another thread can hold, do file or log I/O, or block
    /// ([PROF-36]). Allocate everything before the device starts. An app
    /// with its own audio callback (for example a sound card) reads and
    /// writes lock-free rings here (09 section 4.6).
    fn process(&mut self, block: &mut Block<'_>);
}

/// Where the channels of the device's endpoints sit in a cycle's buffers.
/// Built once from the device's endpoint declarations, off the network
/// thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioLayout {
    endpoints: Vec<Placed>,
    sink_channels: usize,
    source_channels: usize,
}

/// One endpoint and its first channel in its kind's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placed {
    id: EndpointId,
    kind: EndpointKind,
    first: usize,
    channels: u16,
}

impl AudioLayout {
    /// The layout of `endpoints`, in declaration order.
    pub fn new(endpoints: &[EndpointDecl]) -> Self {
        let mut layout = Self {
            endpoints: Vec::with_capacity(endpoints.len()),
            sink_channels: 0,
            source_channels: 0,
        };
        for decl in endpoints {
            let count = match decl.kind {
                EndpointKind::Sink => &mut layout.sink_channels,
                EndpointKind::Source => &mut layout.source_channels,
            };
            layout.endpoints.push(Placed {
                id: decl.id,
                kind: decl.kind,
                first: *count,
                channels: decl.channel_count,
            });
            *count += usize::from(decl.channel_count);
        }
        layout
    }

    /// The number of sink channels of all endpoints.
    pub const fn sink_channels(&self) -> usize {
        self.sink_channels
    }

    /// The number of source channels of all endpoints.
    pub const fn source_channels(&self) -> usize {
        self.source_channels
    }

    /// The buffer index of a channel of a flow: a sink channel of an RX map
    /// or a source channel of a TX flow. `None` when the device declares no
    /// such endpoint channel of `kind`. Never allocates.
    pub fn index(&self, channel: &ChannelRef, kind: EndpointKind) -> Option<usize> {
        // Scalar equality avoids a libc byte comparison for each sample on ARM.
        let endpoint = u128::from_ne_bytes(channel.endpoint.0);
        self.endpoints
            .iter()
            .find(|placed| u128::from_ne_bytes(placed.id.0) == endpoint && placed.kind == kind)
            .filter(|placed| channel.channel < placed.channels)
            .map(|placed| placed.first + usize::from(channel.channel))
    }

    /// The buffer index of channel `channel` of the endpoint at position
    /// `endpoint` of the declarations, when it has that kind.
    fn position(&self, endpoint: usize, channel: u16, kind: EndpointKind) -> Option<usize> {
        self.endpoints
            .get(endpoint)
            .filter(|placed| placed.kind == kind && channel < placed.channels)
            .map(|placed| placed.first + usize::from(channel))
    }
}

/// The sample buffers of one cycle, allocated once: [`MAX_FRAMES`] samples
/// per channel, channel after channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioBuffers {
    sinks: Vec<i32>,
    sources: Vec<i32>,
}

impl AudioBuffers {
    /// Zeroed buffers for `layout`.
    pub fn new(layout: &AudioLayout) -> Self {
        Self {
            sinks: vec![0; layout.sink_channels * MAX_FRAMES],
            sources: vec![0; layout.source_channels * MAX_FRAMES],
        }
    }

    /// The samples of sink channel `index` ([`AudioLayout::index`]), for
    /// the network thread to fill before the app runs.
    pub fn sink_mut(&mut self, index: usize) -> Option<&mut [i32; MAX_FRAMES]> {
        self.sinks
            .get_mut(index * MAX_FRAMES..(index + 1) * MAX_FRAMES)?
            .try_into()
            .ok()
    }

    /// The samples of source channel `index`, for the network thread to
    /// pack after the app ran.
    pub fn source(&self, index: usize) -> Option<&[i32; MAX_FRAMES]> {
        self.sources
            .get(index * MAX_FRAMES..(index + 1) * MAX_FRAMES)?
            .try_into()
            .ok()
    }

    /// Zeroes every sample, before the network thread presents a cycle.
    pub fn clear(&mut self) {
        self.sinks.fill(0);
        self.sources.fill(0);
    }

    /// The app's view of the cycle at media time `time` with `frames`
    /// samples per channel (B, at most [`MAX_FRAMES`]).
    /// Its [`Block::clock`] is `None` until the media driver supplies the
    /// mapping used for the cycle.
    pub fn block<'a>(
        &'a mut self,
        layout: &'a AudioLayout,
        time: MediaTime,
        frames: usize,
    ) -> Block<'a> {
        Block {
            clock: None,
            time,
            frames: frames.min(MAX_FRAMES),
            layout,
            sinks: &self.sinks,
            sources: &mut self.sources,
            withheld: false,
        }
    }
}

/// One cycle as the app sees it.
#[derive(Debug)]
pub struct Block<'a> {
    /// The exact clock mapping used to timestamp and present this cycle.
    /// The media driver supplies it even while time is not valid. Its
    /// `steps` and `valid` describe this block, which can still belong to
    /// an older mapping if the live clock changes during a catch-up batch.
    /// `None` for blocks constructed directly with [`AudioBuffers::block`].
    /// This is app metadata; it is not part of the wire protocol.
    pub clock: Option<crate::ptp_clock::ClockMapping>,
    time: MediaTime,
    frames: usize,
    layout: &'a AudioLayout,
    sinks: &'a [i32],
    sources: &'a mut [i32],
    withheld: bool,
}

impl Block<'_> {
    /// The media time c of the first sample of the cycle.
    pub const fn time(&self) -> MediaTime {
        self.time
    }

    /// The block size B: samples per channel in this cycle.
    pub const fn frames(&self) -> usize {
        self.frames
    }

    /// The samples that the network presents to sink channel `channel` of
    /// the device's endpoint at position `endpoint` of its declarations,
    /// for presentation times c to c + B − 1. `None` when that endpoint is
    /// not a sink or has no such channel.
    pub fn sink(&self, endpoint: usize, channel: u16) -> Option<&[i32]> {
        let index = self
            .layout
            .position(endpoint, channel, EndpointKind::Sink)?;
        self.sinks
            .get(index * MAX_FRAMES..index * MAX_FRAMES + self.frames)
    }

    /// The samples of source channel `channel` of the endpoint at position
    /// `endpoint`, for the app to fill: media timestamps c to c + B − 1.
    /// They start as zeros. `None` when that endpoint is not a source or
    /// has no such channel.
    pub fn source(&mut self, endpoint: usize, channel: u16) -> Option<&mut [i32]> {
        let index = self
            .layout
            .position(endpoint, channel, EndpointKind::Source)?;
        self.sources
            .get_mut(index * MAX_FRAMES..index * MAX_FRAMES + self.frames)
    }

    /// Marks this cycle as not rendered: sender withhold (03 AB-25,
    /// [PROF-59]).
    ///
    /// The device then sends no packet of a protected TX flow (`flow-tx`
    /// key 7) that holds a sample of this cycle, on either path, so every
    /// receiver sees the slot as missing and cuts to the backup flow. It
    /// still sends every other packet of those flows, and every packet of
    /// its other TX flows. A packet that spans several cycles is withheld
    /// when any of them is marked.
    ///
    /// Call it for each cycle whose source samples are not the app's
    /// rendered audio: a missed deadline, a fault, no loaded show, or a
    /// backup engine that is not ready. It sets a flag: no lock,
    /// allocation or system call. It has no effect on a device without
    /// protected send (capabilities key 13), whose flows are never
    /// protected.
    pub const fn withhold(&mut self) {
        self.withheld = true;
    }

    /// True when [`Self::withhold`] marked this cycle.
    pub const fn is_withheld(&self) -> bool {
        self.withheld
    }
}

/// Converts 24-bit samples to `f32` in −1.0 to 1.0. Converts
/// `min(samples.len(), out.len())` samples.
pub fn to_f32(samples: &[i32], out: &mut [f32]) {
    for (sample, out) in samples.iter().zip(out) {
        // Exact: a 24-bit value fits in the f32 mantissa.
        #[expect(clippy::cast_precision_loss, reason = "24-bit values are exact in f32")]
        let value = *sample as f32;
        *out = value / FULL_SCALE;
    }
}

/// Converts `f32` samples to 24-bit samples: rounds, and clips to the
/// 24-bit range. NaN gives 0. Converts `min(samples.len(), out.len())`
/// samples.
pub fn from_f32(samples: &[f32], out: &mut [i32]) {
    const MAX: f32 = FULL_SCALE - 1.0;
    for (sample, out) in samples.iter().zip(out) {
        let scaled = (sample * FULL_SCALE).round().clamp(-FULL_SCALE, MAX);
        // In range after the clamp; NaN casts to 0.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "clamped to the 24-bit range"
        )]
        let value = scaled as i32;
        *out = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(id: u8, kind: EndpointKind, channel_count: u16) -> EndpointDecl {
        EndpointDecl {
            id: EndpointId([id; 16]),
            kind,
            channel_count,
            label: String::from("test"),
            channel_labels: None,
        }
    }

    /// Sinks and sources get their own index spaces in declaration order,
    /// and a block shows B samples of the right channel.
    #[test]
    fn layout_and_block() {
        let layout = AudioLayout::new(&[
            decl(1, EndpointKind::Sink, 2),
            decl(2, EndpointKind::Source, 3),
            decl(3, EndpointKind::Sink, 4),
        ]);
        assert_eq!((layout.sink_channels(), layout.source_channels()), (6, 3));
        let sink = ChannelRef {
            endpoint: EndpointId([3; 16]),
            channel: 1,
        };
        assert_eq!(layout.index(&sink, EndpointKind::Sink), Some(3));
        assert_eq!(layout.index(&sink, EndpointKind::Source), None);

        let mut buffers = AudioBuffers::new(&layout);
        buffers.sink_mut(3).unwrap()[..2].copy_from_slice(&[5, 6]);
        let mut block = buffers.block(&layout, MediaTime(48), 12);
        assert_eq!(block.clock, None);
        assert_eq!(&block.sink(2, 1).unwrap()[..2], &[5, 6]);
        assert_eq!(block.sink(2, 1).unwrap().len(), 12);
        assert!(block.sink(1, 0).is_none());
        block.source(1, 2).unwrap()[0] = 9;
        assert_eq!(buffers.source(2).unwrap()[0], 9);
    }

    #[test]
    fn layout_lookup_compares_every_endpoint_byte() {
        let layout = AudioLayout::new(&[decl(1, EndpointKind::Sink, 2)]);
        let mut channel = ChannelRef {
            endpoint: EndpointId([1; 16]),
            channel: 1,
        };
        assert_eq!(layout.index(&channel, EndpointKind::Sink), Some(1));
        for byte in 0..16 {
            channel.endpoint.0[byte] = 2;
            assert_eq!(layout.index(&channel, EndpointKind::Sink), None);
            channel.endpoint.0[byte] = 1;
        }
        channel.channel = 2;
        assert_eq!(layout.index(&channel, EndpointKind::Sink), None);
    }

    /// Full scale, clipping and rounding of the conversions.
    #[test]
    fn f32_conversions() {
        let mut floats = [0.0; 3];
        to_f32(&[-8_388_608, 0, 4_194_304], &mut floats);
        assert_eq!(
            floats.map(f32::to_bits),
            [-1.0_f32, 0.0, 0.5].map(f32::to_bits)
        );
        let mut samples = [0; 4];
        from_f32(&[1.5, -2.0, 0.25, f32::NAN], &mut samples);
        assert_eq!(samples, [8_388_607, -8_388_608, 2_097_152, 0]);
    }
}
