//! Device configuration.

use std::net::SocketAddrV4;

use tunnel_host::config::Ports;
use tunnel_host::net::Interfaces;
use tunnel_types::{
    Capabilities, DeviceId, DeviceInfo, EndpointDecl, LatencyClass, PacketTime, SampleRate,
};

/// Everything a device declares and uses. A change takes effect at the next
/// start ([PROF-17]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceConfig {
    /// Name, model and firmware (`device-info`; the name is the mDNS
    /// instance name, [DISC-02]).
    pub info: DeviceInfo,
    /// The capabilities that the device registers ([PROF-18]).
    pub capabilities: Capabilities,
    /// The path A interface and the optional path B interface.
    pub interfaces: Interfaces,
    /// Every Tunnel port.
    pub ports: Ports,
    /// The app's endpoints. The order is the index of
    /// `tunnel_host::audio::Block::sink` and `source`.
    pub endpoints: Vec<EndpointDecl>,
    /// Up to 4 configured master control addresses, for routed subnets
    /// ([DISC-12]).
    pub master_addresses: Vec<SocketAddrV4>,
    /// A fixed device ID. `None`: use the stored one, or make and store a
    /// random one once ([DISC-08], README Identifiers).
    pub device_id: Option<DeviceId>,
}

impl DeviceConfig {
    /// The host library profile (09 section 5.3): host class,
    /// master-capable, 48 and 96 kHz, packet times 12 and 24, 64 TX and 64
    /// RX flows, no A/B, 8 unicast destinations per TX flow, protected
    /// receive (capabilities key 12, 03 section 9), default ports, and no
    /// endpoints. A device that sends protected flows uses
    /// [`Self::protected_sender`].
    pub fn host(name: &str, interfaces: Interfaces) -> Self {
        Self {
            info: DeviceInfo {
                name: name.into(),
                model: "tunnel-host".into(),
                firmware: env!("CARGO_PKG_VERSION").into(),
            },
            capabilities: Capabilities {
                latency_class: LatencyClass::Host,
                master_capable: true,
                sample_rates: vec![SampleRate::Hz48000, SampleRate::Hz96000],
                packet_times: vec![PacketTime::N12, PacketTime::N24],
                max_tx_flows: 64,
                max_rx_flows: 64,
                ab: false,
                max_unicast_destinations: 8,
                protected_receive: true,
                protected_send: false,
            },
            interfaces,
            ports: Ports::default(),
            endpoints: Vec::new(),
            master_addresses: Vec::new(),
            device_id: None,
        }
    }

    /// The profile of a sender of protected flows, for example a redundant
    /// Lambda engine ([PROF-59]): protected send (capabilities key 13), and
    /// not master-capable, because the master refuses a protected group
    /// whose sender can be master ([ROUTE-86]). The app then marks each
    /// cycle that it did not render with
    /// [`tunnel_host::audio::Block::withhold`] (03 AB-25), and learns of
    /// switches from [`crate::Device::take_protect_switches`] (AB-32).
    #[must_use]
    pub fn protected_sender(mut self) -> Self {
        self.capabilities.protected_send = true;
        self.capabilities.master_capable = false;
        self
    }
}
