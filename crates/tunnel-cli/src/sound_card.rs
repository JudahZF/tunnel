//! `tunnel run --app pipewire`: the device as a PipeWire sound card (09
//! section 5.5, [`tunnel_pipewire`]).
//!
//! The capture node carries the first sink endpoint, and the playback node
//! the first source endpoint. The card makes its nodes when the device is
//! adopted, at the system rate.

use std::fmt::{self, Formatter};

use clap::Args;
use serde_json::{Value, json};
use tunnel_device::{Adoption, Device};
use tunnel_host::audio::bridge::{BridgeApp, BridgeEndpoint, BridgePort, bridge};
use tunnel_pipewire::{SoundCard, SoundCardConfig, SoundCardStats};

use crate::CliError;
use crate::parse::EndpointArg;
use crate::report::{Report, ToJson};

/// The options of `--app pipewire`.
#[derive(Debug, Args)]
pub struct CardArgs {
    /// With `--app pipewire`: the frames of each PipeWire cycle, the
    /// quantum that the card drives.
    #[arg(long, default_value_t = 128)]
    quantum: u32,
    /// With `--app pipewire`: frames of margin between the end of a
    /// PipeWire cycle and the network send of its playback audio.
    #[arg(long, default_value_t = 32)]
    safety: u32,
}

impl CardArgs {
    fn config(&self, name: &str) -> SoundCardConfig {
        SoundCardConfig {
            name: name.to_owned(),
            quantum: self.quantum,
            safety: self.safety,
        }
    }

    /// The bridge on the first sink (capture) and the first source
    /// (playback). The sources come first in the declarations.
    pub fn bridge(
        &self,
        name: &str,
        sources: &[EndpointArg],
        sinks: &[EndpointArg],
    ) -> Result<(BridgeApp, BridgePort), CliError> {
        let capture = sinks.first().map(|sink| BridgeEndpoint {
            position: sources.len(),
            channels: sink.channels.get(),
        });
        if capture.is_none() {
            return Err(CliError::Invalid(String::from(
                "the pipewire app needs a --sink: its capture node drives the PipeWire graph",
            )));
        }
        let playback = sources.first().map(|source| BridgeEndpoint {
            position: 0,
            channels: source.channels.get(),
        });
        Ok(bridge(capture, playback, self.config(name).ring_frames()))
    }

    /// Starts the card on the device's clocks.
    pub fn start(&self, name: &str, port: BridgePort, device: &Device) -> Result<Card, CliError> {
        let config = self.config(name);
        let offset = config.playback_offset();
        let card = SoundCard::start(config, port, device.ptp_clock(), device.host_clock())
            .map_err(|error| CliError::Invalid(error.to_string()))?;
        Ok(Card { card, offset })
    }
}

/// A running card.
pub struct Card {
    card: SoundCard,
    /// The playback offset in frames.
    offset: u64,
}

impl Card {
    /// Follows the device's system rate, and returns the card's state.
    pub fn update(&self, adoption: Adoption) -> Status {
        let rate = match adoption {
            Adoption::Adopted { sample_rate, .. } => Some(sample_rate),
            Adoption::Unadopted => None,
        };
        self.card.set_rate(rate);
        Status {
            stats: self.card.stats(),
            offset: self.offset,
        }
    }
}

/// The card's state, once per second.
pub struct Status {
    stats: SoundCardStats,
    offset: u64,
}

impl ToJson for Status {
    fn to_json(&self) -> Value {
        let stats = &self.stats;
        json!({
            "event": "sound_card",
            "rate": stats.rate.to_json(),
            "streaming": stats.streaming,
            "driving": stats.driving,
            "cycles": stats.cycles,
            "resyncs": stats.resyncs,
            "foreign": stats.foreign,
            "capture_missing": stats.bridge.capture_missing,
            "playback_missing": stats.bridge.playback_missing,
            "playback_offset": self.offset,
            "pacing": stats.pacing,
            "error": stats.error,
        })
    }
}

impl Report for Status {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let stats = &self.stats;
        let Some(rate) = stats.rate else {
            writeln!(f, "  sound card: no nodes until the device is adopted")?;
            return error_line(f, stats);
        };
        let role = match (stats.streaming, stats.driving) {
            (false, _) => "not streaming",
            (true, false) => "streaming, not driving",
            (true, true) => "driving",
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "a playback offset is a few thousand frames"
        )]
        let offset_ms = self.offset as f64 * 1000.0 / f64::from(rate.hz());
        writeln!(
            f,
            "  sound card: {} Hz, {role}, cycles {}, resyncs {}, foreign {}, missing capture {} playback {}, playback offset {} frames ({offset_ms:.2} ms)",
            rate.hz(),
            stats.cycles,
            stats.resyncs,
            stats.foreign,
            stats.bridge.capture_missing,
            stats.bridge.playback_missing,
            self.offset,
        )?;
        if let Some(pacing) = &stats.pacing {
            writeln!(f, "    pacing thread: {pacing}")?;
        }
        error_line(f, stats)
    }
}

fn error_line(f: &mut Formatter<'_>, stats: &SoundCardStats) -> fmt::Result {
    match &stats.error {
        Some(error) => writeln!(f, "    PipeWire error: {error}"),
        None => Ok(()),
    }
}
