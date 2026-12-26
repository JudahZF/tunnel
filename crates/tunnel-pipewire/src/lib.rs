//! The Linux sound card: a Tunnel host device as a PipeWire driver node
//! (09 section 5.5).
//!
//! [`SoundCard`] shows the device to PipeWire as two nodes:
//!
//! - **capture** (`Audio/Source`): the channels of the device's sink
//!   endpoint, from the network to apps that record;
//! - **playback** (`Audio/Sink`): the channels of its source endpoint, from
//!   apps that play to the network.
//!
//! The capture node drives its PipeWire graph, and the playback node is in
//! its group, so both run on the card's cycle. The pacing thread starts each
//! cycle when media time reaches the end of the cycle's capture block. So
//! the graph runs at the Tunnel media rate and the card converts no sample
//! rate ([PROF-48]). A hardware device in the same graph follows the card
//! with PipeWire's own adaptive resampling.
//!
//! The audio crosses to the network thread through the media-time rings of
//! [`tunnel_host::audio::bridge`]. The cycle that starts when media time
//! reaches m + Q covers the capture frames with presentation times m to
//! m + Q − 1. Its playback frames get the media timestamps m + O to
//! m + O + Q − 1, with the playback offset O = 2Q + safety
//! ([`SoundCardConfig::playback_offset`]): the graph completes the cycle
//! before the next one starts at m + 2Q, and the safety margin covers a late
//! start. So a loop through a PipeWire app adds O samples to the Tunnel
//! latency.
//!
//! # Threads
//!
//! - The card's thread runs the PipeWire main loop. It makes the streams,
//!   and makes them again when the system rate changes.
//! - The pacing thread starts each cycle (`pw_stream_trigger_process`). It
//!   asks for real-time priority, like the network thread ([PROF-35]).
//! - PipeWire's data thread runs the process calls of both nodes. They copy
//!   between the PipeWire buffers and the rings, and do not allocate, lock
//!   or block ([PROF-36]).
//!
//! # Unsafe code
//!
//! All other crates but tunnel-os forbid `unsafe` code; PipeWire drivers need
//! two things that the safe bindings do not give. The pacing thread calls
//! the driver functions of the capture stream, which PipeWire permits from a
//! helper thread. The capture node writes the graph clock in the stream's
//! position area before each cycle, as every PipeWire driver must. Each
//! `unsafe` block says why it is sound.

#![cfg(target_os = "linux")]

mod graph;
mod pacing;

use std::sync::Arc;
use std::thread::JoinHandle;

use pipewire::channel::Sender;
use tunnel_host::audio::bridge::{BridgeCounters, BridgePort, BridgeStats};
use tunnel_host::clock::Clock;
use tunnel_host::ptp_clock::PtpClock;
use tunnel_types::SampleRate;

use crate::graph::{Command, Setup, Shared};

/// The smallest quantum: PipeWire's lowest `clock.min-quantum`.
pub const MIN_QUANTUM: u32 = 16;

/// The largest quantum: PipeWire's default `clock.quantum-limit`.
pub const MAX_QUANTUM: u32 = 8192;

/// What the card shows to PipeWire and how it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundCardConfig {
    /// The device name: it names the nodes.
    pub name: String,
    /// The frames of each graph cycle: the PipeWire quantum Q that the card
    /// drives.
    pub quantum: u32,
    /// Frames of margin between the end of the graph's cycle and the media
    /// time at which the network sends the playback audio.
    pub safety: u32,
}

impl SoundCardConfig {
    /// The playback offset O = 2Q + safety: the media time of a playback
    /// frame less the presentation time of the capture frame in the same
    /// place of the same cycle. A loop through a PipeWire app adds it.
    pub const fn playback_offset(&self) -> u64 {
        2 * self.quantum as u64 + self.safety as u64
    }

    /// The frames that each ring of the card's bridge needs: the playback
    /// offset and two cycles, rounded up to a power of two.
    pub fn ring_frames(&self) -> usize {
        let frames = self.playback_offset() + 2 * u64::from(self.quantum);
        usize::try_from(frames)
            .unwrap_or(usize::MAX)
            .next_power_of_two()
    }
}

/// A sound card error.
#[derive(Debug, thiserror::Error)]
pub enum SoundCardError {
    /// The bridge has no capture endpoint. The capture node drives the
    /// graph, so the card needs one.
    #[error(
        "the sound card needs a capture endpoint (a sink of the device): its node drives the PipeWire graph"
    )]
    NoCapture,
    /// The quantum is out of range.
    #[error("the quantum must be {MIN_QUANTUM} to {MAX_QUANTUM} frames, not {0}")]
    Quantum(u32),
    /// PipeWire refused a request.
    #[error("PipeWire: {0}")]
    PipeWire(String),
    /// The card's thread cannot start.
    #[error("the PipeWire thread cannot start: {0}")]
    Thread(#[from] std::io::Error),
}

impl From<pipewire::Error> for SoundCardError {
    fn from(error: pipewire::Error) -> Self {
        Self::PipeWire(error.to_string())
    }
}

/// The card's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoundCardStats {
    /// The rate of the nodes: the system rate. `None` while the device is
    /// not adopted: then the card has no nodes.
    pub rate: Option<SampleRate>,
    /// True while the capture node is streaming.
    pub streaming: bool,
    /// True while the capture node drives its graph. When another driver
    /// runs the graph, the card carries no audio.
    pub driving: bool,
    /// Graph cycles that the card started.
    pub cycles: u64,
    /// Times the card started its timeline again: at the start, after a
    /// step of the PTP timescale, and when the pacing thread woke a whole
    /// cycle late.
    pub resyncs: u64,
    /// Cycles of another driver in which the capture node ran: it gave no
    /// audio in them.
    pub foreign: u64,
    /// The priority of the pacing thread, or why the OS refused real-time
    /// priority.
    pub pacing: Option<String>,
    /// The last error of PipeWire.
    pub error: Option<String>,
    /// The frames that the rings did not have.
    pub bridge: BridgeStats,
}

/// A Tunnel device as a PipeWire sound card. Dropping it removes its nodes
/// and stops its threads.
pub struct SoundCard {
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    counters: BridgeCounters,
}

impl SoundCard {
    /// Connects to PipeWire and starts the card's thread. The card makes
    /// its nodes when it gets a system rate ([`SoundCard::set_rate`]).
    ///
    /// `port` is the app's side of the bridge whose [`BridgeApp`] runs on
    /// the device's network thread; its rings need
    /// [`SoundCardConfig::ring_frames`] frames. `ptp` and `host` are the
    /// device's clocks (`Device::ptp_clock` and `Device::host_clock`).
    ///
    /// [`BridgeApp`]: tunnel_host::audio::bridge::BridgeApp
    ///
    /// # Errors
    ///
    /// [`SoundCardError::NoCapture`], [`SoundCardError::Quantum`], and the
    /// errors of PipeWire and of the thread start.
    pub fn start(
        config: SoundCardConfig,
        port: BridgePort,
        ptp: PtpClock,
        host: Arc<dyn Clock>,
    ) -> Result<Self, SoundCardError> {
        if !(MIN_QUANTUM..=MAX_QUANTUM).contains(&config.quantum) {
            return Err(SoundCardError::Quantum(config.quantum));
        }
        let BridgePort {
            capture,
            playback,
            counters,
        } = port;
        let capture = capture.ok_or(SoundCardError::NoCapture)?;
        let shared = Arc::<Shared>::default();
        let setup = Setup {
            config,
            capture: Arc::new(capture),
            playback: playback.map(Arc::new),
            ptp,
            host,
            shared: Arc::clone(&shared),
        };
        let (commands, thread) = graph::spawn(setup)?;
        Ok(Self {
            commands,
            thread: Some(thread),
            shared,
            counters,
        })
    }

    /// Sets the system rate. The nodes run at it; with `None` (the device
    /// is not adopted) the card removes them. A new rate makes them again.
    pub fn set_rate(&self, rate: Option<SampleRate>) {
        // The thread ends only when the card drops.
        let _ = self.commands.send(Command::Rate(rate));
    }

    /// The card's state now.
    pub fn stats(&self) -> SoundCardStats {
        self.shared.stats(self.counters.read())
    }
}

impl std::fmt::Debug for SoundCard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundCard")
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

impl Drop for SoundCard {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
