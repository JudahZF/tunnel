//! Which committed tables the PL engine can run, and how.
//!
//! The engine has one flow ID for receive and send, compile-time packet
//! time, channels and latency ([`super::PlShape`]), one destination and no
//! path B. Its sink channels are the device's sink endpoint channels in
//! declaration order, and the same for its source channels ([`Layout`]).
//! [`plan`] maps a device table to a [`Program`] or says why the engine
//! cannot run it: the control driver then answers the Stage `BUSY`.

use std::net::{Ipv4Addr, SocketAddrV4};

use tunnel_types::{
    ChannelRef, DeviceTable, Dscp, EndpointDecl, EndpointKind, FlowId, FlowRx, FlowTx, Generation,
    SampleRate,
};

use super::PlShape;

/// The engine's channels as the device declares them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    shape: PlShape,
    /// Sink channel i of the engine.
    sinks: Vec<ChannelRef>,
    /// Source channel i of the engine.
    sources: Vec<ChannelRef>,
}

/// The endpoints do not cover the engine's channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the endpoints declare {sinks} sink and {sources} source channels, the PL engine has {channels} of each"
)]
pub struct LayoutError {
    /// Sink channels declared.
    pub sinks: usize,
    /// Source channels declared.
    pub sources: usize,
    /// The engine's C.
    pub channels: u16,
}

impl Layout {
    /// The engine's channels in `endpoints`: their sink channels, then
    /// their source channels, each in declaration order, must be exactly C.
    ///
    /// # Errors
    ///
    /// [`LayoutError`].
    pub fn new(shape: PlShape, endpoints: &[EndpointDecl]) -> Result<Self, LayoutError> {
        let channels = |kind| -> Vec<ChannelRef> {
            endpoints
                .iter()
                .filter(|endpoint| endpoint.kind == kind)
                .flat_map(|endpoint| {
                    (0..endpoint.channel_count).map(|channel| ChannelRef {
                        endpoint: endpoint.id,
                        channel,
                    })
                })
                .collect()
        };
        let (sinks, sources) = (channels(EndpointKind::Sink), channels(EndpointKind::Source));
        let c = usize::from(shape.channels);
        if sinks.len() != c || sources.len() != c {
            return Err(LayoutError {
                sinks: sinks.len(),
                sources: sources.len(),
                channels: shape.channels,
            });
        }
        Ok(Self {
            shape,
            sinks,
            sources,
        })
    }

    /// The shape.
    pub fn shape(&self) -> PlShape {
        self.shape
    }
}

/// Resolves the MAC address of a unicast destination.
pub trait Neighbors: Send {
    /// The MAC address of `address`, `None` when it is not known.
    fn mac(&mut self, address: Ipv4Addr) -> Option<[u8; 6]>;
}

/// The receive settings of a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RxProgram {
    /// The multicast group of the flow, `None` for unicast.
    pub group: Option<Ipv4Addr>,
}

/// The send settings of a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxProgram {
    /// The one destination.
    pub destination: SocketAddrV4,
    /// Its MAC address.
    pub mac: [u8; 6],
    /// The media DSCP of the system ([NET-04]).
    pub dscp: Dscp,
    /// The table's epoch, opaque to the PL.
    pub epoch: u32,
}

/// What the engine runs for one table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Program {
    /// The flow and its generation; `None` for a table with no flow.
    pub flow: Option<(FlowId, Generation)>,
    /// Receive, when the table has the RX half.
    pub rx: Option<RxProgram>,
    /// Send, when the table has the TX half.
    pub tx: Option<TxProgram>,
}

/// Why the engine cannot run a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unsupported {
    /// The system rate is not the engine's.
    #[error("system rate {0} Hz")]
    Rate(u32),
    /// More than one TX or RX half.
    #[error("{tx} TX and {rx} RX halves")]
    Flows {
        /// TX halves.
        tx: usize,
        /// RX halves.
        rx: usize,
    },
    /// A TX and an RX half with different flow IDs: the engine has one.
    #[error("TX flow {tx} and RX flow {rx}: the engine has one flow ID")]
    TwoFlowIds {
        /// The TX flow.
        tx: u32,
        /// The RX flow.
        rx: u32,
    },
    /// The packet time is not the engine's.
    #[error("packet time {0} samples")]
    PacketTime(u8),
    /// The declared latency is not the engine's.
    #[error("declared latency {0} samples")]
    Latency(u32),
    /// The channels do not map one to one onto the engine's.
    #[error("the flow's channels are not the engine's channels in order")]
    Channels,
    /// Not exactly one destination, or a path B copy.
    #[error("the TX half needs one path A destination")]
    Destinations,
    /// A unicast destination whose MAC address is not known.
    #[error("no MAC address for {0}")]
    Unresolved(Ipv4Addr),
}

/// The MAC address of an IPv4 multicast group (RFC 1112).
pub fn multicast_mac(group: Ipv4Addr) -> [u8; 6] {
    let [_, b, c, d] = group.octets();
    [0x01, 0x00, 0x5e, b & 0x7f, c, d]
}

fn check_tx(tx: &FlowTx, layout: &Layout) -> Result<SocketAddrV4, Unsupported> {
    if tx.packet_time != layout.shape.packet_time {
        return Err(Unsupported::PacketTime(tx.packet_time.samples()));
    }
    if tx.channels != layout.sources {
        return Err(Unsupported::Channels);
    }
    match tx.destinations.as_slice() {
        [destination] if destination.b.is_none() && !tx.ab => Ok(destination.a),
        _ => Err(Unsupported::Destinations),
    }
}

fn check_rx(rx: &FlowRx, layout: &Layout) -> Result<(), Unsupported> {
    if rx.packet_time != layout.shape.packet_time {
        return Err(Unsupported::PacketTime(rx.packet_time.samples()));
    }
    if rx.declared_latency != layout.shape.latency {
        return Err(Unsupported::Latency(rx.declared_latency));
    }
    let identity = rx.channel_count == layout.shape.channels
        && rx.map.len() == layout.sinks.len()
        && rx
            .map
            .iter()
            .all(|entry| layout.sinks.get(usize::from(entry.position)) == Some(&entry.sink));
    if !identity || rx.group_b.is_some() {
        return Err(Unsupported::Channels);
    }
    Ok(())
}

/// The program for `table` at system rate `rate`.
///
/// # Errors
///
/// The first reason why the engine cannot run it.
pub fn plan(
    table: &DeviceTable,
    rate: SampleRate,
    layout: &Layout,
    neighbors: &mut dyn Neighbors,
) -> Result<Program, Unsupported> {
    if rate != layout.shape.rate {
        return Err(Unsupported::Rate(rate.hz()));
    }
    let (tx, rx) = match (table.tx.as_slice(), table.rx.as_slice()) {
        (tx @ ([] | [_]), rx @ ([] | [_])) => (tx.first(), rx.first()),
        (tx, rx) => {
            return Err(Unsupported::Flows {
                tx: tx.len(),
                rx: rx.len(),
            });
        }
    };
    if let (Some(tx), Some(rx)) = (tx, rx)
        && tx.id != rx.id
    {
        return Err(Unsupported::TwoFlowIds {
            tx: tx.id.get(),
            rx: rx.id.get(),
        });
    }
    let mut program = Program::default();
    if let Some(rx) = rx {
        check_rx(rx, layout)?;
        program.flow = Some((rx.id, rx.generation));
        program.rx = Some(RxProgram { group: rx.group_a });
    }
    if let Some(tx) = tx {
        let destination = check_tx(tx, layout)?;
        let ip = *destination.ip();
        let mac = if ip.is_multicast() {
            multicast_mac(ip)
        } else {
            neighbors.mac(ip).ok_or(Unsupported::Unresolved(ip))?
        };
        program.flow = Some((tx.id, tx.generation));
        program.tx = Some(TxProgram {
            destination,
            mac,
            dscp: table.system_config.dscp_media,
            epoch: table.version.epoch.0,
        });
    }
    Ok(program)
}

#[cfg(test)]
mod tests {
    use tunnel_types::{
        ClockRole, Destination, DeviceId, EndpointId, Epoch, PacketTime, RoutePolicy, RxMap,
        SystemConfig, TableVersion, TxnId,
    };

    use super::*;

    const SHAPE: PlShape = PlShape {
        channels: 2,
        packet_time: PacketTime::N12,
        latency: 144,
        rate: SampleRate::Hz96000,
        internal_delay_ns: 0,
    };

    struct Known;
    impl Neighbors for Known {
        fn mac(&mut self, address: Ipv4Addr) -> Option<[u8; 6]> {
            (address == Ipv4Addr::new(10, 0, 0, 2)).then_some([2, 0, 0, 0, 0, 2])
        }
    }

    fn endpoint(n: u8, kind: EndpointKind) -> EndpointDecl {
        EndpointDecl {
            id: EndpointId([n; 16]),
            kind,
            channel_count: 1,
            label: String::new(),
            channel_labels: None,
        }
    }

    /// Two one-channel sinks (1, 2) and two one-channel sources (3, 4).
    fn layout() -> Layout {
        let endpoints = [1, 2, 3, 4].map(|n| {
            endpoint(
                n,
                if n <= 2 {
                    EndpointKind::Sink
                } else {
                    EndpointKind::Source
                },
            )
        });
        Layout::new(SHAPE, &endpoints).unwrap()
    }

    fn channel(n: u8) -> ChannelRef {
        ChannelRef {
            endpoint: EndpointId([n; 16]),
            channel: 0,
        }
    }

    fn rx(id: u32) -> FlowRx {
        FlowRx {
            id: FlowId::new(id).unwrap(),
            generation: Generation(3),
            packet_time: PacketTime::N12,
            channel_count: 2,
            map: vec![
                RxMap {
                    position: 0,
                    sink: channel(1),
                },
                RxMap {
                    position: 1,
                    sink: channel(2),
                },
            ],
            declared_latency: 144,
            sender: DeviceId([9; 8]),
            group_a: None,
            group_b: None,
            protect: None,
        }
    }

    fn tx(id: u32, to: Ipv4Addr) -> FlowTx {
        FlowTx {
            id: FlowId::new(id).unwrap(),
            generation: Generation(1),
            packet_time: PacketTime::N12,
            channels: vec![channel(3), channel(4)],
            destinations: vec![Destination {
                a: SocketAddrV4::new(to, 5140),
                b: None,
            }],
            ab: false,
            protected: false,
        }
    }

    fn table(tx: Vec<FlowTx>, rx: Vec<FlowRx>) -> DeviceTable {
        DeviceTable {
            version: TableVersion {
                epoch: Epoch(7),
                txn: TxnId(1),
            },
            tx,
            rx,
            active_endpoints: Vec::new(),
            clock_role: ClockRole {
                priority1: ClockRole::PRIORITY1_MASTER_CAPABLE,
                priority2: ClockRole::PRIORITY2_DEFAULT,
            },
            system_config: SystemConfig::defaults(SampleRate::Hz96000),
            route_policy: RoutePolicy::Open,
            protection: tunnel_types::ProtectGroups::none(),
        }
    }

    fn run(table: &DeviceTable) -> Result<Program, Unsupported> {
        plan(table, SampleRate::Hz96000, &layout(), &mut Known)
    }

    /// The engine runs one RX flow, one TX flow, or both halves of one
    /// flow ID, with the channels in the engine's order; a multicast
    /// destination needs no neighbor.
    #[test]
    fn plans_what_the_engine_runs() {
        let program = run(&table(vec![], vec![rx(5)])).unwrap();
        assert_eq!(program.flow, Some((FlowId::new(5).unwrap(), Generation(3))));
        assert_eq!(
            (program.rx, program.tx),
            (Some(RxProgram { group: None }), None)
        );
        let group = Ipv4Addr::new(239, 10, 1, 2);
        let program = run(&table(vec![tx(5, group)], vec![rx(5)])).unwrap();
        let sent = program.tx.unwrap();
        assert_eq!((sent.mac, sent.epoch), ([0x01, 0, 0x5e, 10, 1, 2], 7));
        assert_eq!(run(&table(vec![], vec![])), Ok(Program::default()));
    }

    /// Each limit of the engine is a refusal with its reason.
    #[test]
    fn refuses_what_the_engine_cannot_run() {
        let host = Ipv4Addr::new(10, 0, 0, 2);
        let cases: [(DeviceTable, Unsupported); 6] = [
            (
                table(vec![tx(6, host)], vec![rx(5)]),
                Unsupported::TwoFlowIds { tx: 6, rx: 5 },
            ),
            (
                table(vec![], vec![rx(5), rx(6)]),
                Unsupported::Flows { tx: 0, rx: 2 },
            ),
            (
                table(
                    vec![],
                    vec![FlowRx {
                        declared_latency: 16,
                        ..rx(5)
                    }],
                ),
                Unsupported::Latency(16),
            ),
            (
                table(
                    vec![],
                    vec![FlowRx {
                        map: vec![
                            RxMap {
                                position: 0,
                                sink: channel(2),
                            },
                            RxMap {
                                position: 1,
                                sink: channel(1),
                            },
                        ],
                        ..rx(5)
                    }],
                ),
                Unsupported::Channels,
            ),
            (
                table(
                    vec![FlowTx {
                        packet_time: PacketTime::N3,
                        ..tx(5, host)
                    }],
                    vec![],
                ),
                Unsupported::PacketTime(3),
            ),
            (
                table(vec![tx(5, Ipv4Addr::new(10, 0, 0, 3))], vec![]),
                Unsupported::Unresolved(Ipv4Addr::new(10, 0, 0, 3)),
            ),
        ];
        for (table, reason) in cases {
            assert_eq!(run(&table), Err(reason));
        }
        assert_eq!(
            plan(
                &table(vec![], vec![rx(5)]),
                SampleRate::Hz48000,
                &layout(),
                &mut Known
            ),
            Err(Unsupported::Rate(48_000))
        );
        let short = [endpoint(1, EndpointKind::Sink)];
        assert!(Layout::new(SHAPE, &short).is_err());
    }
}
