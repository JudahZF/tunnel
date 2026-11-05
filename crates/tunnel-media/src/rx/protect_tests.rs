//! Protected receive on one host-class receiver, cycle by cycle (03
//! section 9): CT-AB-08 to CT-AB-12 at the receiver.
//!
//! Group 1 has a main RX half (flow 1) and a backup RX half (flow 2), both
//! N = 12 and L = 144, each to sinks 0 and 1. The main sender sends the
//! test pattern v(c, t) of sources 0 and 1, the backup v(c + 128, t), so
//! every presented sample shows its side. Each cycle c takes the packets
//! with timestamp c (when the test lets them through), moves time on,
//! decides the group slots and presents c to c + 11.

use alloc::vec;
use alloc::vec::Vec;

use tunnel_types::{
    ChannelRef, EndpointId, FlowId, FlowRx, Generation, GroupId, MediaTime, PacketTime, Path,
    ProtectRef, ProtectState, RxMap, SampleRate, Side,
};

use super::{Arrival, InternalTime, PreparedRx, Receiver};
use crate::header::MediaHeader;
use crate::payload::{pack_test_pattern, test_pattern};

const RATE: SampleRate = SampleRate::Hz96000;
const N: PacketTime = PacketTime::N12;
const L: u64 = 144;
const SECOND: u64 = 96_000;
/// Media time of the first cycle: 1 s, so every time exists.
const BASE: u64 = 96_000;

fn group() -> GroupId {
    GroupId::new(1).unwrap()
}

fn sink(channel: u16) -> ChannelRef {
    ChannelRef {
        endpoint: EndpointId([0xee; 16]),
        channel,
    }
}

fn half(id: u32, protect: ProtectRef) -> FlowRx {
    FlowRx {
        id: FlowId::new(id).unwrap(),
        generation: Generation(0),
        packet_time: N,
        channel_count: 2,
        map: (0..2)
            .map(|position| RxMap {
                position,
                sink: sink(position),
            })
            .collect(),
        declared_latency: u32::try_from(L).unwrap(),
        sender: tunnel_types::DeviceId([2, 0, 0, 0xff, 0xfe, 0, 0, u8::try_from(id).unwrap()]),
        group_a: None,
        group_b: None,
        protect: Some(protect),
    }
}

fn main_half(arm: u16) -> FlowRx {
    half(
        1,
        ProtectRef::Main {
            group: group(),
            arm,
        },
    )
}

fn backup_half() -> FlowRx {
    half(2, ProtectRef::Backup { group: group() })
}

/// The value that sink `k` presents at `p` from `side`.
fn expected(side: Side, k: u16, p: u64) -> i32 {
    let source = match side {
        Side::Main => k,
        Side::Backup => k + 128,
    };
    test_pattern(source, MediaTime(p - L)).get()
}

struct Rig {
    rx: Receiver,
    /// The next cycle start.
    c: u64,
    /// Whether each sender's packets get through: main, backup.
    main: bool,
    backup: bool,
    /// Only path B copies of the main get through (an A/B main flow).
    main_path_b_only: bool,
    reports: Vec<(GroupId, MediaTime)>,
    /// Each presented sample: (presentation time, sink 0 value, sink 1
    /// value).
    presented: Vec<(u64, i32, i32)>,
}

impl Rig {
    /// A receiver with both halves committed at `BASE`.
    fn new() -> Self {
        let mut rx = Receiver::with_capacity(RATE, InternalTime::Host { cycle: N }, 1_000, 8);
        for flow in [main_half(0), backup_half()] {
            rx.install(
                PreparedRx::new(&flow, MediaTime(BASE), 1_000).unwrap(),
                &mut drop,
            )
            .unwrap();
        }
        Self {
            rx,
            c: BASE,
            main: true,
            backup: true,
            main_path_b_only: false,
            reports: Vec::new(),
            presented: Vec::new(),
        }
    }

    fn deliver(&mut self, flow: u32, sources: [u16; 2], path: Path) {
        let header = MediaHeader {
            path,
            generation: Generation(0),
            flow: FlowId::new(flow).unwrap(),
            timestamp: MediaTime(self.c),
        };
        let mut datagram = header.encode().to_vec();
        let mut payload = vec![0; N.payload_len(2)];
        pack_test_pattern(N, &sources, MediaTime(self.c), &mut payload).unwrap();
        datagram.extend_from_slice(&payload);
        let arrival = Arrival {
            time: MediaTime(self.c).instant(RATE).unwrap(),
            interface: path,
            dscp: None,
        };
        self.rx.receive(&datagram, &arrival);
    }

    /// Runs one host cycle.
    fn cycle(&mut self) {
        if self.main {
            let path = if self.main_path_b_only {
                Path::B
            } else {
                Path::A
            };
            self.deliver(1, [0, 1], path);
        }
        if self.backup {
            self.deliver(2, [128, 129], Path::A);
        }
        let start = MediaTime(self.c);
        self.rx.advance(start.instant(RATE).unwrap());
        let reports = &mut self.reports;
        self.rx
            .decide_groups(start, N, |group, at| reports.push((group, at)));
        let mut block = [[0_i32; 12]; 2];
        self.rx
            .present_block(start, N, |sink, offset, samples| {
                samples.copy_to_i32(&mut block[usize::from(sink.channel)][offset..]);
            })
            .unwrap();
        for (offset, (a, b)) in block[0].iter().zip(&block[1]).enumerate() {
            self.presented.push((self.c + offset as u64, *a, *b));
        }
        self.c += 12;
    }

    fn run_until(&mut self, c: u64) {
        while self.c < c {
            self.cycle();
        }
    }

    fn state(&self) -> ProtectState {
        self.rx.protect_states().next().unwrap()
    }

    /// The side of each presented sample from `from` on, checked against
    /// both patterns: `None` for zeros.
    fn sides(&self, from: u64) -> Vec<(u64, Option<Side>)> {
        self.presented
            .iter()
            .filter(|(p, ..)| *p >= from)
            .map(|&(p, a, b)| {
                let side = [Side::Main, Side::Backup]
                    .into_iter()
                    .find(|&side| a == expected(side, 0, p) && b == expected(side, 1, p));
                let zero = a == 0 && b == 0;
                assert!(side.is_some() || zero, "sample at {p} is from no side");
                (p, side)
            })
            .collect()
    }

    /// The presentation times where the side changes, from `from` on: a
    /// change at `from` itself counts.
    fn cuts(&self, from: u64) -> Vec<(u64, Option<Side>)> {
        let sides = self.sides(from - 1);
        let mut changes = Vec::new();
        for pair in sides.windows(2) {
            if pair[0].1 != pair[1].1 {
                changes.push(pair[1]);
            }
        }
        changes
    }
}

/// A presentation time well after the start, with the group armed.
const ARMED: u64 = BASE + 1_200;

/// CT-AB-08 (a) to (d), [AB-23], [AB-26] to [AB-29], [AB-31], [AB-34]: one
/// hard cut with no missing sample, report, stay, return by command.
#[test]
fn switch_and_stay() {
    let mut rig = Rig::new();
    rig.run_until(ARMED);
    assert_eq!(
        rig.state(),
        ProtectState {
            group: group(),
            side: Side::Main,
            armed: true,
            split: false,
        }
    );
    assert!(
        rig.sides(BASE + L)
            .iter()
            .all(|(_, s)| *s == Some(Side::Main))
    );

    // (a) The main sender stops from media time x.
    let x = ARMED + 24;
    rig.run_until(x);
    rig.main = false;
    rig.run_until(x + 2_400);
    assert_eq!(rig.cuts(ARMED), [(x + L, Some(Side::Backup))]);
    assert_eq!(rig.reports, [(group(), MediaTime(x))]);
    assert_eq!(rig.state().side, Side::Backup);

    // (b) It comes back: the receiver stays on the backup.
    rig.main = true;
    rig.run_until(x + 9_600);
    assert_eq!(rig.cuts(ARMED), [(x + L, Some(Side::Backup))]);

    // (c) ProtectSwitch with side main: a cut at the first group slot after
    // the command, with no missing sample, and armed.
    let command = rig.c;
    rig.rx.protect_switch(group(), Side::Main);
    assert_eq!(rig.state().side, Side::Main);
    rig.run_until(command + 2_400);
    assert_eq!(rig.cuts(command), [(command, Some(Side::Main))]);
    assert!(rig.state().armed);
    assert_eq!(rig.reports.len(), 1);

    // (d) One single main slot missing while the backup is valid.
    let y = rig.c;
    rig.main = false;
    rig.cycle();
    rig.main = true;
    rig.run_until(y + 2_400);
    assert_eq!(
        rig.cuts(command),
        [(command, Some(Side::Main)), (y + L, Some(Side::Backup))]
    );
    assert_eq!(rig.reports[1], (group(), MediaTime(y)));
}

/// CT-AB-09, [AB-23], [AB-27]: no cut without a valid backup, and an A/B
/// main that keeps one path is valid.
#[test]
fn no_switch_without_a_valid_backup() {
    let mut rig = Rig::new();
    rig.run_until(ARMED);

    // (a) Both senders stop for 100 slots: zeros, no cut, then the main.
    let x = rig.c;
    rig.main = false;
    rig.backup = false;
    rig.run_until(x + 1_200);
    rig.main = true;
    rig.backup = true;
    rig.run_until(x + 2_400);
    assert_eq!(
        rig.cuts(ARMED),
        [(x + L, None), (x + 1_200 + L, Some(Side::Main))]
    );
    assert!(rig.reports.is_empty());

    // (b) The backup stops; meanwhile the main misses 10 slots.
    let y = rig.c;
    rig.backup = false;
    rig.run_until(y + 1_200);
    rig.main = false;
    rig.run_until(y + 1_320);
    rig.main = true;
    rig.run_until(y + 2_400);
    assert_eq!(
        rig.cuts(y),
        [(y + 1_200 + L, None), (y + 1_320 + L, Some(Side::Main))]
    );
    assert!(rig.reports.is_empty());

    // (c) Only path B copies of the main arrive: no cut, no gap.
    rig.backup = true;
    rig.main_path_b_only = true;
    let z = rig.c;
    rig.run_until(z + 2_400);
    assert!(rig.sides(z).iter().all(|(_, s)| *s == Some(Side::Main)));
    assert!(rig.reports.is_empty());
}

/// CT-AB-10, [AB-30]: a commit that puts the main halves disarms the group
/// until its first valid main slot, or for 1 s at most; a restart starts
/// on side main, disarmed.
#[test]
fn rearm_after_a_master_transaction() {
    // (a) The arm count rises at T, and the main is silent for 0.5 s.
    let mut rig = Rig::new();
    rig.run_until(ARMED);
    let t = rig.c + 2_400;
    rig.rx
        .install(
            PreparedRx::new(&main_half(1), MediaTime(t), 1_000).unwrap(),
            &mut drop,
        )
        .unwrap();
    rig.run_until(t);
    rig.main = false;
    rig.run_until(t + 3_000);
    assert!(!rig.state().armed);
    rig.run_until(t + SECOND / 2);
    rig.main = true;
    rig.run_until(t + SECOND);
    assert!(rig.reports.is_empty());
    assert!(rig.state().armed);
    assert_eq!(
        rig.cuts(ARMED),
        [(t + L, None), (t + SECOND / 2 + L, Some(Side::Main))]
    );

    // (b) The same, and the main does not come back: a cut at the first
    // group slot decided at or after T + 1 s, then no missing sample.
    let mut rig = Rig::new();
    rig.run_until(ARMED);
    let t = rig.c + 2_400;
    rig.rx
        .install(
            PreparedRx::new(&main_half(1), MediaTime(t), 1_000).unwrap(),
            &mut drop,
        )
        .unwrap();
    rig.run_until(t);
    rig.main = false;
    rig.run_until(t + SECOND + 2_400);
    let [(cut, Some(Side::Backup))] = rig.cuts(t + L + 1)[..] else {
        panic!("one cut to the backup: {:?}", rig.cuts(t + L + 1));
    };
    // The slot decided at the cycle t + 1 s presents from there.
    assert_eq!(cut, t + SECOND);
    assert_eq!(rig.reports, [(group(), MediaTime(t + SECOND - L))]);
    assert!(rig.sides(cut).iter().all(|(_, s)| *s == Some(Side::Backup)));

    // (c) A restart while the main is silent: side main, disarmed, and a
    // cut 1 s after the first presented media.
    let mut rig = Rig::new();
    rig.main = false;
    rig.run_until(BASE + SECOND / 2);
    assert_eq!(rig.state().side, Side::Main);
    assert!(!rig.state().armed);
    rig.run_until(BASE + SECOND + 2_400);
    let cuts = rig.cuts(BASE);
    let last = *cuts.last().unwrap();
    assert_eq!(last.1, Some(Side::Backup));
    assert!(last.0 <= BASE + SECOND + L, "{cuts:?}");
}

/// CT-AB-11 (a) and (c), [AB-31], [AB-28]: a command cuts at the next
/// group slot with no missing sample; a command for another group changes
/// nothing.
#[test]
fn switch_command() {
    let mut rig = Rig::new();
    rig.run_until(ARMED);
    let command = rig.c;
    rig.rx.protect_switch(group(), Side::Backup);
    rig.run_until(command + 1_200);
    assert_eq!(rig.cuts(ARMED), [(command, Some(Side::Backup))]);
    assert!(rig.reports.is_empty());

    rig.rx.protect_switch(GroupId::new(9).unwrap(), Side::Main);
    rig.run_until(command + 2_400);
    assert_eq!(rig.cuts(ARMED), [(command, Some(Side::Backup))]);
    assert_eq!(rig.rx.protect_states().count(), 1);
}

/// CT-AB-12, [AB-33], [AB-34]: with no `ProtectSwitch`, the split-mix alarm
/// rises 1 s after the cut; a command clears it; the receiver stays on the
/// backup.
#[test]
fn split_mix_alarm() {
    let mut rig = Rig::new();
    rig.run_until(ARMED);
    let x = rig.c;
    rig.main = false;
    // Slot x is decided at its deadline, the cycle x + L: the cut.
    let cut = x + L;
    rig.run_until(cut + SECOND - 12);
    assert_eq!(rig.state().side, Side::Backup);
    assert!(!rig.state().split);
    rig.run_until(cut + SECOND + 12);
    assert_eq!(
        rig.state(),
        ProtectState {
            group: group(),
            side: Side::Backup,
            armed: true,
            split: true,
        }
    );
    rig.rx.protect_switch(group(), Side::Backup);
    assert!(!rig.state().split);
    rig.run_until(x + 2 * SECOND);
    assert_eq!(rig.cuts(ARMED), [(x + L, Some(Side::Backup))]);
}

/// [AB-30], [TIME-36]: a clock step disarms the group; its side stays.
#[test]
fn clock_step_disarms() {
    let mut rig = Rig::new();
    rig.run_until(ARMED);
    rig.rx.protect_switch(group(), Side::Backup);
    rig.cycle();
    rig.rx.clock_step();
    assert_eq!(
        rig.state(),
        ProtectState {
            group: group(),
            side: Side::Backup,
            armed: false,
            split: false,
        }
    );
}
