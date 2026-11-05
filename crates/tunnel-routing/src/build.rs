//! Flow building (05 sections 8.2 to 8.4).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};

use tunnel_types::{
    Capabilities, ChannelRef, Destination, DeviceAddresses, DeviceId, EndpointId, ErrorBody,
    ErrorCode, FlowId, FlowRx, FlowTx, Generation, GroupId, LatencyClass, PacketTime, ProtectGroup,
    ProtectGroups, ProtectRef, RxMap, Side, SystemConfig,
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

/// The protected groups that flow building uses ([ROUTE-88]): the groups,
/// and the arm count of each ([ROUTE-89]; absent means 0).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Protection {
    /// The protected groups of the system ([ROUTE-85]).
    pub groups: ProtectGroups,
    /// The arm count of each group.
    pub arms: BTreeMap<GroupId, u16>,
}

impl Protection {
    /// The `flow-rx` key 10 of a protected RX half of `group` with `side`.
    fn reference(&self, group: GroupId, side: Side) -> ProtectRef {
        match side {
            Side::Main => ProtectRef::Main {
                group,
                arm: self.arms.get(&group).copied().unwrap_or(0),
            },
            Side::Backup => ProtectRef::Backup { group },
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
    /// The group and role of a protected flow ([ROUTE-88]): its TX half gets
    /// `flow-tx` key 7 and its RX halves `flow-rx` key 10. `None` for a
    /// flow of normal routes.
    pub protect: Option<ProtectRef>,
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

/// The protection element P of a need key ([ROUTE-88]): `None` for a normal
/// route, else the group and role. `Ord` puts `None` first, then group ID
/// order, main before backup.
type Protect = Option<(GroupId, Side)>;

/// Key of the `need` map of [ROUTE-36] and [ROUTE-88]: (S, C, AB, P). Its
/// `Ord` is the build order: device, then class, then false before true,
/// then P.
type NeedKey = (DeviceId, LatencyClass, bool, Protect);

/// `need[(S, C, AB, P)][R]`: the sorted source channels.
type Need = BTreeMap<NeedKey, BTreeMap<DeviceId, BTreeSet<ChannelRef>>>;

/// The class, packet time and latency that every flow of one group has
/// ([ROUTE-88]): `Cg`, `Ng` and `Lg`.
#[derive(Clone, Copy)]
struct GroupTiming {
    class: LatencyClass,
    packet_time: PacketTime,
    latency: u32,
}

/// `Cg`, `Ng` and `Lg` of [ROUTE-88] for group `group` with the hosts of its
/// protected sinks `receivers`.
fn group_timing(
    group: &ProtectGroup,
    receivers: &BTreeSet<DeviceId>,
    topology: &Topology,
    config: &SystemConfig,
) -> Result<GroupTiming, PlanError> {
    let main = topology.host(group.main)?;
    let backup = topology.host(group.backup)?;
    let (sm, sb) = (topology.device(main)?, topology.device(backup)?);
    let profiles = receivers
        .iter()
        .map(|&r| topology.device(r))
        .collect::<Result<Vec<_>, _>>()?;
    let host_master = topology.device(topology.master)?.class() == LatencyClass::Host;
    let split = profiles.iter().any(|r| !subnet(sm, r) || !subnet(sb, r));
    let class = if host_master || split {
        LatencyClass::Host
    } else {
        profiles
            .iter()
            .map(|p| p.class())
            .fold(sm.class().max(sb.class()), LatencyClass::max)
    };
    let latency = config.latency(class);
    let caps: Vec<&Capabilities> = [&sm.capabilities, &sb.capabilities]
        .into_iter()
        .chain(profiles.iter().map(|p| &p.capabilities))
        .collect();
    let packet_time = packet_time(class, &caps, latency).ok_or(PlanError::Capability(main))?;
    Ok(GroupTiming {
        class,
        packet_time,
        latency,
    })
}

/// Builds flows from routes. Implements the algorithm of [ROUTE-36] step
/// by step, with the packet time of [ROUTE-37], the latency of [ROUTE-40]
/// and the protected routes of [ROUTE-88]. The result is in the order the
/// algorithm adds flows.
///
/// A route from the main endpoint of a group of `protection` is a
/// protected route ([ROUTE-87]): it adds a main need from the main sender
/// and a backup need from the same channel index of the backup endpoint,
/// both with the group's `Ng` and `Lg`.
///
/// # Errors
///
/// - [`PlanError::UnknownEndpoint`] when a route's endpoint has no host.
/// - [`PlanError::UnknownDevice`] when a host is not registered.
/// - [`PlanError::Capability`] with the sender, when no packet time fits
///   (key 2 = S; for a group, its main sender), or when the sender declares
///   0 unicast destinations but needs one.
pub fn build(
    routes: &RouteSet,
    topology: &Topology,
    config: &SystemConfig,
    protection: &Protection,
) -> Result<Vec<PlannedFlow>, PlanError> {
    let timing = protected_timing(routes, topology, config, protection)?;
    let (need, sinks) = needs(routes, topology, protection, &timing)?;

    let mut planned = Vec::new();
    for (&(s, class, ab, p), receivers) in &need {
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
            let (n, latency) = if let Some(group) = p.and_then(|(group, _)| timing.get(&group)) {
                (group.packet_time, group.latency)
            } else {
                let latency = config.latency(class);
                let n = packet_time(class, &caps, latency).ok_or(PlanError::Capability(s))?;
                (n, latency)
            };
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
                protect: p,
                reference: p.map(|(group, side)| protection.reference(group, side)),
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

/// The sinks on R of each source channel, per protection element P.
type Sinks = BTreeMap<(DeviceId, Protect, ChannelRef), BTreeSet<ChannelRef>>;

/// The need map of [ROUTE-36] with the protected needs of [ROUTE-88], and
/// the sinks on R of each source channel of each P.
fn needs(
    routes: &RouteSet,
    topology: &Topology,
    protection: &Protection,
    timing: &BTreeMap<GroupId, GroupTiming>,
) -> Result<(Need, Sinks), PlanError> {
    // need[(S, C, AB, P)][R] = sorted set of source channels.
    let mut need: Need = BTreeMap::new();
    let mut sinks: Sinks = BTreeMap::new();
    let mut add = |s: DeviceId, class, p: Protect, r: DeviceId, source, sink| {
        let ab = topology.device(s)?.ab() && topology.device(r)?.ab();
        need.entry((s, class, ab, p))
            .or_default()
            .entry(r)
            .or_default()
            .insert(source);
        sinks.entry((r, p, source)).or_default().insert(sink);
        Ok::<(), PlanError>(())
    };
    for route in routes.iter() {
        let s = topology.host(route.source.endpoint)?;
        let r = topology.host(route.sink.endpoint)?;
        let group = protection.groups.with_main(route.source.endpoint);
        match group.and_then(|g| Some((g, timing.get(&g.id)?))) {
            Some((group, timing)) => {
                let backup = ChannelRef {
                    endpoint: group.backup,
                    channel: route.source.channel,
                };
                let sb = topology.host(group.backup)?;
                let main = Some((group.id, Side::Main));
                add(s, timing.class, main, r, route.source, route.sink)?;
                let backup_p = Some((group.id, Side::Backup));
                add(sb, timing.class, backup_p, r, backup, route.sink)?;
            }
            None => add(
                s,
                topology.flow_class(s, r)?,
                None,
                r,
                route.source,
                route.sink,
            )?,
        }
    }
    Ok((need, sinks))
}

/// `Cg`, `Ng` and `Lg` of each group with protected routes ([ROUTE-88]).
fn protected_timing(
    routes: &RouteSet,
    topology: &Topology,
    config: &SystemConfig,
    protection: &Protection,
) -> Result<BTreeMap<GroupId, GroupTiming>, PlanError> {
    // Rg of each group with protected routes.
    let mut protected: BTreeMap<GroupId, (&ProtectGroup, BTreeSet<DeviceId>)> = BTreeMap::new();
    for route in routes.iter() {
        if let Some(group) = protection.groups.with_main(route.source.endpoint) {
            let r = topology.host(route.sink.endpoint)?;
            protected
                .entry(group.id)
                .or_insert((group, BTreeSet::new()))
                .1
                .insert(r);
        }
    }
    protected
        .iter()
        .map(|(id, (group, receivers))| {
            Ok((*id, group_timing(group, receivers, topology, config)?))
        })
        .collect()
}

/// The values that every flow of one (S, C, AB, P, X) group shares.
struct Template<'a> {
    sender: DeviceId,
    packet_time: PacketTime,
    class: LatencyClass,
    ab: bool,
    latency: u32,
    protect: Protect,
    reference: Option<ProtectRef>,
    sinks: &'a Sinks,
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
                            .get(&(device, self.protect, *source))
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
            protect: self.reference,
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
    /// `[group, S.media port]`, also on path B when AB. A protected flow's
    /// TX half gets key 7 ([ROUTE-88]).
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
            protected: flow.protect.is_some(),
        })
    }

    /// Makes the RX half for one receiver. Implements the RX column of
    /// [ROUTE-38]: channel count, map, latency L, sender S, the group on
    /// path A (multicast) and path B (multicast and AB), and key 10 of a
    /// protected flow ([ROUTE-88]).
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
            protect: flow.protect,
        }
    }
}
