//! Flow building, halves, diff and allocation (05 sections 8.2 to 8.5).
//! The `plan_tables` cases are the "must include" cases of the
//! `flow-building` vector set (vectors/README.md section 3.8).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4};

use common::{
    addresses, addresses_ab, ch, dev, ep, hardware, host, profile, routes, topology,
    with_packet_times,
};
use tunnel_routing::{
    Allocator, CurrentFlow, FlowTables, PlanError, Protection, RouteSet, Topology, build,
    check_routes, diff, plan_tables,
};
use tunnel_types::cbor;
use tunnel_types::{
    Destination, DeviceId, ErrorCode, FlowId, FlowRx, FlowTx, Generation, MulticastRange,
    PacketTime, Route, RxMap, SampleRate, SystemConfig,
};

const A: u8 = 1;
const B: u8 = 2;
const C: u8 = 3;
const H: u8 = 4;
const X: u8 = 5;

/// A (hardware source), B and C (hardware sinks), H (host sink), all in
/// 10.0.0.0/24, and X (hardware sink) in 10.0.1.0/24.
fn system(master: u8) -> Topology {
    topology(
        dev(master),
        &[
            (
                dev(A),
                profile(hardware(), addresses([10, 0, 0, 1])),
                &[ep(0xa1), ep(0xa2)],
            ),
            (
                dev(B),
                profile(hardware(), addresses([10, 0, 0, 2])),
                &[ep(0xb1)],
            ),
            (
                dev(C),
                profile(hardware(), addresses([10, 0, 0, 3])),
                &[ep(0xc1)],
            ),
            (
                dev(H),
                profile(host(), addresses([10, 0, 0, 4])),
                &[ep(0xd1), ep(0xd2)],
            ),
            (
                dev(X),
                profile(hardware(), addresses([10, 0, 1, 5])),
                &[ep(0xe1)],
            ),
        ],
    )
}

fn config() -> SystemConfig {
    SystemConfig::defaults(SampleRate::Hz96000)
}

fn plan(
    topology: &Topology,
    routes: Vec<Route>,
) -> Result<BTreeMap<DeviceId, FlowTables>, PlanError> {
    plan_tables(
        &RouteSet::from_iter(routes),
        topology,
        &config(),
        &Allocator::default(),
    )
}

fn flow(id: u32) -> FlowId {
    FlowId::new(id).unwrap()
}

fn unicast(address: [u8; 4]) -> Destination {
    Destination {
        a: SocketAddrV4::new(Ipv4Addr::from(address), 5140),
        b: None,
    }
}

fn rx(id: u32, packet_time: PacketTime, count: u16, map: Vec<RxMap>, latency: u32) -> FlowRx {
    FlowRx {
        id: flow(id),
        generation: Generation(0),
        packet_time,
        channel_count: count,
        map,
        declared_latency: latency,
        sender: dev(A),
        group_a: None,
        group_b: None,
        protect: None,
    }
}

fn map(position: u16, endpoint: u8, channel: u16) -> RxMap {
    RxMap {
        position,
        sink: ch(ep(endpoint), channel),
    }
}

/// One receiver: a hardware-class unicast flow with N = 3 and L = 16
/// (96 kHz defaults). The TX half is checked byte for byte.
#[test]
fn one_receiver_is_unicast() {
    let tables = plan(&system(A), routes(ep(0xa1), ep(0xb1), 0, 1)).unwrap();
    let tx = FlowTx {
        id: flow(1),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channels: vec![ch(ep(0xa1), 0)],
        destinations: vec![unicast([10, 0, 0, 2])],
        ab: false,
        protected: false,
    };
    assert_eq!(tables[&dev(A)].tx, std::slice::from_ref(&tx));
    assert_eq!(
        tables[&dev(B)].rx,
        [rx(1, PacketTime::N3, 1, vec![map(0, 0xb1, 0)], 16)]
    );
    assert!(tables[&dev(C)].tx.is_empty() && tables[&dev(C)].rx.is_empty());
    let expected = hex::decode(
        "a6000101000203038182 50a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1 00 \
         0481a1008244 0a000002 191414 05f4"
            .replace(' ', ""),
    )
    .unwrap();
    assert_eq!(cbor::encode(&tx), expected);
}

/// Two receivers with the same channel set in the sender's LAN: one
/// multicast flow on the lowest group of the range that is not its first
/// address ([ROUTE-45]), sent to the sender's media port.
#[test]
fn same_channel_set_is_multicast() {
    let mut list = routes(ep(0xa1), ep(0xb1), 0, 2);
    list.extend(routes(ep(0xa1), ep(0xc1), 0, 2));
    let tables = plan(&system(A), list).unwrap();
    let group = Ipv4Addr::new(239, 84, 0, 1);
    assert_eq!(
        tables[&dev(A)].tx[0].destinations,
        [Destination {
            a: SocketAddrV4::new(group, 5140),
            b: None
        }]
    );
    for (device, sink) in [(B, 0xb1), (C, 0xc1)] {
        let mut expected = rx(
            1,
            PacketTime::N3,
            2,
            vec![map(0, sink, 0), map(1, sink, 1)],
            16,
        );
        expected.group_a = Some(group);
        assert_eq!(tables[&dev(device)].rx, [expected]);
    }
}

/// Receivers with different channel sets get one flow each, in channel
/// list order.
#[test]
fn different_sets_get_separate_flows() {
    let list = vec![
        Route {
            source: ch(ep(0xa1), 1),
            sink: ch(ep(0xb1), 0),
        },
        Route {
            source: ch(ep(0xa1), 0),
            sink: ch(ep(0xc1), 0),
        },
    ];
    let tables = plan(&system(A), list).unwrap();
    let tx = &tables[&dev(A)].tx;
    assert_eq!(tx[0].channels, [ch(ep(0xa1), 0)]);
    assert_eq!(tx[0].destinations, [unicast([10, 0, 0, 3])]);
    assert_eq!(tx[1].channels, [ch(ep(0xa1), 1)]);
    assert_eq!(tx[1].destinations, [unicast([10, 0, 0, 2])]);
}

/// A hardware sender and a host receiver: a host-class flow, N = 12 (the
/// first host preference) and L = 144.
#[test]
fn mixed_classes_use_host_class() {
    let tables = plan(&system(A), routes(ep(0xa1), ep(0xd1), 0, 1)).unwrap();
    assert_eq!(
        tables[&dev(H)].rx,
        [rx(1, PacketTime::N12, 1, vec![map(0, 0xd1, 0)], 144)]
    );
}

/// A host-class master makes every flow host class ([TIME-33]), also
/// between two hardware-class devices.
#[test]
fn host_master_makes_host_flows() {
    let tables = plan(&system(H), routes(ep(0xa1), ep(0xb1), 0, 1)).unwrap();
    assert_eq!(
        tables[&dev(B)].rx,
        [rx(1, PacketTime::N12, 1, vec![map(0, 0xb1, 0)], 144)]
    );
}

/// Two hardware-class devices in different subnets: a host-class unicast
/// flow ([NET-02]).
#[test]
fn other_subnet_is_host_unicast() {
    let tables = plan(&system(A), routes(ep(0xa1), ep(0xe1), 0, 1)).unwrap();
    assert_eq!(tables[&dev(A)].tx[0].packet_time, PacketTime::N12);
    assert_eq!(tables[&dev(A)].tx[0].destinations, [unicast([10, 0, 1, 5])]);
    assert_eq!(tables[&dev(X)].rx[0].declared_latency, 144);
}

/// 128 channels at N = 12 exceed the frame rule limit of 40: consecutive
/// slices of 40, 40, 40 and 8 ([WIRE-15]).
#[test]
fn frame_rule_splits_channels() {
    let tables = plan(&system(A), routes(ep(0xa1), ep(0xd1), 0, 128)).unwrap();
    let sizes: Vec<usize> = tables[&dev(A)]
        .tx
        .iter()
        .map(|t| t.channels.len())
        .collect();
    assert_eq!(sizes, [40, 40, 40, 8]);
    let last = &tables[&dev(H)].rx[3];
    assert_eq!(last.id, flow(4));
    assert_eq!(last.channel_count, 8);
    assert_eq!(last.map[0], map(0, 0xd1, 120));
    assert_eq!(last.map[7], map(7, 0xd1, 127));
}

/// Receivers in two subnets under a host-class master: one multicast flow
/// for the two LAN receivers, and a unicast flow for the other subnet
/// ([WIRE-19]).
#[test]
fn receivers_in_two_subnets() {
    let mut list = routes(ep(0xa1), ep(0xb1), 0, 1);
    list.extend(routes(ep(0xa1), ep(0xc1), 0, 1));
    list.extend(routes(ep(0xa1), ep(0xe1), 0, 1));
    let tables = plan(&system(H), list).unwrap();
    let tx = &tables[&dev(A)].tx;
    assert_eq!(tx.len(), 2);
    assert_eq!(
        tx[0].destinations[0].a,
        SocketAddrV4::new(Ipv4Addr::new(239, 84, 0, 1), 5140)
    );
    assert_eq!(tx[1].destinations, [unicast([10, 0, 1, 5])]);
    assert_eq!(tables[&dev(X)].rx[0].id, flow(2));
}

/// Unicast receivers come in batches of the sender's limit (capabilities
/// key 7).
#[test]
fn unicast_batches_follow_the_sender_limit() {
    let mut devices = vec![(
        dev(A),
        profile(hardware(), addresses([10, 0, 0, 1])),
        vec![ep(0xa1)],
    )];
    for n in 0..5u8 {
        devices.push((
            dev(10 + n),
            profile(hardware(), addresses([10, 0, 1, 10 + n])),
            vec![ep(0x10 + n)],
        ));
    }
    let entries: Vec<_> = devices
        .iter()
        .map(|(d, p, e)| (*d, p.clone(), e.as_slice()))
        .collect();
    let topology = topology(dev(A), &entries);
    let list = (0..5u8)
        .flat_map(|n| routes(ep(0xa1), ep(0x10 + n), 0, 1))
        .collect();
    let tables = plan(&topology, list).unwrap();
    let batches: Vec<usize> = tables[&dev(A)]
        .tx
        .iter()
        .map(|t| t.destinations.len())
        .collect();
    assert_eq!(batches, [4, 1]);
}

/// A receiver that lacks N = 3 makes the hardware-class flow use N = 6, the
/// next preference ([ROUTE-37]). When no packet time fits the latency, the
/// error is `CAPABILITY` with the sender.
#[test]
fn capability_excludes_default_packet_time() {
    let mut topology = system(A);
    topology.devices.insert(
        dev(B),
        profile(
            with_packet_times(hardware(), &[6, 12]),
            addresses([10, 0, 0, 2]),
        ),
    );
    let tables = plan(&topology, routes(ep(0xa1), ep(0xb1), 0, 1)).unwrap();
    assert_eq!(tables[&dev(B)].rx[0].packet_time, PacketTime::N6);

    topology.devices.insert(
        dev(B),
        profile(
            with_packet_times(hardware(), &[24]),
            addresses([10, 0, 0, 2]),
        ),
    );
    let error = plan(&topology, routes(ep(0xa1), ep(0xb1), 0, 1)).unwrap_err();
    assert_eq!(error, PlanError::Capability(dev(A)));
    assert_eq!(
        (error.code(), error.device()),
        (ErrorCode::Capability, Some(dev(A)))
    );
}

/// More RX halves than capabilities key 5: `LIMIT` with the device
/// ([ROUTE-46]); the vector error `capacity`.
#[test]
fn flow_limit_is_capacity() {
    let mut topology = system(A);
    let mut caps = hardware();
    caps.max_rx_flows = 1;
    topology
        .devices
        .insert(dev(B), profile(caps, addresses([10, 0, 0, 2])));
    let mut list = routes(ep(0xa1), ep(0xb1), 0, 1);
    list.push(Route {
        source: ch(ep(0xd2), 0),
        sink: ch(ep(0xb1), 1),
    });
    let error = plan(&topology, list).unwrap_err();
    assert_eq!(error, PlanError::Limit(dev(B)));
    assert_eq!(error.code(), ErrorCode::Limit);
}

/// A route inside one device is a unicast flow to its own media address,
/// and one source channel routed to two sinks is one position with two
/// map entries ([ROUTE-36]).
#[test]
fn self_route_and_shared_source() {
    let list = vec![
        Route {
            source: ch(ep(0xa1), 0),
            sink: ch(ep(0xa2), 0),
        },
        Route {
            source: ch(ep(0xa1), 0),
            sink: ch(ep(0xa2), 1),
        },
    ];
    let tables = plan(&system(A), list).unwrap();
    assert_eq!(tables[&dev(A)].tx[0].destinations, [unicast([10, 0, 0, 1])]);
    assert_eq!(
        tables[&dev(A)].rx[0].map,
        [map(0, 0xa2, 0), map(0, 0xa2, 1)]
    );
}

/// An A/B flow sets TX key 5, path B destinations and RX key 8 ([AB-02]),
/// with the same group on both paths ([ROUTE-39]). A receiver without A/B
/// gets its own flow without path B.
#[test]
fn ab_flows_set_path_b() {
    let mut ab = hardware();
    ab.ab = true;
    let topology = topology(
        dev(A),
        &[
            (
                dev(A),
                profile(ab.clone(), addresses_ab([10, 0, 0, 1], [10, 1, 0, 1])),
                &[ep(0xa1)],
            ),
            (
                dev(B),
                profile(ab.clone(), addresses_ab([10, 0, 0, 2], [10, 1, 0, 2])),
                &[ep(0xb1)],
            ),
            (
                dev(C),
                profile(ab, addresses_ab([10, 0, 0, 3], [10, 1, 0, 3])),
                &[ep(0xc1)],
            ),
            (
                dev(H),
                profile(host(), addresses([10, 0, 0, 4])),
                &[ep(0xd1)],
            ),
        ],
    );
    let mut list = routes(ep(0xa1), ep(0xb1), 0, 1);
    list.extend(routes(ep(0xa1), ep(0xc1), 0, 1));
    list.extend(routes(ep(0xa1), ep(0xd1), 0, 1));
    let tables = plan(&topology, list).unwrap();
    let group = Ipv4Addr::new(239, 84, 0, 1);
    let address = SocketAddrV4::new(group, 5140);
    let tx = &tables[&dev(A)].tx;
    // (A, hardware, true) sorts before (A, host, false).
    assert!(tx[0].ab);
    assert_eq!(
        tx[0].destinations,
        [Destination {
            a: address,
            b: Some(address)
        }]
    );
    assert_eq!(
        (tables[&dev(B)].rx[0].group_a, tables[&dev(B)].rx[0].group_b),
        (Some(group), Some(group))
    );
    assert!(!tx[1].ab);
    assert_eq!(tx[1].destinations, [unicast([10, 0, 0, 4])]);
}

/// Makes current flows from the result of a diff.
fn current(topology: &Topology, flows: &[tunnel_routing::AssignedFlow]) -> Vec<CurrentFlow> {
    flows
        .iter()
        .map(|a| CurrentFlow {
            sender: a.flow.sender,
            tx: a.tx_half(topology).unwrap(),
            receivers: a
                .flow
                .receivers
                .iter()
                .map(|r| (r.device, a.rx_half(r)))
                .collect(),
            pending_destinations: Vec::new(),
        })
        .collect()
}

fn run_diff(
    topology: &Topology,
    old: &[CurrentFlow],
    list: Vec<Route>,
    allocator: &Allocator,
) -> tunnel_routing::FlowDiff {
    let planned = build(
        &RouteSet::from_iter(list),
        topology,
        &config(),
        &Protection::default(),
    )
    .unwrap();
    diff(planned, old, topology, &config().multicast_range, allocator).unwrap()
}

/// Pass 1 of [ROUTE-42]: the same channel list keeps the flow ID,
/// generation and group. A new receiver only gets an RX put ([ROUTE-43]).
#[test]
fn pass_one_keeps_the_flow() {
    let mut topology = system(A);
    topology
        .devices
        .insert(dev(6), profile(hardware(), addresses([10, 0, 0, 6])));
    topology.hosts.insert(ep(0xf1), dev(6));
    let mut list = routes(ep(0xa1), ep(0xb1), 0, 2);
    list.extend(routes(ep(0xa1), ep(0xc1), 0, 2));
    let first = run_diff(&topology, &[], list.clone(), &Allocator::default());
    let old = current(&topology, &first.flows);

    list.extend(routes(ep(0xa1), ep(0xf1), 0, 2));
    let next = run_diff(&topology, &old, list, &Allocator::default());
    assert_eq!(next.flows[0].id, flow(1));
    assert_eq!(next.flows[0].generation, Generation(0));
    assert_eq!(next.flows[0].delivery, first.flows[0].delivery);
    assert_eq!(next.changes.keys().copied().collect::<Vec<_>>(), [dev(6)]);
    assert_eq!(next.changes[&dev(6)].put_rx.len(), 1);
}

/// Pass 2 of [ROUTE-42]: the same receivers with a new channel list keep
/// the flow ID, and the generation goes up by 1.
#[test]
fn pass_two_bumps_the_generation() {
    let topology = system(A);
    let first = run_diff(
        &topology,
        &[],
        routes(ep(0xa1), ep(0xb1), 0, 1),
        &Allocator::default(),
    );
    let old = current(&topology, &first.flows);
    let next = run_diff(
        &topology,
        &old,
        routes(ep(0xa1), ep(0xb1), 0, 2),
        &Allocator::default(),
    );
    assert_eq!(
        (next.flows[0].id, next.flows[0].generation),
        (flow(1), Generation(1))
    );
    assert_eq!(next.changes[&dev(A)].put_tx[&flow(1)].channels.len(), 2);
    assert_eq!(
        next.changes[&dev(B)].put_rx[&flow(1)].generation,
        Generation(1)
    );
}

/// A flow that changes from unicast to multicast matches nothing: it gets
/// a new flow ID and group, and the old flow is removed on both sides.
#[test]
fn unmatched_flows_are_replaced() {
    let topology = system(A);
    let first = run_diff(
        &topology,
        &[],
        routes(ep(0xa1), ep(0xb1), 0, 1),
        &Allocator::default(),
    );
    let old = current(&topology, &first.flows);
    let mut list = routes(ep(0xa1), ep(0xb1), 0, 1);
    list.extend(routes(ep(0xa1), ep(0xc1), 0, 1));
    let allocator = Allocator {
        next_flow_id: first.next_flow_id,
        ..Allocator::default()
    };
    let next = run_diff(&topology, &old, list, &allocator);
    assert_eq!(next.flows[0].id, flow(2));
    assert_eq!(next.changes[&dev(A)].remove_tx, BTreeSet::from([flow(1)]));
    assert_eq!(next.changes[&dev(B)].remove_rx, BTreeSet::from([flow(1)]));
    assert!(next.changes[&dev(B)].put_rx.contains_key(&flow(2)));
}

/// [ROUTE-44]: the counter skips IDs in use and wraps from 2^32 − 1 to 1.
/// [ROUTE-45]: groups skip the first address of the range and any group
/// with the same low 23 bits as a group in use; a full range is `LIMIT`.
#[test]
fn flow_ids_and_groups() {
    let topology = system(A);
    let allocator = Allocator {
        next_flow_id: flow(u32::MAX),
        reserved_flow_ids: BTreeSet::from([flow(u32::MAX), flow(1)]),
        reserved_groups: BTreeSet::new(),
    };
    let next = run_diff(&topology, &[], routes(ep(0xa1), ep(0xb1), 0, 1), &allocator);
    assert_eq!(next.flows[0].id, flow(2));
    assert_eq!(next.next_flow_id, flow(3));

    let mut list = routes(ep(0xa1), ep(0xb1), 0, 1);
    list.extend(routes(ep(0xa1), ep(0xc1), 0, 1));
    let planned = build(
        &RouteSet::from_iter(list),
        &topology,
        &config(),
        &Protection::default(),
    )
    .unwrap();
    let wide = MulticastRange {
        base: Ipv4Addr::new(239, 0, 0, 0),
        prefix: 8,
    };
    let allocator = Allocator {
        reserved_groups: BTreeSet::from([Ipv4Addr::new(239, 128, 0, 1)]),
        ..Allocator::default()
    };
    let result = diff(planned.clone(), &[], &topology, &wide, &allocator).unwrap();
    assert_eq!(
        result.flows[0].delivery,
        tunnel_routing::Delivery::Multicast {
            group: Ipv4Addr::new(239, 0, 0, 2)
        }
    );

    let tiny = MulticastRange {
        base: Ipv4Addr::new(239, 84, 0, 0),
        prefix: 30,
    };
    let allocator = Allocator {
        reserved_groups: BTreeSet::from([
            Ipv4Addr::new(239, 84, 0, 1),
            Ipv4Addr::new(239, 84, 0, 2),
        ]),
        ..Allocator::default()
    };
    let error = diff(planned, &[], &topology, &tiny, &allocator).unwrap_err();
    assert_eq!(
        (error, error.code()),
        (PlanError::NoGroup, ErrorCode::Limit)
    );
}

/// Step 1 of [ROUTE-35] for single routes: unknown endpoints first, then
/// endpoint kinds and channel ranges (vector errors other than
/// `capacity`).
#[test]
fn route_checks() {
    use tunnel_types::EndpointKind::{Sink, Source};
    let endpoints = BTreeMap::from([
        (ep(0xa1), common::decl(ep(0xa1), Source, 4)),
        (ep(0xb1), common::decl(ep(0xb1), Sink, 4)),
    ]);
    assert_eq!(
        check_routes(routes(ep(0xa1), ep(0xb1), 0, 4), &endpoints),
        Ok(())
    );
    let cases = [
        (
            routes(ep(0xa1), ep(0xc1), 9, 1),
            PlanError::UnknownEndpoint(ep(0xc1)),
        ),
        (routes(ep(0xa1), ep(0xb1), 4, 1), PlanError::BadReference),
        (routes(ep(0xb1), ep(0xa1), 0, 1), PlanError::BadReference),
    ];
    for (list, error) in cases {
        assert_eq!(check_routes(list, &endpoints), Err(error));
    }
    assert_eq!(PlanError::BadReference.code(), ErrorCode::BadReference);
}
