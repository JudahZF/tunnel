//! Builders shared by the integration tests.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};

use tunnel_routing::{DeviceProfile, Topology};
use tunnel_types::{
    Capabilities, ChannelRef, ControlAddresses, DeviceAddresses, DeviceId, DeviceInfo,
    EndpointDecl, EndpointId, EndpointKind, Epoch, Grandmaster, Interface, LatencyClass,
    PacketTime, Registration, Route, SampleRate, TableVersion,
};

/// Device n: an EUI-64 that sorts by n.
pub fn dev(n: u8) -> DeviceId {
    DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, n])
}

/// Device n as grandmaster G, with its control address 10.0.0.n:5141.
pub fn grandmaster(n: u8, epoch: u32, established: bool) -> Grandmaster {
    Grandmaster {
        device: dev(n),
        epoch: Epoch(epoch),
        established,
        control: ControlAddresses {
            a: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, n), 5141),
            b: None,
        },
    }
}

/// Endpoint n.
pub fn ep(n: u8) -> EndpointId {
    EndpointId([n; 16])
}

/// Channel `channel` of endpoint `endpoint`.
pub fn ch(endpoint: EndpointId, channel: u16) -> ChannelRef {
    ChannelRef { endpoint, channel }
}

/// Routes `source[first..first + count]` to `sink[first..first + count]`.
pub fn routes(source: EndpointId, sink: EndpointId, first: u16, count: u16) -> Vec<Route> {
    (first..first + count)
        .map(|i| Route {
            source: ch(source, i),
            sink: ch(sink, i),
        })
        .collect()
}

fn packet_times(list: &[u8]) -> Vec<PacketTime> {
    list.iter()
        .map(|n| PacketTime::from_samples(*n).unwrap())
        .collect()
}

/// The Qubit 2 profile (09 section 5.1).
pub fn hardware() -> Capabilities {
    Capabilities {
        latency_class: LatencyClass::Hardware,
        master_capable: true,
        sample_rates: vec![SampleRate::Hz48000, SampleRate::Hz96000],
        packet_times: packet_times(&[3, 6, 12, 24]),
        max_tx_flows: 32,
        max_rx_flows: 32,
        ab: false,
        max_unicast_destinations: 4,
        protected_receive: false,
        protected_send: false,
    }
}

/// The host library profile (09 section 5.3).
pub fn host() -> Capabilities {
    Capabilities {
        latency_class: LatencyClass::Host,
        master_capable: true,
        sample_rates: vec![SampleRate::Hz48000, SampleRate::Hz96000],
        packet_times: packet_times(&[12, 24]),
        max_tx_flows: 64,
        max_rx_flows: 64,
        ab: false,
        max_unicast_destinations: 8,
        protected_receive: false,
        protected_send: false,
    }
}

/// Capabilities with these packet times.
pub fn with_packet_times(mut caps: Capabilities, list: &[u8]) -> Capabilities {
    caps.packet_times = packet_times(list);
    caps
}

/// Addresses on path A `a/24`, with the default ports.
pub fn addresses(a: [u8; 4]) -> DeviceAddresses {
    DeviceAddresses {
        a: Interface {
            address: Ipv4Addr::from(a),
            prefix: 24,
        },
        b: None,
        control_port: 5141,
        media_port: 5140,
        product_port: 5142,
    }
}

/// Addresses on path A `a/24` and path B `b/24`.
pub fn addresses_ab(a: [u8; 4], b: [u8; 4]) -> DeviceAddresses {
    DeviceAddresses {
        b: Some(Interface {
            address: Ipv4Addr::from(b),
            prefix: 24,
        }),
        ..addresses(a)
    }
}

/// A device profile.
pub fn profile(capabilities: Capabilities, addresses: DeviceAddresses) -> DeviceProfile {
    DeviceProfile {
        capabilities,
        addresses,
    }
}

/// A topology where each endpoint is active on the device that lists it.
pub fn topology(
    master: DeviceId,
    devices: &[(DeviceId, DeviceProfile, &[EndpointId])],
) -> Topology {
    Topology {
        master,
        devices: devices.iter().map(|(d, p, _)| (*d, p.clone())).collect(),
        hosts: devices
            .iter()
            .flat_map(|(d, _, eps)| eps.iter().map(move |e| (*e, *d)))
            .collect::<BTreeMap<_, _>>(),
    }
}

/// An endpoint declaration.
pub fn decl(id: EndpointId, kind: EndpointKind, channel_count: u16) -> EndpointDecl {
    EndpointDecl {
        id,
        kind,
        channel_count,
        label: String::from("test"),
        channel_labels: None,
    }
}

/// A Register body.
pub fn registration(
    capabilities: Capabilities,
    addresses: DeviceAddresses,
    endpoint_count: u16,
    table_version: TableVersion,
) -> Registration {
    Registration {
        info: DeviceInfo {
            name: String::from("device"),
            model: String::from("model"),
            firmware: String::from("1.0"),
        },
        capabilities,
        addresses,
        config_version: 1,
        endpoint_count,
        table_version,
    }
}
