//! Set `flow-building` (vectors/README.md section 3.8): flow building for a
//! system with no flows (05 sections 8.2 to 8.5, [ROUTE-35] step 1,
//! [ROUTE-36] to [ROUTE-46], [ROUTE-73]).

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4};

use serde::{Serialize, Serializer};
use tunnel_core::routing::{
    Allocator, DeviceProfile, PlanError, RouteSet, Topology, check_routes, plan_tables,
};
use tunnel_core::types::constants::{CONTROL_PORT, MEDIA_PORT, PRODUCT_PORT};
use tunnel_core::types::{
    Capabilities, ChannelRef, DeviceAddresses, DeviceId, EndpointDecl, EndpointId, EndpointKind,
    FlowId, Interface, LatencyClass, MulticastRange, PacketTime, Route, SampleRate, SystemConfig,
    cbor,
};

use crate::format::{self, Hex, Of, Operation, Outcome, Rendered, Subnet, Vector, VectorFile};

const SET: &str = "flow-building";

/// `build`: the flow halves of every device for a route set.
#[derive(Clone)]
struct Build {
    rate: SampleRate,
    master: DeviceId,
    latency_hardware: u32,
    latency_host: u32,
    multicast_range: MulticastRange,
    devices: Vec<Device>,
    routes: Vec<Route>,
    allocator: Allocator,
}

/// One registered device with the endpoints that it hosts as active.
#[derive(Clone)]
struct Device {
    id: DeviceId,
    a: Interface,
    b: Option<Interface>,
    media_port: u16,
    capabilities: Capabilities,
    endpoints: Vec<(EndpointId, EndpointKind, u16)>,
}

/// The `build` inputs as the vector writes them.
#[derive(Serialize)]
struct BuildFields {
    #[serde(serialize_with = "format::rate")]
    rate: SampleRate,
    master_hex: Hex<[u8; 8]>,
    system_config: ConfigFields,
    devices: Vec<DeviceFields>,
    routes: Vec<RouteFields>,
    allocator: AllocatorFields,
}

/// A route as `[source_endpoint_hex, source_channel, sink_endpoint_hex,
/// sink_channel]`.
type RouteFields = (Hex<[u8; 16]>, u16, Hex<[u8; 16]>, u16);

#[derive(Serialize)]
struct ConfigFields {
    latency_hardware: u32,
    latency_host: u32,
    multicast_range: Subnet,
}

#[derive(Serialize)]
struct DeviceFields {
    device_hex: Hex<[u8; 8]>,
    addr: SocketAddrV4,
    subnet: Subnet,
    #[serde(skip_serializing_if = "Option::is_none")]
    addr_b: Option<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subnet_b: Option<Subnet>,
    capabilities: CapabilityFields,
    endpoints: Vec<EndpointFields>,
}

#[derive(Serialize)]
struct CapabilityFields {
    class: &'static str,
    master_capable: bool,
    rates: Vec<u32>,
    packet_times: Vec<u8>,
    max_tx_flows: u16,
    max_rx_flows: u16,
    ab: bool,
    max_unicast_destinations: u16,
}

#[derive(Serialize)]
struct EndpointFields {
    id_hex: Hex<[u8; 16]>,
    kind: &'static str,
    channels: u16,
}

#[derive(Serialize)]
struct AllocatorFields {
    next_flow_id: u32,
    reserved_flow_ids: Vec<u32>,
    reserved_groups: Vec<Ipv4Addr>,
}

/// The network address and prefix of an interface.
fn subnet(interface: Interface) -> Subnet {
    Subnet {
        address: interface.network(),
        prefix: interface.prefix,
    }
}

impl Serialize for Build {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let device = |device: &Device| {
            let caps = &device.capabilities;
            DeviceFields {
                device_hex: Hex(device.id.0),
                addr: SocketAddrV4::new(device.a.address, device.media_port),
                subnet: subnet(device.a),
                addr_b: device.b.map(|b| b.address),
                subnet_b: device.b.map(subnet),
                capabilities: CapabilityFields {
                    class: match caps.latency_class {
                        LatencyClass::Hardware => "hardware",
                        LatencyClass::Host => "host",
                    },
                    master_capable: caps.master_capable,
                    rates: caps.sample_rates.iter().map(|rate| rate.hz()).collect(),
                    packet_times: caps.packet_times.iter().map(|n| n.samples()).collect(),
                    max_tx_flows: caps.max_tx_flows,
                    max_rx_flows: caps.max_rx_flows,
                    ab: caps.ab,
                    max_unicast_destinations: caps.max_unicast_destinations,
                },
                endpoints: device
                    .endpoints
                    .iter()
                    .map(|&(id, kind, channels)| EndpointFields {
                        id_hex: Hex(id.0),
                        kind: match kind {
                            EndpointKind::Source => "source",
                            EndpointKind::Sink => "sink",
                        },
                        channels,
                    })
                    .collect(),
            }
        };
        BuildFields {
            rate: self.rate,
            master_hex: Hex(self.master.0),
            system_config: ConfigFields {
                latency_hardware: self.latency_hardware,
                latency_host: self.latency_host,
                multicast_range: self.multicast_range.into(),
            },
            devices: self.devices.iter().map(device).collect(),
            routes: self
                .routes
                .iter()
                .map(|route| {
                    (
                        Hex(route.source.endpoint.0),
                        route.source.channel,
                        Hex(route.sink.endpoint.0),
                        route.sink.channel,
                    )
                })
                .collect(),
            allocator: AllocatorFields {
                next_flow_id: self.allocator.next_flow_id.get(),
                reserved_flow_ids: self
                    .allocator
                    .reserved_flow_ids
                    .iter()
                    .map(|id| id.get())
                    .collect(),
                reserved_groups: self.allocator.reserved_groups.iter().copied().collect(),
            },
        }
        .serialize(serializer)
    }
}

/// The `build` output.
#[derive(Serialize)]
struct Tables {
    tables: Vec<DeviceTables>,
}

/// The flow halves of one device: `device-table` keys 1 and 2.
#[derive(Serialize)]
struct DeviceTables {
    device_hex: Hex<[u8; 8]>,
    tx_hex: Hex,
    tx_edn: String,
    rx_hex: Hex,
    rx_edn: String,
}

/// The error code of the set (vectors/README.md section 3.8).
fn code(error: PlanError) -> &'static str {
    match error {
        PlanError::Limit(_) | PlanError::NoGroup | PlanError::NoFlowId => "capacity",
        PlanError::Capability(_) => "capability",
        PlanError::UnknownEndpoint(_) => "unknown-endpoint",
        PlanError::BadReference => "bad-reference",
        PlanError::UnknownDevice(device) => {
            panic!("vector routes name registered devices, not {device}")
        }
    }
}

/// An encoded array of flow halves, with its diagnostic notation.
fn with_edn(bytes: Vec<u8>) -> (Hex, String) {
    let text = format::diagnostic(&bytes).expect("flow halves are one CBOR item");
    (Hex(bytes), text)
}

impl Operation for Build {
    const OP: &'static str = "build";
    type Output = Outcome<Tables>;

    fn run(&self) -> Outcome<Tables> {
        let topology = Topology {
            master: self.master,
            devices: self
                .devices
                .iter()
                .map(|device| {
                    let profile = DeviceProfile {
                        capabilities: device.capabilities.clone(),
                        addresses: DeviceAddresses {
                            a: device.a,
                            b: device.b,
                            control_port: CONTROL_PORT,
                            media_port: device.media_port,
                            product_port: PRODUCT_PORT,
                        },
                    };
                    (device.id, profile)
                })
                .collect(),
            hosts: self
                .devices
                .iter()
                .flat_map(|device| device.endpoints.iter().map(|&(id, ..)| (id, device.id)))
                .collect(),
        };
        let declarations: BTreeMap<EndpointId, EndpointDecl> = self
            .devices
            .iter()
            .flat_map(|device| &device.endpoints)
            .map(|&(id, kind, channel_count)| {
                let decl = EndpointDecl {
                    id,
                    kind,
                    channel_count,
                    label: String::new(),
                    channel_labels: None,
                };
                (id, decl)
            })
            .collect();
        let config = SystemConfig {
            latency_hardware: self.latency_hardware,
            latency_host: self.latency_host,
            multicast_range: self.multicast_range,
            ..SystemConfig::defaults(self.rate)
        };
        check_routes(self.routes.iter().copied(), &declarations)
            .and_then(|()| {
                let routes: RouteSet = self.routes.iter().copied().collect();
                plan_tables(&routes, &topology, &config, &self.allocator)
            })
            .map(|tables| Tables {
                tables: tables
                    .into_iter()
                    .map(|(device, tables)| {
                        let (tx_hex, tx_edn) = with_edn(cbor::encode(&tables.tx));
                        let (rx_hex, rx_edn) = with_edn(cbor::encode(&tables.rx));
                        DeviceTables {
                            device_hex: Hex(device.0),
                            tx_hex,
                            tx_edn,
                            rx_hex,
                            rx_edn,
                        }
                    })
                    .collect(),
            })
            .map_err(code)
            .into()
    }
}

/// Endpoint `n`: a UUID version 7.
const fn endpoint(n: u8) -> EndpointId {
    EndpointId([
        0x01, 0x92, 0xd4, 0xe0, 0x7b, 0x1a, 0x7c, 0x3e, 0x8f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, n,
    ])
}

const fn device_id(n: u8) -> DeviceId {
    DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, n])
}

/// The capabilities of a device of `class` with every rate and packet
/// time, 32 flows each way, no A/B and 8 unicast destinations.
fn capabilities(class: LatencyClass) -> Capabilities {
    Capabilities {
        latency_class: class,
        master_capable: true,
        sample_rates: SampleRate::ALL.to_vec(),
        packet_times: PacketTime::ALL.to_vec(),
        max_tx_flows: 32,
        max_rx_flows: 32,
        ab: false,
        max_unicast_destinations: 8,
        protected_receive: false,
        protected_send: false,
    }
}

/// Device `n` at 192.168.`subnet`.`n`/24, media port 5140, with no
/// endpoints.
fn device(n: u8, subnet: u8, class: LatencyClass) -> Device {
    Device {
        id: device_id(n),
        a: Interface {
            address: Ipv4Addr::new(192, 168, subnet, n),
            prefix: 24,
        },
        b: None,
        media_port: MEDIA_PORT,
        capabilities: capabilities(class),
        endpoints: Vec::new(),
    }
}

impl Device {
    fn source(mut self, endpoint: EndpointId, channels: u16) -> Self {
        self.endpoints
            .push((endpoint, EndpointKind::Source, channels));
        self
    }

    fn sink(mut self, endpoint: EndpointId, channels: u16) -> Self {
        self.endpoints
            .push((endpoint, EndpointKind::Sink, channels));
        self
    }

    /// Adds a path B interface at 10.`subnet`.0.`n`/24 and A/B support.
    fn ab(mut self, subnet: u8) -> Self {
        let [.., n] = self.id.0;
        self.b = Some(Interface {
            address: Ipv4Addr::new(10, subnet, 0, n),
            prefix: 24,
        });
        self.capabilities.ab = true;
        self
    }

    fn capabilities(mut self, change: impl FnOnce(&mut Capabilities)) -> Self {
        change(&mut self.capabilities);
        self
    }
}

/// Routes source channel `source_first + i` to sink channel `sink_first +
/// i` for `i` in `0..count`.
fn routes(
    source: EndpointId,
    source_first: u16,
    sink: EndpointId,
    sink_first: u16,
    count: u16,
) -> impl Iterator<Item = Route> {
    (0..count).map(move |i| Route {
        source: ChannelRef {
            endpoint: source,
            channel: source_first + i,
        },
        sink: ChannelRef {
            endpoint: sink,
            channel: sink_first + i,
        },
    })
}

/// A 96 kHz system with the default latencies and multicast range, the
/// default allocator, `master`, `devices` and `routes`.
fn build(master: u8, devices: Vec<Device>, routes: impl IntoIterator<Item = Route>) -> Build {
    let config = SystemConfig::defaults(SampleRate::Hz96000);
    Build {
        rate: SampleRate::Hz96000,
        master: device_id(master),
        latency_hardware: config.latency_hardware,
        latency_host: config.latency_host,
        multicast_range: config.multicast_range,
        devices,
        routes: routes.into_iter().collect(),
        allocator: Allocator::default(),
    }
}

fn flow_id(id: u32) -> FlowId {
    FlowId::new(id).expect("vector flow IDs are not 0")
}

/// The `flow-building` file.
pub(crate) fn generate() -> Rendered {
    use LatencyClass::{Hardware, Host};

    let (s1, s2, k1, k2, k3) = (
        endpoint(1),
        endpoint(2),
        endpoint(11),
        endpoint(12),
        endpoint(13),
    );
    let cases = [
        (
            "one-receiver-unicast",
            "Device 1 (master) sends 2 channels to one sink on device 2 in its subnet: one \
             hardware-class unicast flow, N = 3, L = 16.",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "two-receivers-multicast",
            "Two receivers in the sender's subnet get the same channel set: one multicast flow \
             with group 239.84.0.1, the lowest free address of the range (ROUTE-45).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware).sink(k1, 2),
                    device(3, 1, Hardware).sink(k2, 2),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
            ),
        ),
        (
            "receivers-different-sets",
            "Two receivers get different channels of one source: two unicast flows.",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 4),
                    device(2, 1, Hardware).sink(k1, 2),
                    device(3, 1, Hardware).sink(k2, 2),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 2, k2, 0, 2)),
            ),
        ),
        (
            "mixed-classes",
            "A hardware-class sender with a hardware-class and a host-class receiver: a \
             hardware-class flow (N = 3, L = 16) and a host-class flow (N = 12, L = 144) \
             (ROUTE-36 slowest).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware).sink(k1, 2),
                    device(3, 1, Host).sink(k2, 2),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
            ),
        ),
        (
            "host-master-hardware-devices",
            "A host-class master with two hardware-class devices: the flow between them is \
             host class (TIME-33, ROUTE-36).",
            build(
                1,
                vec![
                    device(1, 1, Host),
                    device(2, 1, Hardware).source(s1, 2),
                    device(3, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "hardware-different-subnets",
            "Two hardware-class devices in different subnets: a host-class unicast flow \
             (NET-02, ROUTE-36).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 2, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "split-above-frame-rule",
            "170 channels at N = 3, above the frame rule limit of 161: two consecutive flows \
             of 161 and 9 channels (WIRE-15, ROUTE-36 split).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 170),
                    device(2, 1, Hardware).sink(k1, 170),
                ],
                routes(s1, 0, k1, 0, 170),
            ),
        ),
        (
            "receivers-two-subnets",
            "Host-class devices: one receiver in the sender's subnet and one in another \
             subnet, with the same channel set. Fewer than two receivers can share multicast, \
             so one unicast flow has both destinations.",
            build(
                1,
                vec![
                    device(1, 1, Host).source(s1, 2),
                    device(2, 1, Host).sink(k1, 2),
                    device(3, 2, Host).sink(k2, 2),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
            ),
        ),
        (
            "multicast-and-unicast",
            "Host-class devices: two receivers in the sender's subnet share a multicast flow, \
             and a receiver in another subnet gets a unicast flow of the same channels.",
            build(
                1,
                vec![
                    device(1, 1, Host).source(s1, 2),
                    device(2, 1, Host).sink(k1, 2),
                    device(3, 1, Host).sink(k2, 2),
                    device(4, 2, Host).sink(k3, 2),
                ],
                routes(s1, 0, k1, 0, 2)
                    .chain(routes(s1, 0, k2, 0, 2))
                    .chain(routes(s1, 0, k3, 0, 2)),
            ),
        ),
        (
            "capability-excludes-default-packet-time",
            "The receiver does not list packet time 3, so the hardware-class flow uses the \
             next one, N = 6 (ROUTE-37).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware).sink(k1, 2).capabilities(|caps| {
                        caps.packet_times = vec![PacketTime::N6, PacketTime::N12];
                    }),
                ],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "ab-multicast",
            "A/B devices with path B interfaces: a multicast flow with the same group on both \
             paths (ROUTE-38, ROUTE-39, AB-02).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2).ab(1),
                    device(2, 1, Hardware).sink(k1, 2).ab(1),
                    device(3, 1, Hardware).sink(k2, 2).ab(1),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
            ),
        ),
        (
            "ab-and-single-path",
            "An A/B sender with an A/B receiver and a receiver without path B: an A/B unicast \
             flow and a path A unicast flow (ROUTE-36 AB key).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2).ab(1),
                    device(2, 1, Hardware).sink(k1, 2).ab(1),
                    device(3, 1, Hardware).sink(k2, 2),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
            ),
        ),
        (
            "rate-48k",
            "At 48 kHz the default latencies are 8 and 72 samples: a hardware-class flow with \
             N = 3 (2N <= 8) and a host-class flow with N = 12 (ROUTE-37, ROUTE-40).",
            Build {
                rate: SampleRate::Hz48000,
                latency_hardware: SystemConfig::defaults(SampleRate::Hz48000).latency_hardware,
                latency_host: SystemConfig::defaults(SampleRate::Hz48000).latency_host,
                ..build(
                    1,
                    vec![
                        device(1, 1, Hardware).source(s1, 2),
                        device(2, 1, Hardware).sink(k1, 2),
                        device(3, 1, Host).sink(k2, 2),
                    ],
                    routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
                )
            },
        ),
        (
            "self-route",
            "A source and a sink on the same device: a unicast flow from the device to itself \
             (ROUTE-36).",
            build(
                1,
                vec![device(1, 1, Hardware).source(s1, 2).sink(k1, 2)],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "same-source-twice",
            "Two sink channels of one receiver draw from the same source channel: one flow \
             position with two map entries (ROUTE-36).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 1),
                    device(2, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 0, 1).chain(routes(s1, 0, k1, 1, 1)),
            ),
        ),
        (
            "unicast-batches",
            "A sender that declares 1 unicast destination, with two receivers in other \
             subnets: one unicast flow per receiver (ROUTE-36 split by max_unicast_destinations).",
            build(
                1,
                vec![
                    device(1, 1, Host)
                        .source(s1, 2)
                        .capabilities(|caps| caps.max_unicast_destinations = 1),
                    device(2, 2, Host).sink(k1, 2),
                    device(3, 3, Host).sink(k2, 2),
                ],
                routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
            ),
        ),
        (
            "two-senders",
            "Two senders to one receiver: flows in sender order, with IDs 1 and 2.",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 1),
                    device(2, 1, Hardware).source(s2, 1),
                    device(3, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 0, 1).chain(routes(s2, 0, k1, 1, 1)),
            ),
        ),
        (
            "flow-id-wrap",
            "The flow ID counter is at 2^32 - 1 and IDs 1 and 2 are in use: the flows get IDs \
             4294967295 and 3 (ROUTE-44).",
            Build {
                allocator: Allocator {
                    next_flow_id: flow_id(u32::MAX),
                    reserved_flow_ids: BTreeSet::from([flow_id(1), flow_id(2)]),
                    reserved_groups: BTreeSet::new(),
                },
                ..build(
                    1,
                    vec![
                        device(1, 1, Hardware).source(s1, 1),
                        device(2, 1, Hardware).source(s2, 1),
                        device(3, 1, Hardware).sink(k1, 2),
                    ],
                    routes(s1, 0, k1, 0, 1).chain(routes(s2, 0, k1, 1, 1)),
                )
            },
        ),
        (
            "group-in-use",
            "Groups 239.84.0.1 and 239.84.0.2 are in use, and 239.212.0.3 has the same low 23 \
             bits as 239.84.0.3 (WIRE-18): the new flow gets 239.84.0.4 (ROUTE-45).",
            Build {
                allocator: Allocator {
                    reserved_groups: BTreeSet::from([
                        Ipv4Addr::new(239, 84, 0, 1),
                        Ipv4Addr::new(239, 84, 0, 2),
                        Ipv4Addr::new(239, 212, 0, 3),
                    ]),
                    ..Allocator::default()
                },
                ..build(
                    1,
                    vec![
                        device(1, 1, Hardware).source(s1, 2),
                        device(2, 1, Hardware).sink(k1, 2),
                        device(3, 1, Hardware).sink(k2, 2),
                    ],
                    routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
                )
            },
        ),
        (
            "unknown-endpoint",
            "A route to a sink endpoint that no device declares (ROUTE-35 step 1).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k2, 0, 1),
            ),
        ),
        (
            "bad-reference-channel",
            "A route to sink channel 2 of a 2-channel sink (ROUTE-35 step 1).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 2, 1),
            ),
        ),
        (
            "bad-reference-kind",
            "A route whose source is a sink endpoint (ROUTE-35 step 1).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).sink(k2, 2),
                    device(2, 1, Hardware).sink(k1, 2),
                ],
                routes(k2, 0, k1, 0, 1),
            ),
        ),
        (
            "no-packet-time",
            "The receiver lists only packet time 24, and 2 x 24 is above the hardware latency \
             of 16: no packet time fits (ROUTE-37).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 2),
                    device(2, 1, Hardware)
                        .sink(k1, 2)
                        .capabilities(|caps| caps.packet_times = vec![PacketTime::N24]),
                ],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "no-unicast-destinations",
            "A sender that declares 0 unicast destinations, with one unicast receiver \
             (ROUTE-36).",
            build(
                1,
                vec![
                    device(1, 1, Hardware)
                        .source(s1, 2)
                        .capabilities(|caps| caps.max_unicast_destinations = 0),
                    device(2, 1, Hardware).sink(k1, 2),
                ],
                routes(s1, 0, k1, 0, 2),
            ),
        ),
        (
            "rx-flow-limit",
            "Two senders to a receiver that declares 1 RX flow: the plan needs 2 (ROUTE-46).",
            build(
                1,
                vec![
                    device(1, 1, Hardware).source(s1, 1),
                    device(2, 1, Hardware).source(s2, 1),
                    device(3, 1, Hardware)
                        .sink(k1, 2)
                        .capabilities(|caps| caps.max_rx_flows = 1),
                ],
                routes(s1, 0, k1, 0, 1).chain(routes(s2, 0, k1, 1, 1)),
            ),
        ),
        (
            "no-free-group",
            "The multicast range 239.84.0.0/30 has two assignable groups, .1 and .2, and both \
             are in use (ROUTE-45).",
            Build {
                multicast_range: MulticastRange {
                    base: Ipv4Addr::new(239, 84, 0, 0),
                    prefix: 30,
                },
                allocator: Allocator {
                    reserved_groups: BTreeSet::from([
                        Ipv4Addr::new(239, 84, 0, 1),
                        Ipv4Addr::new(239, 84, 0, 2),
                    ]),
                    ..Allocator::default()
                },
                ..build(
                    1,
                    vec![
                        device(1, 1, Hardware).source(s1, 2),
                        device(2, 1, Hardware).sink(k1, 2),
                        device(3, 1, Hardware).sink(k2, 2),
                    ],
                    routes(s1, 0, k1, 0, 2).chain(routes(s1, 0, k2, 0, 2)),
                )
            },
        ),
    ];
    let vectors: Vec<Of<Build>> = cases
        .into_iter()
        .map(|(name, description, build)| Vector::new(format!("build-{name}"), description, build))
        .collect();

    VectorFile::new(SET, vectors).render()
}
