//! Pairing and conflict rules of the rebuild (05 section 6, CT-ROUTE-10).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4};

use common::{addresses, ch, dev, ep, hardware, profile};
use tunnel_routing::pairing::pair;
use tunnel_routing::{Allocator, DeviceProfile, Protection, Topology, build, diff};
use tunnel_types::{
    ClockRole, Destination, DeviceId, DeviceTable, Epoch, FlowId, FlowRx, FlowTx, Generation,
    PacketTime, Route, RoutePolicy, RxMap, SampleRate, SystemConfig, TableVersion, TxnId,
};

const S1: u8 = 1;
const S2: u8 = 2;
const R1: u8 = 3;
const R2: u8 = 4;
const SOURCE: u8 = 0xe0;
const SINK_R1: u8 = 0xe3;

fn flow(id: u32) -> FlowId {
    FlowId::new(id).unwrap()
}

fn media(last: u8) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, last), 5140)
}

fn tx(id: u32, destinations: &[SocketAddrV4]) -> FlowTx {
    FlowTx {
        id: flow(id),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channels: vec![ch(ep(SOURCE), 0)],
        destinations: destinations
            .iter()
            .map(|a| Destination { a: *a, b: None })
            .collect(),
        ab: false,
        protected: false,
    }
}

fn rx(id: u32, sender: u8, sink: u8) -> FlowRx {
    FlowRx {
        id: flow(id),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channel_count: 1,
        map: vec![RxMap {
            position: 0,
            sink: ch(ep(sink), 0),
        }],
        declared_latency: 16,
        sender: dev(sender),
        group_a: None,
        group_b: None,
        protect: None,
    }
}

fn table(tx: Vec<FlowTx>, rx: Vec<FlowRx>, active: &[u8], priority1: u8) -> DeviceTable {
    DeviceTable {
        version: TableVersion {
            epoch: Epoch(2),
            txn: TxnId(1),
        },
        tx,
        rx,
        active_endpoints: active.iter().map(|e| ep(*e)).collect(),
        clock_role: ClockRole {
            priority1,
            priority2: 128,
        },
        system_config: SystemConfig::defaults(SampleRate::Hz96000),
        route_policy: RoutePolicy::Open,
        protection: tunnel_types::ProtectGroups::none(),
    }
}

fn profiles() -> BTreeMap<DeviceId, DeviceProfile> {
    [S1, S2, R1, R2]
        .into_iter()
        .map(|n| (dev(n), profile(hardware(), addresses([10, 0, 0, n]))))
        .collect()
}

fn half(device: u8, id: u32) -> (DeviceId, FlowId) {
    (dev(device), flow(id))
}

/// Tables with every kind of half and every conflict. Device 9
/// (10.0.0.9) has not registered. R2's table has the highest version.
fn conflicting_tables() -> (BTreeMap<DeviceId, DeviceTable>, DeviceTable) {
    let mut tables = BTreeMap::new();
    let multicast = SocketAddrV4::new(Ipv4Addr::new(239, 84, 0, 10), 5140);
    tables.insert(
        dev(S1),
        table(
            vec![
                tx(5, &[media(R1), media(9)]),
                tx(6, &[media(9)]),
                tx(10, &[multicast]),
                tx(11, &[media(R2)]),
            ],
            vec![],
            &[SOURCE],
            ClockRole::PRIORITY1_MASTER,
        ),
    );
    tables.insert(
        dev(S2),
        table(
            vec![tx(5, &[media(R2)])],
            vec![],
            &[SOURCE],
            ClockRole::PRIORITY1_MASTER,
        ),
    );
    tables.insert(
        dev(R1),
        table(
            vec![],
            vec![rx(5, S1, SINK_R1), rx(7, S2, SINK_R1), rx(8, 9, SINK_R1)],
            &[SINK_R1],
            ClockRole::PRIORITY1_BACKUP,
        ),
    );
    let mut newest = table(
        vec![],
        vec![rx(5, S2, 0xe4)],
        &[0xe4],
        ClockRole::PRIORITY1_BACKUP,
    );
    newest.version = TableVersion {
        epoch: Epoch(3),
        txn: TxnId(4),
    };
    newest.system_config.latency_hardware = 24;
    tables.insert(dev(R2), newest.clone());
    (tables, newest)
}

/// [ROUTE-25], [ROUTE-26] and [ROUTE-27] over one set of tables.
#[test]
fn classification_and_conflicts() {
    let (tables, newest) = conflicting_tables();
    let pairing = pair(&tables, &profiles(), dev(S1));

    assert_eq!(pairing.flows.len(), 1);
    let paired = &pairing.flows[0];
    assert_eq!((paired.sender, paired.tx.id), (dev(S1), flow(5)));
    assert_eq!(
        paired.receivers.keys().copied().collect::<Vec<_>>(),
        [dev(R1)]
    );
    assert_eq!(
        paired.pending_destinations,
        [Destination {
            a: media(9),
            b: None
        }]
    );
    assert_eq!(
        pairing.pending_tx,
        BTreeSet::from([half(S1, 6), half(S1, 10)])
    );
    assert_eq!(pairing.pending_rx, BTreeSet::from([half(R1, 8)]));
    assert_eq!(
        pairing.orphan_tx,
        BTreeSet::from([half(S1, 11), half(S2, 5)])
    );
    assert_eq!(
        pairing.orphan_rx,
        BTreeSet::from([half(R1, 7), half(R2, 5)])
    );
    assert_eq!(pairing.highest_flow_id, Some(flow(11)));

    // Rule 3: the source endpoint stays on S1; S2 sets it standby.
    assert_eq!(pairing.hosts[&ep(SOURCE)], dev(S1));
    assert!(!pairing.corrections[&dev(S2)].active[&ep(SOURCE)]);
    // Rules 4 and 5: R2 is the second backup; S2 has priority1 1 but is
    // not the master.
    let demoted = ClockRole {
        priority1: 128,
        priority2: 128,
    };
    assert_eq!(pairing.corrections[&dev(R2)].clock_role, Some(demoted));
    assert_eq!(pairing.corrections[&dev(S2)].clock_role, Some(demoted));
    assert_eq!(
        pairing.corrections.get(&dev(R1)).and_then(|c| c.clock_role),
        None
    );
    // Rule 6: R2's table has the highest version.
    assert_eq!(pairing.system_config, Some(newest.system_config));
    for device in [S1, S2, R1] {
        assert_eq!(
            pairing.corrections[&dev(device)].system_config,
            Some(newest.system_config)
        );
    }
    assert_eq!(pairing.corrections[&dev(R2)].system_config, None);

    // Step 4 of ROUTE-22: the route of the paired flow.
    assert_eq!(
        pairing.routes().iter().collect::<Vec<_>>(),
        [Route {
            source: ch(ep(SOURCE), 0),
            sink: ch(ep(SINK_R1), 0),
        }]
    );
    let removals = pairing.orphan_removals();
    assert_eq!(removals[&dev(S2)].remove_tx, BTreeSet::from([flow(5)]));
    assert_eq!(removals[&dev(R1)].remove_rx, BTreeSet::from([flow(7)]));
    let pending = pairing.pending();
    assert_eq!(
        pairing.clone().drop_pending(&pending)[&dev(S1)].remove_tx,
        BTreeSet::from([flow(6), flow(10)])
    );
}

/// A rebuild of consistent tables gives an empty diff, and a paired flow
/// keeps its pending destination ([ROUTE-23], [ROUTE-25]).
#[test]
fn rebuild_of_consistent_tables_changes_nothing() {
    let mut tables = BTreeMap::new();
    tables.insert(
        dev(S1),
        table(
            vec![tx(5, &[media(R1), media(9)])],
            vec![],
            &[SOURCE],
            ClockRole::PRIORITY1_MASTER,
        ),
    );
    tables.insert(
        dev(R1),
        table(
            vec![],
            vec![rx(5, S1, SINK_R1)],
            &[SINK_R1],
            ClockRole::PRIORITY1_MASTER_CAPABLE,
        ),
    );
    let pairing = pair(&tables, &profiles(), dev(S1));
    assert!(pairing.corrections.is_empty());
    let topology = Topology {
        master: dev(S1),
        devices: profiles(),
        hosts: pairing.hosts.clone(),
    };
    let config = SystemConfig::defaults(SampleRate::Hz96000);
    let planned = build(
        &pairing.routes(),
        &topology,
        &config,
        &Protection::default(),
    )
    .unwrap();
    let result = diff(
        planned,
        &pairing.flows,
        &topology,
        &config.multicast_range,
        &Allocator::default(),
    )
    .unwrap();
    assert!(result.changes.is_empty(), "{:?}", result.changes);
    assert_eq!(result.flows[0].id, flow(5));
}
