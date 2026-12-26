//! The device side: stage validation, the staging state machine, the swap
//! at T, multicast groups, the accepted epoch and the stored table
//! (05 sections 3, 7 and 9).

mod common;

use std::net::{Ipv4Addr, SocketAddrV4};

use common::{ch, dev, ep, grandmaster, hardware};
use tunnel_routing::device::{CommitReply, DeviceOutput, DeviceRouting, StageCandidate, StagedTxn};
use tunnel_routing::table::{
    DeviceContext, StageError, empty_table, required_rx_buffer, restore_table, validate_stage,
};
use tunnel_routing::{DeviceChanges, Now};
use tunnel_types::cbor;
use tunnel_types::{
    Capabilities, Change, ClockRole, Destination, DeviceTable, EndpointDecl, EndpointKind, Epoch,
    ErrorCode, FlowId, FlowRx, FlowTx, Generation, GroupId, Instant, MediaTime, PacketTime, Path,
    ProtectRef, RoutePolicy, RxMap, SampleRate, Side, Stage, StageChanges, SystemConfig,
    TableVersion, TxnId,
};

const SOURCE: u8 = 0x21;
const SINK: u8 = 0x22;
const GROUP_7: Ipv4Addr = Ipv4Addr::new(239, 84, 0, 7);
const GROUP_8: Ipv4Addr = Ipv4Addr::new(239, 84, 0, 8);

fn flow(id: u32) -> FlowId {
    FlowId::new(id).unwrap()
}

fn endpoints() -> Vec<EndpointDecl> {
    vec![
        common::decl(ep(SOURCE), EndpointKind::Source, 8),
        common::decl(ep(SINK), EndpointKind::Sink, 8),
    ]
}

/// A multicast RX half from device 1 with one map entry.
fn rx(id: u32, group: Ipv4Addr, sink: u16) -> FlowRx {
    FlowRx {
        id: flow(id),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channel_count: 2,
        map: vec![RxMap {
            position: 0,
            sink: ch(ep(SINK), sink),
        }],
        declared_latency: 16,
        sender: dev(1),
        group_a: Some(group),
        group_b: None,
        protect: None,
    }
}

fn tx(id: u32) -> FlowTx {
    FlowTx {
        id: flow(id),
        generation: Generation(0),
        packet_time: PacketTime::N3,
        channels: vec![ch(ep(SOURCE), 0)],
        destinations: vec![Destination {
            a: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 5140),
            b: None,
        }],
        ab: false,
        protected: false,
    }
}

/// The committed table: version [1, 1], both endpoints active, RX flow 7.
fn committed() -> DeviceTable {
    DeviceTable {
        version: TableVersion {
            epoch: Epoch(1),
            txn: TxnId(1),
        },
        active_endpoints: vec![ep(SOURCE), ep(SINK)],
        rx: vec![rx(7, GROUP_7, 0)],
        ..empty_table(SampleRate::Hz96000, true)
    }
}

fn check(changes: &[Change], max_table_bytes: usize) -> Result<DeviceTable, StageError> {
    let caps = hardware();
    let endpoints = endpoints();
    let ctx = DeviceContext {
        capabilities: &caps,
        has_path_b: false,
        endpoints: &endpoints,
        rx_buffer_samples: required_rx_buffer(SampleRate::Hz96000),
        max_table_bytes,
    };
    validate_stage(&committed(), changes, &ctx)
}

/// [`check`] with the protected-flow capabilities of the device: key 12
/// (protected receive) and key 13 (protected send).
fn check_protected(
    changes: &[Change],
    receive: bool,
    send: bool,
) -> Result<DeviceTable, StageError> {
    let caps = Capabilities {
        protected_receive: receive,
        protected_send: send,
        ..hardware()
    };
    let endpoints = endpoints();
    let ctx = DeviceContext {
        capabilities: &caps,
        has_path_b: false,
        endpoints: &endpoints,
        rx_buffer_samples: required_rx_buffer(SampleRate::Hz96000),
        max_table_bytes: 65_536,
    };
    validate_stage(&committed(), changes, &ctx)
}

/// RX half `id` of group 1 with `side`, mapping position i to sink i.
fn protected_rx(id: u32, side: Side, sinks: &[u16]) -> FlowRx {
    let group = GroupId::new(1).unwrap();
    FlowRx {
        channel_count: 4,
        map: sinks
            .iter()
            .enumerate()
            .map(|(position, sink)| RxMap {
                position: u16::try_from(position).unwrap(),
                sink: ch(ep(SINK), *sink),
            })
            .collect(),
        protect: Some(match side {
            Side::Main => ProtectRef::Main { group, arm: 0 },
            Side::Backup => ProtectRef::Backup { group },
        }),
        ..rx(id, GROUP_8, 0)
    }
}

/// CT-AB-14, [AB-24] and the protected rows of [ROUTE-52]: a protected half
/// needs its capability; a main and a backup half of one group may map the
/// same sinks; group halves share N and L, map the same sinks, and a sink
/// is in one group only. (Part (c)'s DMX half does not apply: this library
/// has audio halves only.)
#[test]
fn stage_checks_for_protected_halves() {
    let main = protected_rx(8, Side::Main, &[1, 2]);
    let backup = protected_rx(9, Side::Backup, &[1, 2]);
    let mut protected_tx = tx(10);
    protected_tx.protected = true;

    // (a) Without keys 12 and 13.
    assert_eq!(
        check_protected(&[Change::PutRx(main.clone())], false, true),
        Err(StageError::Capability)
    );
    assert_eq!(
        check_protected(&[Change::PutTx(protected_tx.clone())], true, false),
        Err(StageError::Capability)
    );
    assert!(check_protected(&[Change::PutTx(protected_tx)], false, true).is_ok());

    // (b) Main and backup of one group on the same sinks.
    let both = [Change::PutRx(main.clone()), Change::PutRx(backup.clone())];
    let table = check_protected(&both, true, false).unwrap();
    assert_eq!(table.rx.len(), 3);

    // (c) Different packet times; a sink in the main half only; a sink in
    // two groups; a sink of a normal half in a protected half.
    let mut slower = backup.clone();
    slower.packet_time = PacketTime::N6;
    let only_main = protected_rx(9, Side::Backup, &[1]);
    let mut other_group = backup.clone();
    other_group.protect = Some(ProtectRef::Backup {
        group: GroupId::new(2).unwrap(),
    });
    let on_normal_sink = [
        Change::PutRx(protected_rx(8, Side::Main, &[0])),
        Change::PutRx(protected_rx(9, Side::Backup, &[0])),
    ];
    for changes in [
        [Change::PutRx(main.clone()), Change::PutRx(slower)],
        [Change::PutRx(main.clone()), Change::PutRx(only_main)],
        [Change::PutRx(main.clone()), Change::PutRx(other_group)],
        on_normal_sink,
    ] {
        assert_eq!(
            check_protected(&changes, true, false),
            Err(StageError::BadReference),
            "{changes:?}"
        );
    }
    assert_eq!(
        check_protected(&[Change::PutRx(main)], true, false),
        Err(StageError::BadReference)
    );
}

/// Each row of the [ROUTE-52] table gives its error.
#[test]
fn each_row_has_its_error() {
    let mut ab_tx = tx(9);
    ab_tx.ab = true;
    let mut wrong_kind = tx(9);
    wrong_kind.channels = vec![ch(ep(SINK), 0)];
    let mut too_late = rx(8, GROUP_8, 1);
    too_late.declared_latency = 300;
    let mut too_wide = rx(8, GROUP_8, 1);
    too_wide.channel_count = 162;
    let mut jump = rx(7, GROUP_7, 0);
    jump.generation = Generation(5);
    let mut resized = rx(7, GROUP_7, 0);
    resized.channel_count = 3;
    let mut two_groups = tx(9);
    two_groups.destinations = vec![
        Destination {
            a: SocketAddrV4::new(GROUP_8, 5140),
            b: None,
        };
        2
    ];
    let cases = [
        (
            vec![Change::RemoveTx(flow(99))],
            StageError::UnknownFlow(flow(99)),
        ),
        (
            vec![Change::SetActive(ep(0x99), true)],
            StageError::UnknownEndpoint(ep(0x99)),
        ),
        (vec![Change::PutTx(ab_tx)], StageError::Capability),
        (vec![Change::PutTx(wrong_kind)], StageError::BadReference),
        (
            vec![Change::PutRx(rx(8, GROUP_8, 0))],
            StageError::BadReference,
        ),
        (
            vec![Change::SetActive(ep(SOURCE), false), Change::PutTx(tx(9))],
            StageError::BadReference,
        ),
        (vec![Change::PutRx(too_late)], StageError::Limit),
        (vec![Change::PutRx(too_wide)], StageError::Limit),
        (vec![Change::PutTx(two_groups)], StageError::Limit),
        (
            vec![Change::PutRx(jump)],
            StageError::BadGeneration(flow(7)),
        ),
        (
            vec![Change::PutRx(resized)],
            StageError::BadGeneration(flow(7)),
        ),
        (
            vec![Change::SetClockRole(ClockRole {
                priority1: 3,
                priority2: 128,
            })],
            StageError::ClockRole,
        ),
    ];
    for (changes, expected) in cases {
        assert_eq!(check(&changes, 4_096), Err(expected), "{changes:?}");
    }
    assert_eq!(
        check(&[Change::PutTx(tx(9))], 64),
        Err(StageError::TooLarge)
    );
    assert_eq!(StageError::ClockRole.code(), ErrorCode::Capability);
}

/// The first error is the one of the earliest row, not the earliest
/// change.
#[test]
fn earliest_row_wins() {
    let mut jump = rx(7, GROUP_7, 0);
    jump.generation = Generation(5);
    let changes = [Change::PutRx(jump), Change::SetActive(ep(0x99), true)];
    assert_eq!(
        check(&changes, 4_096),
        Err(StageError::UnknownEndpoint(ep(0x99)))
    );
}

/// [PROF-05]: a receiver accepts a host-class latency of 2 ms (192 samples
/// at 96 kHz) at N = 24 (CT-ROUTE-02). The result keeps halves in flow ID
/// order. A remove and a put of one ID make a new flow.
#[test]
fn accepted_stages() {
    let mut longest = rx(8, GROUP_8, 1);
    longest.packet_time = PacketTime::N24;
    longest.declared_latency = 192;
    let table = check(
        &[Change::PutRx(longest.clone()), Change::PutTx(tx(3))],
        4_096,
    )
    .unwrap();
    assert_eq!(
        table.rx.iter().map(|r| r.id.get()).collect::<Vec<_>>(),
        [7, 8]
    );
    assert_eq!(table.version, committed().version);
    longest.declared_latency = 193;
    assert_eq!(
        check(&[Change::PutRx(longest)], 4_096),
        Err(StageError::Limit)
    );

    let mut renewed = rx(7, GROUP_7, 0);
    renewed.generation = Generation(9);
    assert!(check(&[Change::RemoveRx(flow(7)), Change::PutRx(renewed)], 4_096).is_ok());

    // ROUTE-52 row 2: `[4, e, false]` is valid for an endpoint that the
    // device does not declare.
    assert!(check(&[Change::SetActive(ep(0x99), false)], 4_096).is_ok());
}

/// [ROUTE-52] `LIMIT` and [TIME-45]: a put that replaces a committed RX
/// half needs the largest L of both layouts plus 2 × the largest N of
/// both, although each layout fits alone.
#[test]
fn replacing_rx_half_needs_both_layouts() {
    let caps = hardware();
    let endpoints = endpoints();
    let ctx = DeviceContext {
        capabilities: &caps,
        has_path_b: false,
        endpoints: &endpoints,
        rx_buffer_samples: required_rx_buffer(SampleRate::Hz96000),
        max_table_bytes: 4_096,
    };
    let mut table = committed();
    table.rx[0].declared_latency = 234; // 234 + 2 × 3 = 240.
    let mut replacement = rx(7, GROUP_7, 0);
    replacement.generation = Generation(1);
    replacement.packet_time = PacketTime::N24; // 16 + 2 × 24 = 64.
    let put = [Change::PutRx(replacement.clone())];
    assert_eq!(
        validate_stage(&table, &put, &ctx),
        Err(StageError::Limit),
        "234 + 2 × 24 = 282 > 240"
    );
    // A new flow ID is not a replacement.
    replacement.id = flow(8);
    replacement.generation = Generation(0);
    replacement.map[0].sink = ch(ep(SINK), 1);
    assert!(validate_stage(&table, &[Change::PutRx(replacement)], &ctx).is_ok());
}

/// [ROUTE-47]: active changes, removes, puts, clock role, system config,
/// route policy.
#[test]
fn stage_order() {
    let mut changes = DeviceChanges {
        route_policy: Some(RoutePolicy::Open),
        system_config: Some(SystemConfig::defaults(SampleRate::Hz96000)),
        clock_role: Some(ClockRole {
            priority1: 2,
            priority2: 128,
        }),
        ..DeviceChanges::default()
    };
    changes.put_rx.insert(flow(4), rx(4, GROUP_8, 1));
    changes.put_tx.insert(flow(5), tx(5));
    changes.remove_rx.insert(flow(2));
    changes.remove_tx.insert(flow(3));
    changes.active.insert(ep(SINK), true);
    let kinds: Vec<u8> = changes
        .to_stage_changes()
        .unwrap()
        .0
        .iter()
        .map(|c| match c {
            Change::PutTx(_) => 0,
            Change::RemoveTx(_) => 1,
            Change::PutRx(_) => 2,
            Change::RemoveRx(_) => 3,
            Change::SetActive(..) => 4,
            Change::SetClockRole(_) => 5,
            Change::SetSystemConfig(_) => 6,
            Change::SetRoutePolicy(_) => 7,
            Change::SetProtection(_) => 8,
        })
        .collect();
    assert_eq!(kinds, [4, 1, 3, 0, 2, 5, 6, 7]);
    assert_eq!(DeviceChanges::default().to_stage_changes(), None);
}

// ------------------------------------------------------------ staging

struct Rig {
    device: DeviceRouting,
    now: Now,
}

const EPOCH: Epoch = Epoch(1);

impl Rig {
    fn new(table: DeviceTable) -> Self {
        Self {
            device: DeviceRouting::new(table, EPOCH, 8_192),
            now: Now::default(),
        }
    }

    fn at(&mut self, millis: u64, media: u64) -> Now {
        self.now = Now {
            mono: Instant::from_nanos(millis * 1_000_000),
            media: MediaTime(media),
        };
        self.now
    }

    fn poll(&mut self, millis: u64, media: u64) {
        let now = self.at(millis, media);
        self.device.poll(now);
    }

    fn outputs(&mut self) -> Vec<DeviceOutput> {
        std::iter::from_fn(|| self.device.poll_output()).collect()
    }

    /// Sends `changes` as two chunks. Returns the `StageAck` offsets.
    fn stage(&mut self, txn: u32, changes: Vec<Change>) -> Result<Vec<u32>, ErrorCode> {
        let bytes = cbor::encode(&StageChanges(changes));
        self.stage_bytes(txn, &bytes)
    }

    fn stage_bytes(&mut self, txn: u32, bytes: &[u8]) -> Result<Vec<u32>, ErrorCode> {
        self.stage_bytes_checked(txn, bytes, &mut |_| Ok(()))
    }

    /// As [`Self::stage`], with the data plane's check of the last chunk.
    fn stage_checked(
        &mut self,
        txn: u32,
        changes: Vec<Change>,
        check: &mut dyn FnMut(&StageCandidate<'_>) -> Result<(), ErrorCode>,
    ) -> Result<Vec<u32>, ErrorCode> {
        let bytes = cbor::encode(&StageChanges(changes));
        self.stage_bytes_checked(txn, &bytes, check)
    }

    fn stage_bytes_checked(
        &mut self,
        txn: u32,
        bytes: &[u8],
        check: &mut dyn FnMut(&StageCandidate<'_>) -> Result<(), ErrorCode>,
    ) -> Result<Vec<u32>, ErrorCode> {
        let caps = hardware();
        let endpoints = endpoints();
        let ctx = DeviceContext {
            capabilities: &caps,
            has_path_b: false,
            endpoints: &endpoints,
            rx_buffer_samples: required_rx_buffer(SampleRate::Hz96000),
            max_table_bytes: 4_096,
        };
        let total = u32::try_from(bytes.len()).unwrap();
        let split = bytes.len().div_ceil(2);
        let mut acks = Vec::new();
        for (offset, data) in [(0, &bytes[..split]), (split, &bytes[split..])] {
            let chunk = Stage {
                txn: TxnId(txn),
                total,
                offset: u32::try_from(offset).unwrap(),
                data: data.to_vec(),
            };
            acks.push(
                self.device
                    .on_stage(self.now, EPOCH, &chunk, &ctx, |candidate| check(candidate))?,
            );
        }
        Ok(acks)
    }
}

/// CT-ROUTE-01 ([ROUTE-51], [ROUTE-53], [ROUTE-54]): the device joins the
/// new group at validation, waits for T, then swaps with version (E, txn)
/// and replies `CommitAck`.
#[test]
fn swap_at_commit_time() {
    let mut rig = Rig::new(committed());
    assert_eq!(
        rig.outputs(),
        [DeviceOutput::Join {
            path: Path::A,
            group: GROUP_7
        }]
    );
    let changes = vec![Change::PutRx(rx(8, GROUP_8, 1))];
    let total = cbor::encode(&StageChanges(changes.clone())).len();
    let acks = rig.stage(2, changes).unwrap();
    assert_eq!(
        acks,
        [
            u32::try_from(total.div_ceil(2)).unwrap(),
            u32::try_from(total).unwrap()
        ]
    );
    assert_eq!(
        rig.outputs(),
        [DeviceOutput::Join {
            path: Path::A,
            group: GROUP_8
        }]
    );

    let now = rig.at(10, 900);
    assert_eq!(
        rig.device.on_commit(now, TxnId(2), MediaTime(960)),
        CommitReply::Wait
    );
    assert_eq!(rig.device.next_deadline().media, Some(MediaTime(960)));
    let (pending, at) = rig.device.pending_commit().unwrap();
    assert_eq!((pending.rx.len(), at), (2, MediaTime(960)));
    rig.poll(20, 959);
    assert!(rig.outputs().is_empty());
    rig.poll(30, 960);
    let outputs = rig.outputs();
    let DeviceOutput::Commit { table, at } = &outputs[0] else {
        panic!("{outputs:?}");
    };
    assert_eq!(*at, MediaTime(960));
    assert_eq!(
        table.version,
        TableVersion {
            epoch: EPOCH,
            txn: TxnId(2)
        }
    );
    assert_eq!(table.rx.len(), 2);
    assert_eq!(
        outputs[1],
        DeviceOutput::CommitAck {
            txn: TxnId(2),
            late: false
        }
    );
    assert_eq!(rig.device.table(), table);
}

/// CT-ROUTE-04: a Commit at or after T swaps at once and is late.
#[test]
fn late_commit_swaps_at_once() {
    let mut rig = Rig::new(committed());
    rig.stage(2, vec![Change::RemoveRx(flow(7))]).unwrap();
    let now = rig.at(10, 1_000);
    assert_eq!(
        rig.device.on_commit(now, TxnId(2), MediaTime(960)),
        CommitReply::Ack { late: true }
    );
    assert!(rig.device.table().rx.is_empty());
}

/// CT-ROUTE-03 (a) and (b): after Cancel, or after the 5 s expiry, the
/// Commit gets `UNKNOWN_TXN` and nothing changes. The group joined for the
/// stage is left at once ([ROUTE-54]).
#[test]
fn cancel_and_expiry() {
    let mut rig = Rig::new(committed());
    rig.outputs();
    rig.stage(2, vec![Change::PutRx(rx(8, GROUP_8, 1))])
        .unwrap();
    rig.outputs();
    rig.device.on_cancel(TxnId(2));
    assert_eq!(
        rig.outputs(),
        [DeviceOutput::Leave {
            path: Path::A,
            group: GROUP_8
        }]
    );
    let now = rig.at(10, 900);
    assert_eq!(
        rig.device.on_commit(now, TxnId(2), MediaTime(960)),
        CommitReply::UnknownTxn
    );

    rig.stage(3, vec![Change::PutRx(rx(8, GROUP_8, 1))])
        .unwrap();
    assert_eq!(
        rig.device.next_deadline().mono,
        Some(Instant::from_nanos(5_010_000_000))
    );
    rig.poll(5_009, 1_000);
    assert_eq!(
        rig.device.on_commit(rig.now, TxnId(3), MediaTime(2_000)),
        CommitReply::Wait
    );
    let mut rig = Rig::new(committed());
    rig.stage(3, vec![Change::PutRx(rx(8, GROUP_8, 1))])
        .unwrap();
    rig.poll(5_000, 1_000);
    assert_eq!(
        rig.device.on_commit(rig.now, TxnId(3), MediaTime(2_000)),
        CommitReply::UnknownTxn
    );
    assert_eq!(rig.device.table(), &committed());
}

/// CT-ROUTE-03 (c) and [ROUTE-13]: after a restart the committed version is
/// stored, so the same Stage gets `STALE_TXN`; a new epoch starts again.
#[test]
fn stale_txn_after_restart() {
    let mut rig = Rig::new(committed());
    rig.stage(2, vec![Change::RemoveRx(flow(7))]).unwrap();
    assert_eq!(
        rig.stage(2, vec![Change::RemoveRx(flow(7))]),
        Err(ErrorCode::StaleTxn)
    );
    let now = rig.at(1, 2_000);
    rig.device.on_commit(now, TxnId(2), MediaTime(960));

    let mut restarted = Rig::new(rig.device.table().clone());
    assert_eq!(
        restarted.stage(2, vec![Change::PutTx(tx(9))]),
        Err(ErrorCode::StaleTxn)
    );
    assert!(restarted.stage(3, vec![Change::PutTx(tx(9))]).is_ok());
}

/// [ROUTE-51] `COMMIT_WAIT`: a Stage gets `BUSY`, another txn's Commit gets
/// `UNKNOWN_TXN`, and a master change does not stop the swap at T.
#[test]
fn commit_wait_holds() {
    let mut rig = Rig::new(committed());
    rig.stage(2, vec![Change::RemoveRx(flow(7))]).unwrap();
    let now = rig.at(10, 900);
    rig.device.on_commit(now, TxnId(2), MediaTime(960));
    assert_eq!(
        rig.stage(3, vec![Change::PutTx(tx(9))]),
        Err(ErrorCode::Busy)
    );
    assert_eq!(
        rig.device.on_commit(now, TxnId(4), MediaTime(960)),
        CommitReply::UnknownTxn
    );
    rig.device.on_cancel(TxnId(2));
    rig.device.on_grandmaster(Some(grandmaster(9, 4, true)));
    rig.poll(20, 960);
    assert!(rig.device.table().rx.is_empty());
}

/// [ROUTE-51] with a data plane check: it sees the complete validated
/// table of the last chunk only, with the target version (Stage epoch,
/// txn) while the table still carries the committed version. A refusal
/// stages and joins nothing. An accepted transaction is staged until its
/// Commit; in `COMMIT_WAIT` no Cancel, change of master or expiry
/// discards it, and it swaps at T.
#[test]
fn checked_stage_and_commit_wait_lifecycle() {
    let mut rig = Rig::new(committed());
    rig.outputs();
    let changes = vec![Change::PutRx(rx(8, GROUP_8, 1))];
    let mut seen = Vec::new();
    let refused = rig.stage_checked(2, changes.clone(), &mut |candidate| {
        seen.push((
            candidate.target,
            candidate.table.version,
            candidate.committed.version,
            candidate.table.rx.len(),
        ));
        Err(ErrorCode::Busy)
    });
    assert_eq!(refused, Err(ErrorCode::Busy));
    let old = rig.device.table().version;
    let target = |txn| TableVersion {
        epoch: EPOCH,
        txn: TxnId(txn),
    };
    assert_eq!(seen, [(target(2), old, old, 2)]);
    assert_eq!(rig.device.staged(), None);
    assert!(rig.outputs().is_empty(), "a refused table joins no group");
    let now = rig.at(10, 900);
    assert_eq!(
        rig.device.on_commit(now, TxnId(2), MediaTime(960)),
        CommitReply::UnknownTxn
    );

    rig.stage_checked(3, changes, &mut |_| Ok(())).unwrap();
    assert_eq!(rig.device.staged(), Some(StagedTxn::Staged(target(3))));
    assert_eq!(
        rig.outputs(),
        [DeviceOutput::Join {
            path: Path::A,
            group: GROUP_8
        }]
    );
    let now = rig.at(20, 900);
    assert_eq!(
        rig.device.on_commit(now, TxnId(3), MediaTime(960)),
        CommitReply::Wait
    );
    let waiting = Some(StagedTxn::CommitWait(target(3), MediaTime(960)));
    assert_eq!(rig.device.staged(), waiting);
    rig.device.on_cancel(TxnId(3));
    rig.device.on_grandmaster(Some(grandmaster(9, 4, true)));
    rig.poll(6_000, 959);
    assert_eq!(rig.device.staged(), waiting);
    rig.poll(6_010, 960);
    assert_eq!(rig.device.staged(), None);
    assert_eq!(rig.device.table().version, target(3));
}

/// [ROUTE-10]: a new accepted master discards a staged transaction, leaves
/// its group and registers with the new master.
#[test]
fn master_change_discards_staged() {
    let mut rig = Rig::new(committed());
    rig.outputs();
    rig.stage(2, vec![Change::PutRx(rx(8, GROUP_8, 1))])
        .unwrap();
    rig.outputs();
    rig.device.on_grandmaster(Some(grandmaster(9, 4, true)));
    assert_eq!(
        rig.outputs(),
        [
            DeviceOutput::StoreAcceptedEpoch(Epoch(4)),
            DeviceOutput::Leave {
                path: Path::A,
                group: GROUP_8
            },
            DeviceOutput::Register(dev(9)),
        ]
    );
    let now = rig.at(10, 900);
    assert_eq!(
        rig.device.on_commit(now, TxnId(2), MediaTime(960)),
        CommitReply::UnknownTxn
    );
}

/// [WIRE-21]: a group of a removed flow stays joined until T + L of the
/// old RX half.
#[test]
fn removed_group_is_left_at_t_plus_l() {
    let mut rig = Rig::new(committed());
    rig.outputs();
    rig.stage(2, vec![Change::RemoveRx(flow(7))]).unwrap();
    let now = rig.at(10, 900);
    rig.device.on_commit(now, TxnId(2), MediaTime(960));
    rig.poll(20, 960);
    rig.outputs();
    assert_eq!(rig.device.next_deadline().media, Some(MediaTime(976)));
    rig.poll(30, 975);
    assert!(rig.outputs().is_empty());
    rig.poll(40, 976);
    assert_eq!(
        rig.outputs(),
        [DeviceOutput::Leave {
            path: Path::A,
            group: GROUP_7
        }]
    );
}

/// CT-CTL-09, [CTL-46], [CTL-47], [CTL-39]: chunk order, size, and the
/// encoding of the reassembled value. A bad chunk changes nothing.
#[test]
fn chunk_errors() {
    let mut rig = Rig::new(committed());
    let caps = hardware();
    let endpoints = endpoints();
    let ctx = DeviceContext {
        capabilities: &caps,
        has_path_b: false,
        endpoints: &endpoints,
        rx_buffer_samples: 240,
        max_table_bytes: 4_096,
    };
    let chunk = |offset, total| Stage {
        txn: TxnId(5),
        total,
        offset,
        data: vec![0; 4],
    };
    let now = rig.now;
    assert_eq!(
        rig.device
            .on_stage(now, EPOCH, &chunk(4, 8), &ctx, |_| Ok(())),
        Err(ErrorCode::BadChunk)
    );
    assert_eq!(
        rig.device
            .on_stage(now, EPOCH, &chunk(0, 9_000), &ctx, |_| Ok(())),
        Err(ErrorCode::TooLarge)
    );
    assert_eq!(
        rig.device
            .on_stage(now, EPOCH, &chunk(0, 2), &ctx, |_| Ok(())),
        Err(ErrorCode::BadChunk)
    );

    // Bad chunks in the middle of a transaction: a skipped offset, data
    // past the total, another total, another transaction. Then the good one.
    let bytes = cbor::encode(&StageChanges(vec![Change::RemoveRx(flow(7))]));
    let total = u32::try_from(bytes.len()).unwrap();
    let part = |txn, offset: u32, total, data: &[u8]| Stage {
        txn: TxnId(txn),
        total,
        offset,
        data: data.to_vec(),
    };
    let long = [&bytes[1..], &[0]].concat();
    let cases = [
        (part(6, 0, total, &bytes[..1]), Ok(1)),
        (part(6, 2, total, &bytes[2..]), Err(ErrorCode::BadChunk)),
        (part(6, 1, total, &long), Err(ErrorCode::BadChunk)),
        (part(6, 1, total + 1, &bytes[1..]), Err(ErrorCode::BadChunk)),
        (part(7, 1, total, &bytes[1..]), Err(ErrorCode::BadChunk)),
        (part(6, 1, total, &bytes[1..]), Ok(total)),
    ];
    for (chunk, result) in cases {
        assert_eq!(
            rig.device.on_stage(now, EPOCH, &chunk, &ctx, |_| Ok(())),
            result
        );
    }

    // Change kind 7 has no `change` choice: MALFORMED (README,
    // Conventions). A known kind with packet time 4 inside: UNKNOWN_VALUE.
    let mut unknown_packet_time =
        cbor::encode(&StageChanges(vec![Change::PutRx(rx(9, GROUP_8, 0))]));
    let key = unknown_packet_time
        .windows(2)
        .position(|pair| pair == [0x02, 0x03])
        .unwrap();
    unknown_packet_time[key + 1] = 0x04;
    let cases: [(String, ErrorCode); 5] = [
        (String::from("ff"), ErrorCode::Malformed),
        (String::from("81820700"), ErrorCode::Malformed),
        (hex::encode(unknown_packet_time), ErrorCode::UnknownValue),
        (String::from("9f820318 63ff"), ErrorCode::Malformed),
        (String::from("8182031863"), ErrorCode::UnknownFlow),
    ];
    for (txn, (hex, error)) in (10..).zip(cases) {
        let bytes = hex::decode(hex.replace(' ', "")).unwrap();
        assert_eq!(rig.stage_bytes(txn, &bytes), Err(error), "{hex}");
    }
}

/// [ROUTE-09]: which grandmaster a device accepts.
#[test]
fn accepted_epoch_rules() {
    let g = |n, epoch, established| Some(grandmaster(n, epoch, established));
    let mut device = DeviceRouting::new(committed(), Epoch(3), 8_192);
    let outputs = |d: &mut DeviceRouting| {
        std::iter::from_fn(|| d.poll_output())
            .filter(|o| !matches!(o, DeviceOutput::Join { .. }))
            .collect::<Vec<_>>()
    };
    outputs(&mut device);

    device.on_grandmaster(g(1, 5, false));
    assert!(outputs(&mut device).is_empty());

    device.on_grandmaster(g(1, 5, true));
    assert_eq!(
        outputs(&mut device),
        [
            DeviceOutput::StoreAcceptedEpoch(Epoch(5)),
            DeviceOutput::Register(dev(1))
        ]
    );

    device.on_grandmaster(g(2, 4, true));
    assert_eq!(outputs(&mut device), [DeviceOutput::Register(dev(2))]);
    assert_eq!(device.accepted_master(), None);
    device.on_grandmaster(g(2, 4, true));
    assert!(outputs(&mut device).is_empty());

    device.on_grandmaster(g(2, 5, true));
    assert_eq!(outputs(&mut device), [DeviceOutput::Register(dev(2))]);
    assert_eq!(device.accepted_epoch(), Epoch(5));
}

/// [ROUTE-32], [PROF-24], [TIME-19]: the stored table is restored; a
/// broken record gives the empty table; priority1 1 becomes 128, and a
/// device that is not master-capable uses 255.
#[test]
fn restore_rules() {
    let mut stored = committed();
    stored.clock_role.priority1 = ClockRole::PRIORITY1_MASTER;
    let bytes = cbor::encode(&stored);
    let restored = restore_table(Some(&bytes), SampleRate::Hz96000, true);
    assert_eq!(restored.clock_role.priority1, 128);
    assert_eq!(restored.rx, stored.rx);
    assert_eq!(
        restore_table(Some(&bytes), SampleRate::Hz96000, false)
            .clock_role
            .priority1,
        255
    );

    let empty = restore_table(Some(&bytes[..bytes.len() - 1]), SampleRate::Hz48000, true);
    assert_eq!(empty, empty_table(SampleRate::Hz48000, true));
    assert_eq!(empty.version, TableVersion::default());
    assert!(empty.active_endpoints.is_empty());
    assert_eq!(empty.system_config.latency_hardware, 8);
    assert_eq!(
        restore_table(None, SampleRate::Hz96000, true),
        empty_table(SampleRate::Hz96000, true)
    );
}
