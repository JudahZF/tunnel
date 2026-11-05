//! The hardware class (09 section 5.1, Qubit 2): PTP event timestamps from
//! the PL MAC, the PL disciplined clock as the PTP clock, and media in the
//! PL media engine.
//!
//! [`DeviceConfig::hardware`] declares what the PL build runs. A
//! hardware-class device runs the host class's drivers with three changes:
//!
//! - the PTP driver gets `TimeBase::Hardware`: the MAC timestamp table and
//!   the fabric clock (`tunnel_host::ptp::fabric::BridgeClock`);
//! - the MAC bridge fills that table and moves non-media frames to Linux
//!   (on the board `tunnel_host::board::MacService` in its own thread: TAP,
//!   frame port, matching, and the DP83867 bring-up of both ports);
//! - the PL engine is the media driver's packet backend
//!   (`tunnel_host::pl::backend`): committed flows program the PL.
//!
//! [`crate::Device::start_hardware`] opens the PL by UIO name on the board;
//! [`crate::SimSystem::add_hardware_device`] uses the models of the PL.

use std::net::Ipv4Addr;
use std::sync::Arc;

use tunnel_host::clock::Clock;
use tunnel_host::mac::model::SharedMac;
use tunnel_host::mac::timestamps::HardwareTimestamps;
use tunnel_host::media::packet::PacketBackend;
use tunnel_host::pl::model::{PlSink, PlSource, SharedEngine};
use tunnel_host::pl::plan::{Layout, Neighbors};
use tunnel_host::pl::{Local, PlEngine, PlShape, backend};
use tunnel_host::ptp::fabric::BridgeClock;
use tunnel_host::ptp::fabric::model::SharedBridge;
use tunnel_host::ptp::hardware::HardwareTime;
use tunnel_types::{Capabilities, DeviceInfo, EndpointDecl, LatencyClass, SampleRate};

use crate::config::DeviceConfig;
use crate::device::DeviceError;

impl DeviceConfig {
    /// A hardware-class device whose PL engine has `shape`, with the
    /// engine's sink and source channels as `endpoints` (their sink
    /// channels in order are the engine's C sink channels, the same for
    /// sources; `tunnel_host::pl::plan::Layout`).
    ///
    /// It declares only what the engine runs ([PROF-18]): hardware class,
    /// master-capable, the engine's rate and packet time, one TX and one
    /// RX flow (of one flow ID, see `tunnel_host::pl`), no A/B and one
    /// destination. 09 section 5.1's other values are targets.
    pub fn hardware(
        name: &str,
        interfaces: tunnel_host::net::Interfaces,
        shape: PlShape,
        endpoints: Vec<EndpointDecl>,
    ) -> Self {
        Self {
            info: DeviceInfo {
                name: name.into(),
                model: "tunnel-pl".into(),
                firmware: env!("CARGO_PKG_VERSION").into(),
            },
            capabilities: Capabilities {
                latency_class: LatencyClass::Hardware,
                master_capable: true,
                sample_rates: vec![shape.rate],
                packet_times: vec![shape.packet_time],
                max_tx_flows: 1,
                max_rx_flows: 1,
                ab: false,
                max_unicast_destinations: 1,
                protected_receive: false,
                protected_send: false,
            },
            endpoints,
            ..Self::host(name, interfaces)
        }
    }
}

/// What the assembly needs for the hardware class.
pub(crate) struct HardwareParts {
    pub(crate) time: HardwareTime,
    pub(crate) media: PacketBackend,
    pub(crate) boundary: Boundary,
}

/// Where the PL meets the drivers' networks.
pub(crate) enum Boundary {
    /// The board: the PL MAC is real, and the drivers' sockets are on its
    /// TAP interfaces; the MAC service thread runs the bridge.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Board,
    /// The simulation: the MAC model at the PTP driver's net and the media
    /// lane at the media driver's net.
    Model {
        mac: SharedMac,
        engine: SharedEngine,
    },
}

/// Checks that `config` declares the hardware class, only the engine's
/// rate and packet time, and endpoints that cover the engine's channels.
pub(crate) fn layout(config: &DeviceConfig, shape: PlShape) -> Result<Layout, DeviceError> {
    let capabilities = &config.capabilities;
    if capabilities.latency_class != LatencyClass::Hardware {
        return Err(DeviceError::Hardware(
            "the configuration declares the host class".into(),
        ));
    }
    if capabilities.sample_rates != [shape.rate] || capabilities.packet_times != [shape.packet_time]
    {
        return Err(DeviceError::Hardware(format!(
            "the configuration declares {:?} and {:?}, the PL engine runs {:?} and {:?}",
            capabilities.sample_rates, capabilities.packet_times, shape.rate, shape.packet_time
        )));
    }
    Layout::new(shape, &config.endpoints).map_err(|error| DeviceError::Hardware(error.to_string()))
}

/// The PL of a simulated hardware-class device.
pub struct SimHardware {
    /// The engine's compile-time parameters.
    pub shape: PlShape,
    /// The PL oscillator against the host's, in ppb.
    pub oscillator_ppb: i64,
    /// Where the engine presents (the processing domain).
    pub sink: Box<dyn PlSink>,
    /// Where its source samples come from.
    pub source: Box<dyn PlSource>,
}

/// The models of a simulated hardware-class device's PL. They keep their
/// state through a power cycle of the device; the assembly resets the
/// engine.
#[derive(Clone, Debug)]
pub struct SimPl {
    /// The fabric clock and its register bridge.
    pub fabric: SharedBridge,
    /// The media engine, its registers and its media lane.
    pub engine: SharedEngine,
    /// The MAC timestamp table that the PTP driver reads.
    pub timestamps: HardwareTimestamps,
    shape: PlShape,
}

/// Neighbors in the simulation: the simulated network has no Ethernet, so
/// any address resolves (to a locally administered MAC).
struct SimNeighbors;

impl Neighbors for SimNeighbors {
    fn mac(&mut self, address: Ipv4Addr) -> Option<[u8; 6]> {
        let [a, b, c, d] = address.octets();
        Some([0x02, 0, a, b, c, d])
    }
}

impl SimPl {
    pub(crate) fn new(host: Arc<dyn Clock>, config: &DeviceConfig, hardware: SimHardware) -> Self {
        let fabric = SharedBridge::new(host, hardware.oscillator_ppb);
        let engine = SharedEngine::new(
            hardware.shape,
            fabric.clone(),
            config.ports.media,
            hardware.sink,
            hardware.source,
        );
        Self {
            fabric,
            engine,
            timestamps: HardwareTimestamps::new(),
            shape: hardware.shape,
        }
    }

    /// The parts for one assembly: the board drivers on the models.
    pub(crate) fn parts(&self, config: &DeviceConfig) -> Result<HardwareParts, DeviceError> {
        let layout = layout(config, self.shape)?;
        let hardware = |error: &dyn std::fmt::Display| DeviceError::Hardware(error.to_string());
        let clock =
            BridgeClock::open(self.fabric.clone(), self.shape.rate).map_err(|e| hardware(&e))?;
        let local = Local {
            mac: SimNeighbors
                .mac(config.interfaces.a.address)
                .unwrap_or_default(),
            address: config.interfaces.a.address,
            media_port: config.ports.media,
        };
        let engine = PlEngine::open(self.engine.clone(), local).map_err(|e| hardware(&e))?;
        Ok(HardwareParts {
            time: HardwareTime {
                timestamps: self.timestamps.clone(),
                clock: Box::new(clock),
            },
            media: backend::backend(engine, self.engine.clone(), layout, Box::new(SimNeighbors)),
            boundary: Boundary::Model {
                mac: SharedMac::new(self.fabric.clone(), self.timestamps.clone(), false),
                engine: self.engine.clone(),
            },
        })
    }

    /// The system rate of the PL build.
    pub fn rate(&self) -> SampleRate {
        self.shape.rate
    }
}
