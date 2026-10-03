//! Flow building (05 sections 8.2 to 8.4).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};

use tunnel_types::{
    Capabilities, ChannelRef, Destination, DeviceAddresses, DeviceId, EndpointId, ErrorBody,
    ErrorCode, FlowId, FlowRx, FlowTx, Generation, LatencyClass, PacketTime, RxMap, SystemConfig,
};

use crate::routes::RouteSet;

/// What the master knows about a registered device for flow building: its
/// Register capabilities and addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceProfile {
    /// Capabilities (`register` key 1).
    pub capabilities: Capabilities,
    /// Addresses (`register` key 2).
    pub addresses: DeviceAddresses,
}

impl DeviceProfile {
    /// Returns the latency class of the device (capabilities key 0).
    pub fn class(&self) -> LatencyClass {
        self.capabilities.latency_class
    }

    /// Returns `ab(d)` of [ROUTE-36]: the device supports A/B and registered
    /// a path B interface.
    pub fn ab(&self) -> bool {
        self.capabilities.ab && self.addresses.b.is_some()
    }

    /// Returns the path A media socket address ([WIRE-17]).
    pub fn media_a(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.addresses.a.address, self.addresses.media_port)
    }

    /// Returns the path B media socket address, when the device has path B.
    pub fn media_b(&self) -> Option<SocketAddrV4> {
        self.addresses
            .b
            .map(|b| SocketAddrV4::new(b.address, self.addresses.media_port))
    }

    /// Returns the path A control socket address.
    pub fn control_a(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.addresses.a.address, self.addresses.control_port)
    }
}

/// `subnet(s, r)` of [ROUTE-36]: the path A interfaces have the same prefix
/// length and the same network address.
pub fn subnet(s: &DeviceProfile, r: &DeviceProfile) -> bool {
    s.addresses.a.same_subnet(&r.addresses.a)
}

/// `lan(s, r)` of [ROUTE-36]: `subnet(s, r)`, the same media port
/// ([WIRE-20]), and, when both have path B, the same path B subnet
/// ([WIRE-19]).
pub fn lan(s: &DeviceProfile, r: &DeviceProfile) -> bool {
    subnet(s, r)
        && s.addresses.media_port == r.addresses.media_port
        && match (s.addresses.b, r.addresses.b) {
            (Some(sb), Some(rb)) => sb.same_subnet(&rb),
            _ => true,
        }
}

/// The registry view that flow building needs: the master, the registered
/// devices and the active host of each endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Topology {
    /// The device that is master.
    pub master: DeviceId,
    /// Registered devices.
    pub devices: BTreeMap<DeviceId, DeviceProfile>,
    /// `host(e)`: the active host of each endpoint.
    pub hosts: BTreeMap<EndpointId, DeviceId>,
}

impl Topology {
    /// Returns the profile of a registered device.
    ///
    /// # Errors
    ///
    /// [`PlanError::UnknownDevice`] when the device is not registered.
    pub fn device(&self, id: DeviceId) -> Result<&DeviceProfile, PlanError> {
        self.devices.get(&id).ok_or(PlanError::UnknownDevice(id))
    }

    /// Returns `host(e)`.
    ///
    /// # Errors
    ///
    /// [`PlanError::UnknownEndpoint`] when the endpoint has no active host.
    pub fn host(&self, endpoint: EndpointId) -> Result<DeviceId, PlanError> {
        self.hosts
            .get(&endpoint)
            .copied()
            .ok_or(PlanError::UnknownEndpoint(endpoint))
    }

    /// Returns the class `C` of a flow from `sender` to `receiver`
    /// ([ROUTE-36]): host under a host-class master or between subnets
    /// ([TIME-33], [NET-02]), else the slowest class of the two.
    ///
    /// # Errors
    ///
    /// [`PlanError::UnknownDevice`] when a device is not registered.
    pub fn flow_class(
        &self,
        sender: DeviceId,
        receiver: DeviceId,
    ) -> Result<LatencyClass, PlanError> {
        let master = self.device(self.master)?.class();
        let (s, r) = (self.device(sender)?, self.device(receiver)?);
        Ok(if master == LatencyClass::Host || !subnet(s, r) {
            LatencyClass::Host
        } else {
            // `Ord` puts hardware first, so the slowest class is the larger.
            s.class().max(r.class())
        })
    }
}

/// Errors of master planning: flow building, the diff and the limit check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// An endpoint is not declared or has no active host.
    #[error("endpoint {0} has no active host")]
    UnknownEndpoint(EndpointId),
    /// A device is not in the registry.
    #[error("device {0} is not registered")]
    UnknownDevice(DeviceId),
    /// No packet time fits the sender, the receivers and the latency
    /// ([ROUTE-37]), or the sender declares no unicast destinations. Holds
    /// the sender.
    #[error("no packet time or destination fits sender {0}")]
    Capability(DeviceId),
    /// The device would hold more TX or RX halves than it declares
    /// ([ROUTE-46]).
    #[error("device {0} would exceed its flow limit")]
    Limit(DeviceId),
    /// No multicast group is free in the configured range ([ROUTE-45]).
    #[error("no free multicast group")]
    NoGroup,
    /// Every flow ID is in use ([ROUTE-44]).
    #[error("no free flow ID")]
    NoFlowId,
    /// A route's source is not a source endpoint, its sink is not a sink
    /// endpoint, or a channel index is not below the channel count
    /// ([ROUTE-35]).
    #[error("route references a wrong endpoint kind or channel")]
    BadReference,
}

impl PlanError {
    /// Returns the error code for the `error` body (key 0).
    pub const fn code(self) -> ErrorCode {
        match self {
            Self::UnknownEndpoint(_) => ErrorCode::UnknownEndpoint,
            Self::UnknownDevice(_) => ErrorCode::UnknownDevice,
            Self::Capability(_) => ErrorCode::Capability,
            Self::Limit(_) | Self::NoGroup | Self::NoFlowId => ErrorCode::Limit,
            Self::BadReference => ErrorCode::BadReference,
        }
    }

    /// Returns the device for `error` key 2, when the error names one.
    pub const fn device(self) -> Option<DeviceId> {
        match self {
            Self::UnknownDevice(device) | Self::Capability(device) | Self::Limit(device) => {
                Some(device)
            }
            Self::UnknownEndpoint(_) | Self::NoGroup | Self::NoFlowId | Self::BadReference => None,
        }
    }
}

impl From<PlanError> for ErrorBody {
    /// The Error reply to the client: key 0 and, when the error names a
    /// device, key 2 ([CTL-38]).
    fn from(error: PlanError) -> Self {
        Self {
            device: error.device(),
            ..error.code().into()
        }
    }
}

/// Unicast or multicast delivery of a flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FlowKind {
    /// One destination per receiver.
    Unicast,
    /// One multicast group for every receiver.
    Multicast,
}

/// One receiver of a planned flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedReceiver {
    /// The receiving device.
    pub device: DeviceId,
    /// `flow-rx` key 4: `[pos, sink]` for each route from the flow's
    /// channel at `pos` to a sink on this device, sorted by pos, then sink
    /// ([ROUTE-38]).
    pub map: Vec<RxMap>,
}

/// A flow that [`build()`] plans, before it has an ID ([ROUTE-36]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedFlow {
    /// Unicast or multicast.
    pub kind: FlowKind,
    /// The sending device S.
    pub sender: DeviceId,
    /// The ordered source channels: one slice of the channel set X.
    pub channels: Vec<ChannelRef>,
    /// The receivers, in device order.
    pub receivers: Vec<PlannedReceiver>,
    /// Packet time N.
    pub packet_time: PacketTime,
    /// Flow class C.
    pub class: LatencyClass,
    /// AB: send on path B as well.
    pub ab: bool,
    /// Declared latency L in samples ([ROUTE-40]).
    pub latency: u32,
}

impl PlannedFlow {
    /// Returns true when both flows have the same set of receiving devices.
    pub(crate) fn same_receivers<'a>(
        &self,
        devices: impl ExactSizeIterator<Item = &'a DeviceId>,
    ) -> bool {
        devices.len() == self.receivers.len()
            && devices.zip(&self.receivers).all(|(d, r)| *d == r.device)
    }
}

/// `packet_time(C, D, cfg)` of [ROUTE-37]: the first packet time in the
/// preference list of `class` that every device in `devices` declares
/// (capabilities key 3) and for which 2 × N ≤ `latency`.
pub fn packet_time(
    class: LatencyClass,
    devices: &[&Capabilities],
    latency: u32,
) -> Option<PacketTime> {
    const HARDWARE: [PacketTime; 4] = [
        PacketTime::N3,
        PacketTime::N6,
        PacketTime::N12,
        PacketTime::N24,
    ];
    const HOST: [PacketTime; 4] = [
        PacketTime::N12,
        PacketTime::N24,
        PacketTime::N6,
        PacketTime::N3,
    ];
    let preference = match class {
        LatencyClass::Hardware => HARDWARE,
        LatencyClass::Host => HOST,
    };
    preference.into_iter().find(|n| {
        2 * u32::from(n.samples()) <= latency
            && devices.iter().all(|caps| caps.packet_times.contains(n))
    })
}

/// Key of the `need` map of [ROUTE-36]: (S, C, AB). Its `Ord` is the build
/// order: device, then class, then false before true.
type NeedKey = (DeviceId, LatencyClass, bool);

/// Builds flows from routes. Implements the algorithm of [ROUTE-36] step
/// by step, with the packet time of [ROUTE-37] and the latency of
/// [ROUTE-40]. The result is in the order the algorithm adds flows.
///
/// # Errors
///
/// - [`PlanError::UnknownEndpoint`] when a route's endpoint has no host.
/// - [`PlanError::UnknownDevice`] when a host is not registered.
/// - [`PlanError::Capability`] with the sender, when no packet time fits
///   (key 2 = S), or when the sender declares 0 unicast destinations but
///   needs one.
pub fn build(
    routes: &RouteSet,
    topology: &Topology,
    config: &SystemConfig,
) -> Result<Vec<PlannedFlow>, PlanError> {
    // need[(S, C, AB)][R] = sorted set of source channels.
    let mut need: BTreeMap<NeedKey, BTreeMap<DeviceId, BTreeSet<ChannelRef>>> = BTreeMap::new();
    // The sinks on R of each source channel, for the RX maps.
    let mut sinks: BTreeMap<(DeviceId, ChannelRef), BTreeSet<ChannelRef>> = BTreeMap::new();
    for route in routes.iter() {
        let s = topology.host(route.source.endpoint)?;
        let r = topology.host(route.sink.endpoint)?;
        let class = topology.flow_class(s, r)?;
        let ab = topology.device(s)?.ab() && topology.device(r)?.ab();
        need.entry((s, class, ab))
            .or_default()
            .entry(r)
            .or_default()
            .insert(route.source);
        sinks
            .entry((r, route.source))
            .or_default()
            .insert(route.sink);
    }

    let mut planned = Vec::new();
    for (&(s, class, ab), receivers) in &need {
        let sender = topology.device(s)?;
        // Group receivers by identical channel set X. BTreeMap order is the
        // channel list order of [ROUTE-36]; receivers stay in device order.
        let mut groups: BTreeMap<Vec<ChannelRef>, Vec<DeviceId>> = BTreeMap::new();
        for (&r, set) in receivers {
            groups
                .entry(set.iter().copied().collect())
                .or_default()
                .push(r);
        }
        for (x, rs) in &groups {
            let profiles = rs
                .iter()
                .map(|&r| topology.device(r))
                .collect::<Result<Vec<_>, _>>()?;
            let caps: Vec<&Capabilities> = core::iter::once(&sender.capabilities)
                .chain(profiles.iter().map(|p| &p.capabilities))
                .collect();
            let latency = config.latency(class);
            let n = packet_time(class, &caps, latency).ok_or(PlanError::Capability(s))?;
            let m = usize::from(n.max_channels());
            let mut mc = Vec::new();
            let mut uc = Vec::new();
            for (&r, profile) in rs.iter().zip(&profiles) {
                if lan(sender, profile) {
                    mc.push(r);
                } else {
                    uc.push(r);
                }
            }
            let template = Template {
                sender: s,
                packet_time: n,
                class,
                ab,
                latency,
                sinks: &sinks,
            };
            if mc.len() >= 2 {
                for slice in x.chunks(m) {
                    planned.push(template.flow(FlowKind::Multicast, slice, &mc));
                }
            } else {
                uc.append(&mut mc);
                uc.sort_unstable();
            }
            let k = usize::from(sender.capabilities.max_unicast_destinations);
            if k == 0 && !uc.is_empty() {
                return Err(PlanError::Capability(s));
            }
            for batch in uc.chunks(k.max(1)) {
                for slice in x.chunks(m) {
                    planned.push(template.flow(FlowKind::Unicast, slice, batch));
                }
            }
        }
    }
    Ok(planned)
}

/// The values that every flow of one (S, C, AB, X) group shares.
struct Template<'a> {
    sender: DeviceId,
    packet_time: PacketTime,
    class: LatencyClass,
    ab: bool,
    latency: u32,
    sinks: &'a BTreeMap<(DeviceId, ChannelRef), BTreeSet<ChannelRef>>,
}

impl Template<'_> {
    fn flow(&self, kind: FlowKind, slice: &[ChannelRef], receivers: &[DeviceId]) -> PlannedFlow {
        let receivers = receivers
            .iter()
            .map(|&device| PlannedReceiver {
                device,
                // Positions go up to 160, so the u16 counter cannot wrap.
                map: (0u16..)
                    .zip(slice)
                    .flat_map(|(position, source)| {
                        self.sinks
                            .get(&(device, *source))
                            .into_iter()
                            .flatten()
                            .map(move |&sink| RxMap { position, sink })
                    })
                    .collect(),
            })
            .collect();
        PlannedFlow {
            kind,
            sender: self.sender,
            channels: slice.to_vec(),
            receivers,
            packet_time: self.packet_time,
            class: self.class,
            ab: self.ab,
            latency: self.latency,
        }
    }
}

/// How an assigned flow reaches its receivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Delivery {
    /// One destination per receiver.
    Unicast,
    /// One multicast group, the same on path A and path B ([ROUTE-39]).
    Multicast {
        /// The group address.
        group: Ipv4Addr,
    },
}

/// A planned flow with its flow ID, generation and group ([ROUTE-42]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssignedFlow {
    /// The planned flow.
    pub flow: PlannedFlow,
    /// Flow ID.
    pub id: FlowId,
    /// Generation.
    pub generation: Generation,
    /// Unicast, or multicast with its group.
    pub delivery: Delivery,
}

impl AssignedFlow {
    /// Makes the TX half for the sender. Implements the TX column of
    /// [ROUTE-38] and [AB-02]: unicast destinations in device order with a
    /// path B address when AB; one multicast destination
    /// `[group, S.media port]`, also on path B when AB.
    ///
    /// # Errors
    ///
    /// [`PlanError::UnknownDevice`] when the sender or a receiver is not in
    /// `topology`.
    pub fn tx_half(&self, topology: &Topology) -> Result<FlowTx, PlanError> {
        let flow = &self.flow;
        let destinations = match self.delivery {
            Delivery::Unicast => flow
                .receivers
                .iter()
                .map(|r| {
                    let profile = topology.device(r.device)?;
                    Ok(Destination {
                        a: profile.media_a(),
                        b: if flow.ab { profile.media_b() } else { None },
                    })
                })
                .collect::<Result<Vec<_>, PlanError>>()?,
            Delivery::Multicast { group } => {
                let port = topology.device(flow.sender)?.addresses.media_port;
                let address = SocketAddrV4::new(group, port);
                alloc::vec![Destination {
                    a: address,
                    b: flow.ab.then_some(address),
                }]
            }
        };
        Ok(FlowTx {
            id: self.id,
            generation: self.generation,
            packet_time: flow.packet_time,
            channels: flow.channels.clone(),
            destinations,
            ab: flow.ab,
        })
    }

    /// Makes the RX half for one receiver. Implements the RX column of
    /// [ROUTE-38]: channel count, map, latency L, sender S, and the group on
    /// path A (multicast) and path B (multicast and AB).
    pub fn rx_half(&self, receiver: &PlannedReceiver) -> FlowRx {
        let flow = &self.flow;
        let group = match self.delivery {
            Delivery::Unicast => None,
            Delivery::Multicast { group } => Some(group),
        };
        FlowRx {
            id: self.id,
            generation: self.generation,
            packet_time: flow.packet_time,
            // A slice holds at most 161 channels ([WIRE-15]).
            channel_count: u16::try_from(flow.channels.len()).unwrap_or(u16::MAX),
            map: receiver.map.clone(),
            declared_latency: flow.latency,
            sender: flow.sender,
            group_a: group,
            group_b: group.filter(|_| flow.ab),
        }
    }
}
