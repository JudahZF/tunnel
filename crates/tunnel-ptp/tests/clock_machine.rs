//! Simulations of whole clock state machines on a simulated network.
//!
//! Each test follows a conformance test of 10-conformance.md or a scenario
//! of 02 section 11. Timestamps are ideal and the path delay is fixed, so
//! the tests check the state machine and the servo, not timestamp noise.

use std::net::{Ipv4Addr, SocketAddrV4};

use tunnel_ptp::{
    Announce, AnnounceError, Authority, Body, ClockAction, ClockConfig, ClockMachine, Flags,
    Header, Message, MessageType, OpenMaster, Output, Profile, Received, StoredClock,
    TIME_SOURCE_INTERNAL_OSCILLATOR, Target, Transmit, TunnelTlv, VerifiedAnnounce, seal_announce,
    verify_announce,
};
use tunnel_types::{
    ClockRole, ClockState, ControlAddresses, DeviceId, Epoch, Instant, LatencyClass, Path,
    PtpTimestamp, SystemId, SystemKey,
};

const MS: u64 = 1_000_000;
const SECOND: u64 = 1_000 * MS;
const PPT: i128 = 1_000_000_000_000;
/// TAI at simulation time 0, in nanoseconds.
const TAI_AT_ZERO: i128 = 1_790_000_000 * 1_000_000_000;
/// One-way delay of every link.
const PATH_DELAY: u64 = 5_000;
/// Bound A of a hardware-class device with transparent clocks.
const BOUND_A: i128 = 500;
/// Bound A of a host-class device.
const HOST_BOUND_A: i128 = 100_000;
const SYSTEM: SystemId = SystemId([0x3b; 16]);

fn key() -> SystemKey {
    SystemKey::from_bytes([0x42; 32])
}

fn device_id(n: u8) -> DeviceId {
    DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, n])
}

fn address(path: Path, n: u8) -> Ipv4Addr {
    match path {
        Path::A => Ipv4Addr::new(192, 168, 1, n),
        Path::B => Ipv4Addr::new(10, 0, 0, n),
    }
}

fn config(n: u8, master_capable: bool, ab: bool) -> ClockConfig {
    ClockConfig {
        device_id: device_id(n),
        profile: Profile::Tunnel {
            system_id: SYSTEM,
            key: key(),
            master_capable,
            control: ControlAddresses {
                a: SocketAddrV4::new(address(Path::A, n), 5141),
                b: ab.then(|| SocketAddrV4::new(address(Path::B, n), 5141)),
            },
        },
        domain: 84,
        latency_class: LatencyClass::Hardware,
        transparent_clocks: true,
        utc_offset: Some(37),
        seed: u64::from(n),
    }
}

/// [`config`] of a host-class device: software timestamps, one path.
fn host_config(n: u8, master_capable: bool) -> ClockConfig {
    ClockConfig {
        latency_class: LatencyClass::Host,
        ..config(n, master_capable, false)
    }
}

fn stored(priority1: u8, epoch: u32) -> StoredClock {
    StoredClock {
        role: ClockRole {
            priority1,
            priority2: 128,
        },
        epoch: Epoch(epoch),
    }
}

/// A local PTP clock: an oscillator error plus the adjustment that the
/// machine asks for.
struct SimClock {
    at_true: i128,
    at_local: i128,
    oscillator_ppt: i128,
    adjust_ppt: i128,
}

impl SimClock {
    fn read(&self, now: u64) -> i128 {
        let elapsed = i128::from(now) - self.at_true;
        self.at_local + elapsed + elapsed * (self.oscillator_ppt + self.adjust_ppt) / PPT
    }

    fn rebase(&mut self, now: u64) {
        self.at_local = self.read(now);
        self.at_true = i128::from(now);
    }

    fn timestamp(&self, now: u64) -> PtpTimestamp {
        PtpTimestamp::from_nanos(u128::try_from(self.read(now)).unwrap()).unwrap()
    }
}

#[derive(Clone, Debug)]
enum Event {
    Sent {
        message_type: MessageType,
        to: Target,
        path: Path,
        bytes: Vec<u8>,
    },
    Output(Output),
}

struct Node {
    machine: ClockMachine,
    clock: SimClock,
    id: u8,
    ab: bool,
    /// Real-time clock error, for `SetFromRealTimeClock`.
    rtc_error: i128,
    /// Its datagrams are lost.
    silent: bool,
    log: Vec<(u64, Event)>,
}

impl Node {
    fn has(&self, path: Path) -> bool {
        path == Path::A || self.ab
    }

    fn outputs_since(&self, since: u64) -> impl Iterator<Item = (u64, &Output)> {
        self.log.iter().filter_map(move |(at, event)| match event {
            Event::Output(output) if *at >= since => Some((*at, output)),
            _ => None,
        })
    }

    fn steps_since(&self, since: u64) -> Vec<u64> {
        self.outputs_since(since)
            .filter(|(_, output)| matches!(output, Output::Clock(ClockAction::Step { .. })))
            .map(|(at, _)| at)
            .collect()
    }

    fn states_since(&self, since: u64) -> Vec<(u64, ClockState)> {
        self.outputs_since(since)
            .filter_map(|(at, output)| match output {
                Output::State(state) => Some((at, *state)),
                _ => None,
            })
            .collect()
    }

    fn authority(&self) -> Vec<Authority> {
        self.outputs_since(0)
            .filter_map(|(_, output)| match output {
                Output::Authority(authority) => Some(*authority),
                _ => None,
            })
            .collect()
    }

    fn sent(&self, message_type: MessageType) -> impl Iterator<Item = (u64, Path, Target, &[u8])> {
        self.log.iter().filter_map(move |(at, event)| match event {
            Event::Sent {
                message_type: sent,
                to,
                path,
                bytes,
            } if *sent == message_type => Some((*at, *path, *to, bytes.as_slice())),
            _ => None,
        })
    }

    fn announces(&self) -> Vec<(u64, VerifiedAnnounce)> {
        self.sent(MessageType::Announce)
            .map(|(at, _, _, bytes)| (at, verify_announce(bytes, &key(), SYSTEM).unwrap()))
            .collect()
    }
}

struct Packet {
    at: u64,
    to: usize,
    path: Path,
    source: Ipv4Addr,
    bytes: Vec<u8>,
}

/// The extra delay in ns of a datagram, from its message and its send
/// time; `None` loses it.
type Impairment = Box<dyn FnMut(&Message, u64) -> Option<u64>>;

struct Sim {
    now: u64,
    nodes: Vec<Node>,
    packets: Vec<Packet>,
    /// PTP on this path is lost.
    blocked: [bool; 2],
    /// Delays one Sync in this many, with its `Follow_Up`, by 50 µs.
    delay_one_sync_in: Option<u64>,
    syncs: u64,
    delayed: Vec<(usize, Path, u16)>,
    impairment: Option<Impairment>,
}

impl Sim {
    fn new() -> Self {
        Self {
            now: 0,
            nodes: Vec::new(),
            packets: Vec::new(),
            blocked: [false; 2],
            delay_one_sync_in: None,
            syncs: 0,
            delayed: Vec::new(),
            impairment: None,
        }
    }

    fn add(
        &mut self,
        machine: ClockMachine,
        config: &ClockConfig,
        oscillator_ppt: i128,
        offset: i128,
    ) -> usize {
        self.nodes.push(Node {
            machine,
            clock: SimClock {
                at_true: i128::from(self.now),
                at_local: TAI_AT_ZERO + i128::from(self.now) + offset,
                oscillator_ppt,
                adjust_ppt: 0,
            },
            id: config.device_id.0[7],
            ab: matches!(&config.profile, Profile::Tunnel { control, .. } if control.b.is_some()),
            rtc_error: offset,
            silent: false,
            log: Vec::new(),
        });
        let index = self.nodes.len() - 1;
        self.drain(index);
        index
    }

    /// Row 2: a device creates the system and is master at once.
    fn create_system(&mut self, config: &ClockConfig) -> usize {
        let machine =
            ClockMachine::create_system(config.clone(), 128, Instant::from_nanos(self.now))
                .unwrap();
        self.add(machine, config, 0, 0)
    }

    /// Row 4: a device boots with a stored system key.
    fn start(
        &mut self,
        config: &ClockConfig,
        stored: StoredClock,
        oscillator_ppt: i128,
        offset: i128,
    ) -> usize {
        let machine = ClockMachine::start(config.clone(), stored, Instant::from_nanos(self.now));
        self.add(machine, config, oscillator_ppt, offset)
    }

    fn run_for(&mut self, duration: u64) {
        self.run_until(self.now + duration);
    }

    fn run_until(&mut self, end: u64) {
        let mut spins = 0;
        loop {
            let packets = self.packets.iter().map(|packet| packet.at);
            let timers = self
                .nodes
                .iter()
                .filter_map(|node| node.machine.poll_timeout())
                .map(Instant::as_nanos);
            let Some(next) = packets.chain(timers).min().filter(|&next| next <= end) else {
                self.now = self.now.max(end);
                return;
            };
            if next <= self.now {
                spins += 1;
                assert!(spins < 10_000, "a timer does not advance at {}", self.now);
            } else {
                spins = 0;
            }
            self.now = self.now.max(next);
            while let Some(index) = (0..self.packets.len())
                .filter(|&i| self.packets[i].at <= self.now)
                .min_by_key(|&i| self.packets[i].at)
            {
                let packet = self.packets.remove(index);
                self.deliver(&packet);
            }
            for index in 0..self.nodes.len() {
                if self.nodes[index]
                    .machine
                    .poll_timeout()
                    .is_some_and(|time| time.as_nanos() <= self.now)
                {
                    let clock = self.nodes[index].clock.timestamp(self.now);
                    self.nodes[index]
                        .machine
                        .handle_timeout(Instant::from_nanos(self.now), clock);
                    self.drain(index);
                }
            }
        }
    }

    fn deliver(&mut self, packet: &Packet) {
        let node = &mut self.nodes[packet.to];
        let timestamp = Some(node.clock.timestamp(self.now));
        node.machine.handle_message(
            Instant::from_nanos(self.now),
            Received {
                path: packet.path,
                source: packet.source,
                bytes: &packet.bytes,
                timestamp,
            },
        );
        self.drain(packet.to);
    }

    fn drain(&mut self, index: usize) {
        let now = self.now;
        while let Some(output) = self.nodes[index].machine.poll_output() {
            match output {
                Output::Transmit(transmit) => self.transmit(index, transmit),
                Output::Clock(action) => {
                    let node = &mut self.nodes[index];
                    node.clock.rebase(now);
                    match action {
                        ClockAction::Step { delta_ns } => node.clock.at_local += delta_ns,
                        ClockAction::Frequency(adjust) => {
                            node.clock.adjust_ppt = i128::from(adjust.0);
                        }
                        ClockAction::SetFromRealTimeClock => {
                            node.clock.at_local = TAI_AT_ZERO + i128::from(now) + node.rtc_error;
                        }
                    }
                    node.log.push((now, Event::Output(Output::Clock(action))));
                }
                other => self.nodes[index].log.push((now, Event::Output(other))),
            }
        }
    }

    fn transmit(&mut self, from: usize, transmit: Transmit) {
        let now = self.now;
        let message = Message::decode(&transmit.bytes).expect("own messages decode");
        if let Some(key) = transmit.timestamp {
            let sent = self.nodes[from].clock.timestamp(now);
            self.nodes[from]
                .machine
                .handle_tx_timestamp(Instant::from_nanos(now), key, sent);
        }
        let impaired = self
            .impairment
            .as_mut()
            .map_or(Some(0), |impairment| impairment(&message, now));
        let extra = self.extra_delay(from, transmit.path, &message) + impaired.unwrap_or(0);
        let sender = &self.nodes[from];
        let lost = sender.silent
            || self.blocked[usize::from(transmit.path == Path::B)]
            || impaired.is_none();
        if !lost {
            for to in 0..self.nodes.len() {
                let receiver = &self.nodes[to];
                let reaches = to != from
                    && receiver.has(transmit.path)
                    && match transmit.to {
                        Target::Multicast => true,
                        Target::Unicast(destination) => {
                            destination == address(transmit.path, receiver.id)
                        }
                    };
                if reaches {
                    self.packets.push(Packet {
                        at: now + PATH_DELAY + extra,
                        to,
                        path: transmit.path,
                        source: address(transmit.path, sender.id),
                        bytes: transmit.bytes.clone(),
                    });
                }
            }
        }
        self.nodes[from].log.push((
            now,
            Event::Sent {
                message_type: message.message_type(),
                to: transmit.to,
                path: transmit.path,
                bytes: transmit.bytes,
            },
        ));
    }

    /// A delayed Sync and its `Follow_Up` arrive 50 µs late: t2 − t1 grows.
    fn extra_delay(&mut self, from: usize, path: Path, message: &Message) -> u64 {
        const EXTRA: u64 = 50_000;
        let id = (from, path, message.header.sequence_id);
        match (message.message_type(), self.delay_one_sync_in) {
            (MessageType::Sync, Some(every)) => {
                self.syncs += 1;
                if self.syncs.is_multiple_of(every) {
                    self.delayed.push(id);
                    EXTRA
                } else {
                    0
                }
            }
            (MessageType::FollowUp, _) if self.delayed.contains(&id) => {
                self.delayed.retain(|delayed| *delayed != id);
                EXTRA
            }
            _ => 0,
        }
    }

    /// Sends a datagram to a node as if `from` (a device number) sent it.
    fn inject(&mut self, to: usize, from: u8, bytes: Vec<u8>) {
        self.packets.push(Packet {
            at: self.now,
            to,
            path: Path::A,
            source: address(Path::A, from),
            bytes,
        });
    }

    /// Returns local time of `a` minus local time of `b`.
    fn offset(&self, a: usize, b: usize) -> i128 {
        self.nodes[a].clock.read(self.now) - self.nodes[b].clock.read(self.now)
    }

    /// Runs for `duration` and returns the largest |offset(a, b)|, sampled
    /// every 5 ms.
    fn max_offset_for(&mut self, a: usize, b: usize, duration: u64) -> i128 {
        let end = self.now + duration;
        let mut worst = 0;
        while self.now < end {
            self.run_for(5 * MS);
            worst = worst.max(self.offset(a, b).abs());
        }
        worst
    }

    /// Runs for `duration` and returns offset(a, b) and the state of `a`
    /// every 100 ms.
    fn trace(&mut self, a: usize, b: usize, duration: u64) -> Vec<(i128, ClockState)> {
        let end = self.now + duration;
        let mut samples = Vec::new();
        while self.now < end {
            self.run_for(100 * MS);
            samples.push((self.offset(a, b), self.nodes[a].machine.state()));
        }
        samples
    }
}

/// CT-TIME-02 and [TIME-32]: a follower whose oscillator is 200 ppm fast
/// or slow locks and then stays within bound A. [TIME-30]: Status reports
/// `offset_f`, and 0 on the master. [TIME-14] and [TIME-09]: the follower
/// sends only `Delay_Req`, by unicast to the master, and the master answers
/// by unicast; both set unicastFlag (IEEE 1588 clause 13.3.2.8).
#[test]
fn follower_locks_at_200_ppm() {
    for oscillator_ppt in [200_000_000, -200_000_000] {
        let mut sim = Sim::new();
        let master = sim.create_system(&config(1, true, false));
        let follower = sim.start(
            &config(2, false, false),
            stored(255, 0),
            oscillator_ppt,
            i128::from(3 * SECOND),
        );
        sim.run_until(6 * SECOND);

        assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);
        assert!(sim.nodes[follower].steps_since(0).len() <= 2);
        sim.nodes[follower].machine.take_status_offset();
        let worst = sim.max_offset_for(follower, master, 4 * SECOND);
        assert!(
            worst <= BOUND_A,
            "offset {worst} ns at {oscillator_ppt} ppt"
        );
        let reported = sim.nodes[follower].machine.take_status_offset();
        assert!(i128::from(reported).abs() <= BOUND_A);
        assert_eq!(sim.nodes[master].machine.take_status_offset(), 0);
        for (node, message_type) in [
            (follower, MessageType::DelayReq),
            (master, MessageType::DelayResp),
        ] {
            let mut sent = sim.nodes[node].sent(message_type).peekable();
            assert!(sent.peek().is_some());
            for (_, _, to, bytes) in sent {
                assert!(matches!(to, Target::Unicast(_)));
                let header = Message::decode(bytes).unwrap().header;
                assert!(header.flags.contains(Flags::UNICAST), "{message_type:?}");
            }
        }

        let follower = &sim.nodes[follower];
        assert!(
            follower
                .states_since(2 * SECOND)
                .iter()
                .all(|(_, state)| *state == ClockState::Locked)
        );
        for (_, event) in &follower.log {
            if let Event::Sent {
                message_type, to, ..
            } = event
            {
                assert_eq!(*message_type, MessageType::DelayReq);
                assert_eq!(*to, Target::Unicast(address(Path::A, 1)));
            }
        }
        // Delay_Req spacing: at least the 125 ms minimum.
        let times: Vec<u64> = follower
            .sent(MessageType::DelayReq)
            .map(|(at, ..)| at)
            .collect();
        assert!(times.len() > 20);
        assert!(times.windows(2).all(|pair| pair[1] - pair[0] >= 125 * MS));
    }
}

/// CT-TIME-07 and [TIME-34]: one delayed Sync in 16 never steps a locked
/// follower. A master time jump of 1 ms steps it once, only after `offset_f`
/// stayed above S on 8 Syncs, and it locks again.
#[test]
fn delayed_syncs_never_step_and_a_time_jump_steps_once() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, false));
    let follower = sim.start(&config(2, true, false), stored(128, 0), 50_000_000, 0);
    sim.run_until(6 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);

    let delays_from = sim.now;
    sim.delay_one_sync_in = Some(16);
    let worst = sim.max_offset_for(follower, master, 6 * SECOND);
    sim.delay_one_sync_in = None;
    assert!(worst <= BOUND_A, "offset {worst} ns with delayed Syncs");
    assert!(sim.nodes[follower].steps_since(delays_from).is_empty());
    assert!(sim.nodes[follower].states_since(delays_from).is_empty());

    let jump = sim.now;
    sim.nodes[master].clock.rebase(jump);
    sim.nodes[master].clock.at_local += 1_000_000;
    sim.run_for(4 * SECOND);
    let steps = sim.nodes[follower].steps_since(jump);
    assert_eq!(steps.len(), 1);
    assert!(
        steps[0] - jump >= 7 * 125 * MS,
        "stepped after {} ns",
        steps[0] - jump
    );
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);
    assert!(sim.max_offset_for(follower, master, SECOND) <= BOUND_A);
}

/// The largest |offset| of `samples`, and how many of them are Locked
/// with |offset| > `bound`.
fn worst_and_false_lock(samples: &[(i128, ClockState)], bound: i128) -> (i128, usize) {
    let worst = samples.iter().map(|(offset, _)| offset.abs()).max();
    let false_lock = samples
        .iter()
        .filter(|(offset, state)| *state == ClockState::Locked && offset.abs() > bound)
        .count();
    (worst.unwrap_or(0), false_lock)
}

/// R3-1: each Sync and its `Follow_Up` wait the same 0 to 100 µs.
fn late_sync_pairs(message: &Message) -> u64 {
    match message.message_type() {
        MessageType::Sync | MessageType::FollowUp => {
            u64::from(message.header.sequence_id).wrapping_mul(6_364_136_223_846_793_005) % 100_000
        }
        _ => 0,
    }
}

/// One phase of [`host_follower_tracks_when_delay_responses_stop`]: the
/// `Delay_Resp` sequenceIds that arrive, and the follower's oscillator
/// error in ppt.
type Phase = (fn(u16) -> bool, i128);

/// [TIME-54], R3-1: a host-class follower whose Syncs wait 0 to 100 µs and
/// whose `Delay_Req` exchanges are clean puts almost all the weight on the
/// `Delay_Req` direction. The `Delay_Resp` messages then stop while Sync
/// goes on and its oscillator moves by +20 ppm; later only one in 3
/// arrives while it moves back by 20 ppm; then all arrive again. The
/// follower drops the stale and old exchanges, follows the Sync direction, never
/// steps, and stays well inside bound A. With the exchanges back, it
/// weights both directions again: the Sync direction alone would hold it
/// about 8 µs behind. Before, it moved the old exchanges with its own
/// frequency estimate: 1.2 ms off 60 s after the change, and Locked.
#[test]
fn host_follower_tracks_when_delay_responses_stop() {
    let mut sim = Sim::new();
    sim.impairment = Some(Box::new(|message, _| Some(late_sync_pairs(message))));
    let master = sim.create_system(&config(1, true, false));
    let follower = sim.start(&host_config(2, false), stored(255, 0), 0, 0);
    sim.run_until(200 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);

    let change = sim.now;
    let phases: [Phase; 3] = [
        (|_| false, 20_000_000),
        (|sequence_id| sequence_id % 3 == 0, 0),
        (|_| true, 0),
    ];
    let mut samples = Vec::new();
    for (n, (delivered, oscillator_ppt)) in phases.into_iter().enumerate() {
        sim.impairment = Some(Box::new(move |message, _| {
            let lost = message.message_type() == MessageType::DelayResp
                && !delivered(message.header.sequence_id);
            (!lost).then(|| late_sync_pairs(message))
        }));
        let clock = &mut sim.nodes[follower].clock;
        clock.rebase(sim.now);
        clock.oscillator_ppt = oscillator_ppt;
        samples = sim.trace(follower, master, 60 * SECOND);
        let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
        assert!(
            worst <= HOST_BOUND_A / 2 && false_lock == 0,
            "phase {n}: worst offset {worst} ns, {false_lock} samples Locked beyond bound A"
        );
    }
    let (end, _) = worst_and_false_lock(&samples[500..], HOST_BOUND_A);
    assert!(end <= 3_000, "offset up to {end} ns in the last 10 s");
    assert!(sim.nodes[follower].steps_since(change).is_empty());
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);
}

/// [TIME-54], R3-2: a host-class master's time jumps back while the
/// follower's `Delay_Req` is in flight, so its `Delay_Resp` arrives before
/// any Sync of the new timeline. That exchange mixes two timelines. On the
/// 5 µs link a 10 ms jump gives it a path delay of about −5 ms: the
/// follower rejects it. On a 3 ms path a 5 ms jump gives +0.5 ms, which
/// only the new delay window after the step removes. Either way the
/// follower steps at most twice and locks again. Before, the −5 ms stayed
/// in the delay minimum: 232 steps in 300 s, and 5 ms behind. A conforming
/// master never steps ([TIME-35]); this is a fault test.
#[test]
fn host_follower_recovers_from_a_master_jump_across_a_delay_req() {
    for (path, jump) in [(0, 10 * MS), (3 * MS, 5 * MS)] {
        let mut sim = Sim::new();
        sim.impairment = Some(Box::new(move |_, _| Some(path)));
        let master = sim.create_system(&host_config(1, true));
        let follower = sim.start(&host_config(2, false), stored(255, 0), 0, 0);
        sim.run_until(200 * SECOND);
        assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);

        // Run to the next Delay_Req: it is in flight.
        let sent = sim.nodes[follower].sent(MessageType::DelayReq).count();
        while sim.nodes[follower].sent(MessageType::DelayReq).count() == sent {
            let next = sim.nodes[follower].machine.poll_timeout().unwrap();
            sim.run_until(next.as_nanos().max(sim.now + 1));
        }
        let jumped = sim.now;
        sim.nodes[master].clock.rebase(jumped);
        sim.nodes[master].clock.at_local -= i128::from(jump);
        let samples = sim.trace(follower, master, 300 * SECOND);

        let steps = sim.nodes[follower].steps_since(jumped);
        assert!(
            steps.len() <= 2 && steps.iter().all(|at| at - jumped < 10 * SECOND),
            "path {path} ns: steps at {:?} ms after the jump",
            steps
                .iter()
                .map(|at| (at - jumped) / MS)
                .collect::<Vec<_>>()
        );
        let settled = &samples[100..];
        let (worst, _) = worst_and_false_lock(settled, HOST_BOUND_A);
        assert!(
            worst <= HOST_BOUND_A
                && settled
                    .iter()
                    .all(|(_, state)| *state == ClockState::Locked),
            "path {path} ns, from 10 s after the jump: worst offset {worst} ns, states {:?}",
            sim.nodes[follower].states_since(jumped)
        );
    }
}

/// R3-4: a hardware-class master and a host-class follower whose
/// `Delay_Req` messages wait 0 to 300 µs; Sync is clean. Every datagram
/// waits `before` ns more for 200 s; then PTP is lost for `outage` ns,
/// and every datagram waits `after` ns more for 60 s. Returns the samples
/// of the 60 s and the follower's states from the change on.
fn path_delay_change(
    before: u64,
    after: u64,
    outage: u64,
) -> (Vec<(i128, ClockState)>, Vec<ClockState>) {
    let noisy_delay_req = move |extra: u64| {
        move |message: &Message, now: u64| {
            let noise = if message.message_type() == MessageType::DelayReq {
                now.wrapping_mul(6_364_136_223_846_793_005) % 300_000
            } else {
                0
            };
            Some(extra + noise)
        }
    };
    let mut sim = Sim::new();
    sim.impairment = Some(Box::new(noisy_delay_req(before)));
    let master = sim.create_system(&config(1, true, false));
    let follower = sim.start(&host_config(2, false), stored(255, 0), 0, 0);
    sim.run_until(200 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);
    let change = sim.now;
    sim.impairment = Some(Box::new(noisy_delay_req(after)));
    if outage > 0 {
        sim.blocked[0] = true;
        sim.run_for(outage);
        sim.blocked[0] = false;
    }
    let samples = sim.trace(follower, master, 60 * SECOND);
    assert!(sim.nodes[follower].steps_since(change).is_empty());
    let states = sim.nodes[follower].states_since(change);
    (
        samples,
        states.into_iter().map(|(_, state)| state).collect(),
    )
}

/// [TIME-54], R3-4: the path delay rises by 300 µs in both directions.
/// Sync is clean and carries the weight, so on the old delay floor the
/// follower would move 300 µs behind the master and report Locked for
/// minutes (R3: −294 µs at 30 s, −300 µs at 120 s). It finds the new floor
/// in two delay blocks after the change (6 to 9 s), leaves Locked, and
/// locks again near the master.
#[test]
fn host_follower_relocks_after_a_path_delay_increase() {
    let (samples, states) = path_delay_change(0, 300_000, 0);
    let (_, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
    let (settled, _) = worst_and_false_lock(&samples[300..], HOST_BOUND_A);
    assert!(
        false_lock <= 90
            && states.first() == Some(&ClockState::Acquiring)
            && samples[300..]
                .iter()
                .all(|(_, state)| *state == ClockState::Locked)
            && settled <= HOST_BOUND_A / 4,
        "{false_lock} samples Locked beyond bound A, states {states:?}, worst offset from 30 s \
         {settled} ns"
    );
}

/// [TIME-54], R3-4: the path delay falls by 300 µs in both directions. The
/// delay minimum follows at once; the follower stays Locked and inside
/// bound A.
#[test]
fn host_follower_follows_a_path_delay_decrease() {
    let (samples, states) = path_delay_change(300_000, 0, 0);
    let (worst, _) = worst_and_false_lock(&samples, HOST_BOUND_A);
    assert!(
        worst <= HOST_BOUND_A / 2 && states.is_empty(),
        "worst offset {worst} ns, states {states:?}"
    );
}

/// [TIME-54]: the path delay rises by 300 µs while PTP is lost for 1 s.
/// The follower enters holdover with a new delay window, so it acquires on
/// the new delay floor and never reports Locked beyond bound A. With the
/// old window it would move 300 µs behind and lock there.
#[test]
fn host_follower_acquires_a_new_path_delay_after_holdover() {
    let (samples, states) = path_delay_change(0, 300_000, SECOND);
    let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
    assert!(
        false_lock == 0
            && states
                == [
                    ClockState::Holdover,
                    ClockState::Acquiring,
                    ClockState::Locked
                ],
        "{false_lock} samples Locked beyond bound A, worst offset {worst} ns, states {states:?}"
    );
}

/// The extra delay of a `Delay_Req` sent at `now`: 0 to `jitter` ns.
fn delay_req_jitter(message: &Message, now: u64, jitter: u64) -> u64 {
    if message.message_type() == MessageType::DelayReq {
        now.wrapping_mul(6_364_136_223_846_793_005) % jitter
    } else {
        0
    }
}

/// R4: a hardware-class master and a host-class follower on the 5 µs link.
/// Each datagram waits what `impairment` returns for its message and send
/// time, or is lost. Runs to `end` and returns the follower's offset and
/// state every 100 ms from 200 s on, its states from 200 s, and its steps.
fn host_follower_from_200_s(
    impairment: impl FnMut(&Message, u64) -> Option<u64> + 'static,
    end: u64,
) -> (Vec<(i128, ClockState)>, Vec<ClockState>, usize) {
    let mut sim = Sim::new();
    sim.impairment = Some(Box::new(impairment));
    let master = sim.create_system(&config(1, true, false));
    let follower = sim.start(&host_config(2, false), stored(255, 0), 0, 0);
    sim.run_until(200 * SECOND);
    let samples = sim.trace(follower, master, end - 200 * SECOND);
    let node = &sim.nodes[follower];
    let states = node.states_since(200 * SECOND);
    (
        samples,
        states.into_iter().map(|(_, state)| state).collect(),
        node.steps_since(200 * SECOND).len(),
    )
}

/// [TIME-54], R4-1: from 200 s the path delay rises by 10 µs in both
/// directions every 10 s, to 300 µs at 500 s; `Delay_Req` messages wait 0
/// to 300 µs. Each step is far below the measurements' spread, so a check
/// against the running median of the blocks missed it: the follower stayed
/// Locked and 190 µs off (−174 µs at 400 s). Here no confirmation of the
/// old floor comes for 30 s, the window restarts on the risen measurements
/// and the follower acquires again; it never reports Locked beyond bound A.
/// 50 s after the rise ends it is Locked within half of bound A: a floor
/// that measurements still confirm can be up to 60 µs low.
#[test]
fn host_follower_does_not_stay_locked_on_a_slowly_rising_path_delay() {
    let ramp = |now: u64| 10_000 * (now.saturating_sub(200 * SECOND) / (10 * SECOND)).min(30);
    let (samples, states, steps) = host_follower_from_200_s(
        move |message, now| Some(ramp(now) + delay_req_jitter(message, now, 300_000)),
        600 * SECOND,
    );
    let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
    let (end, _) = worst_and_false_lock(&samples[3_500..], HOST_BOUND_A);
    assert!(
        false_lock == 0
            && steps == 0
            && states.contains(&ClockState::Acquiring)
            && samples[3_500..]
                .iter()
                .all(|(_, state)| *state == ClockState::Locked)
            && end <= HOST_BOUND_A / 2,
        "{false_lock} samples Locked beyond bound A, worst offset {worst} ns, {steps} steps, \
         from 550 s {end} ns, states {states:?}"
    );
}

/// [TIME-54], R4-1: a rise of 150 µs in both directions at 200 s, inside a
/// `Delay_Req` jitter of 0 to 600 µs. The rise is smaller than the gap
/// between the block medians and the floor, so the running median missed
/// it, and the follower stayed Locked and 150 µs off for minutes. Here 48
/// measurements in a row more than 100 µs above the floor restart the
/// window, and the follower locks again near the master once 128 set the
/// new floor.
#[test]
fn host_follower_relocks_after_a_path_delay_rise_inside_the_jitter() {
    let (samples, states, steps) = host_follower_from_200_s(
        |message, now| {
            let rise = if now >= 200 * SECOND { 150_000 } else { 0 };
            Some(rise + delay_req_jitter(message, now, 600_000))
        },
        300 * SECOND,
    );
    let (_, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
    let (settled, _) = worst_and_false_lock(&samples[300..], HOST_BOUND_A);
    assert!(
        false_lock <= 90
            && steps == 0
            && states.first() == Some(&ClockState::Acquiring)
            && samples[300..]
                .iter()
                .all(|(_, state)| *state == ClockState::Locked)
            && settled <= HOST_BOUND_A / 4,
        "{false_lock} samples Locked beyond bound A, {steps} steps, states {states:?}, worst \
         offset from 30 s {settled} ns"
    );
}

/// [TIME-54], R4-2: only one `Delay_Resp` in `n` arrives, from the start;
/// `Delay_Req` messages wait 0 to 300 µs, and the path delay rises by
/// 300 µs in both directions at 200 s. Before, the delay window aged only
/// with arriving exchanges: one in 100 kept the old floor for minutes, and
/// the follower stayed Locked 290 µs off. With fewer than 8 exchanges in
/// 3 s the offset comes from the Sync direction alone, which does not
/// qualify timing: the follower does not report Locked at all.
#[test]
fn host_follower_with_sparse_delay_responses_is_not_locked() {
    for n in [4, 20, 100] {
        let (samples, states, steps) = host_follower_from_200_s(
            move |message, now| {
                let lost = message.message_type() == MessageType::DelayResp
                    && !message.header.sequence_id.is_multiple_of(n);
                let rise = if now >= 200 * SECOND { 300_000 } else { 0 };
                (!lost).then(|| rise + delay_req_jitter(message, now, 300_000))
            },
            600 * SECOND,
        );
        let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
        assert!(
            false_lock == 0 && steps == 0,
            "one in {n}: {false_lock} samples Locked beyond bound A, worst offset {worst} ns, \
             {steps} steps, states {states:?}"
        );
    }
}

/// [TIME-54], R4-2: every `Delay_Resp` is lost from 200 s to 300 s while
/// the path delay rises by 300 µs in both directions; Sync goes on. The
/// follower leaves Locked when its `Delay_Req` window goes stale, and the
/// old floor, without a confirmation for 30 s, does not qualify timing
/// when the exchanges return. The new exchanges restart the window, and the
/// follower locks again near the master.
#[test]
fn host_follower_relocks_on_fresh_delay_evidence_after_lost_responses() {
    let (samples, states, steps) = host_follower_from_200_s(
        |message, now| {
            let lost = message.message_type() == MessageType::DelayResp
                && (200 * SECOND..300 * SECOND).contains(&now);
            let rise = if now >= 200 * SECOND { 300_000 } else { 0 };
            (!lost).then(|| rise + delay_req_jitter(message, now, 300_000))
        },
        400 * SECOND,
    );
    let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
    let (end, _) = worst_and_false_lock(&samples[1_500..], HOST_BOUND_A);
    assert!(
        false_lock == 0
            && steps == 0
            && states.first() == Some(&ClockState::Acquiring)
            && samples[1_500..]
                .iter()
                .all(|(_, state)| *state == ClockState::Locked)
            && end <= HOST_BOUND_A / 4,
        "{false_lock} samples Locked beyond bound A, worst offset {worst} ns, {steps} steps, \
         from 350 s {end} ns, states {states:?}"
    );
}

/// R5's Sync noise: each Sync and its `Follow_Up` wait the same delay, the
/// sum of U(0, 40 µs), U(0, 150 µs) and U(0, 250 µs) drawn from the
/// sequenceId and `seed`. Other messages wait none.
fn sync_noise(message: &Message, seed: u64) -> u64 {
    if !matches!(
        message.message_type(),
        MessageType::Sync | MessageType::FollowUp
    ) {
        return 0;
    }
    let z = (u64::from(message.header.sequence_id) ^ seed.wrapping_mul(7_549_264_371))
        .wrapping_mul(6_364_136_223_846_793_005);
    z % 40_000 + z.rotate_left(13) % 150_000 + z.rotate_left(29) % 250_000
}

/// [TIME-54], R5-1: under R5's Sync noise every `Delay_Resp` is lost from
/// 200 s to 500 s. The 200 s age empties the delay window, and the first
/// measurements after the loss build a new floor. Before, that floor was
/// current at once: seed 1 locked again 1.3 s after the loss, while the
/// floor and the frequency estimate still moved, and was up to 139 µs off.
/// A floor that an empty window builds now qualifies only once it settles.
#[test]
fn host_follower_relocks_on_a_settled_floor_after_the_window_ages_out() {
    for seed in 1..=4 {
        let (samples, states, steps) = host_follower_from_200_s(
            move |message, now| {
                let lost = message.message_type() == MessageType::DelayResp
                    && (200 * SECOND..500 * SECOND).contains(&now);
                (!lost).then(|| sync_noise(message, seed))
            },
            600 * SECOND,
        );
        let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
        assert!(
            false_lock == 0
                && steps == 0
                && samples[3_500..]
                    .iter()
                    .all(|(_, state)| *state == ClockState::Locked),
            "seed {seed}: {false_lock} samples Locked beyond bound A, worst offset {worst} ns, \
             {steps} steps, states {states:?}"
        );
    }
}

/// [TIME-54]: a host-class follower starts under R5's Sync noise. Before,
/// an empty delay window counted as current, so the follower locked on the
/// first few measurements, whose smallest sits far above the floor: 30 of
/// 50 seeds were Locked beyond bound A, up to 667 µs off. It now locks only
/// on a settled floor.
#[test]
fn host_follower_starts_on_a_settled_floor() {
    for seed in 1..=8 {
        let mut sim = Sim::new();
        sim.impairment = Some(Box::new(move |message, _| Some(sync_noise(message, seed))));
        let master = sim.create_system(&config(1, true, false));
        let follower = sim.start(&host_config(2, false), stored(255, 0), 0, 0);
        let samples = sim.trace(follower, master, 90 * SECOND);
        let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
        assert!(
            false_lock == 0
                && samples
                    .last()
                    .is_some_and(|(_, state)| *state == ClockState::Locked),
            "seed {seed}: {false_lock} samples Locked beyond bound A, worst offset {worst} ns"
        );
    }
}

/// [TIME-54]: under R5's Sync noise all PTP traffic is lost for 1 s at
/// 200 s. Holdover clears the delay window. Before, the first measurements
/// after it built a floor that was current at once, and the follower locked
/// on it: 40 of 50 seeds were Locked beyond bound A. It now locks again only
/// once the new floor settles.
#[test]
fn host_follower_relocks_on_a_settled_floor_after_holdover() {
    for seed in 1..=4 {
        let (samples, states, steps) = host_follower_from_200_s(
            move |message, now| {
                (!(200 * SECOND..201 * SECOND).contains(&now)).then(|| sync_noise(message, seed))
            },
            260 * SECOND,
        );
        let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
        assert!(
            false_lock == 0
                && steps == 0
                && states.first() == Some(&ClockState::Holdover)
                && samples[400..]
                    .iter()
                    .all(|(_, state)| *state == ClockState::Locked),
            "seed {seed}: {false_lock} samples Locked beyond bound A, worst offset {worst} ns, \
             {steps} steps, states {states:?}"
        );
    }
}

/// [TIME-54], R7-2: from 200 s for 15 s each Sync and its `Follow_Up` wait
/// 300 µs more, with under 10 µs of jitter; the path is otherwise quiet. The
/// rise restarts the delay window. Before, the quiet restarted floor
/// qualified after 8 measurements in a row within 10 µs of it, and every
/// seed was Locked beyond bound A until the episode ended, up to 254 µs. A
/// restarted floor now settles only by count, which outlasts the episode.
#[test]
fn host_follower_does_not_lock_on_a_short_quiet_rise() {
    for seed in 1..=4 {
        let (samples, states, steps) = host_follower_from_200_s(
            move |message, now| {
                let sync = matches!(
                    message.message_type(),
                    MessageType::Sync | MessageType::FollowUp
                );
                let episode = sync && (200 * SECOND..215 * SECOND).contains(&now);
                Some(if episode {
                    300_000 + sync_noise(message, seed) % 10_000
                } else {
                    0
                })
            },
            300 * SECOND,
        );
        let (worst, false_lock) = worst_and_false_lock(&samples, HOST_BOUND_A);
        assert!(
            false_lock == 0
                && steps == 0
                && samples[600..]
                    .iter()
                    .all(|(_, state)| *state == ClockState::Locked),
            "seed {seed}: {false_lock} samples Locked beyond bound A, worst offset {worst} ns, \
             {steps} steps, states {states:?}"
        );
    }
}

/// [TIME-54], [AB-19], R5-2: from 200 s Sync and `Follow_Up` arrive on one
/// path at a time, alternating every 500 ms, under R5's noise on the
/// Syncs. Each change of parent port clears the windows, and they never
/// fill again. Before, each change renewed the 3 s exception, and the
/// follower stayed Locked on the Sync estimate throughout, up to 315 µs
/// off. The exception now runs from the first change only: the follower
/// acquires 3 s after it and does not lock again.
#[test]
fn port_changes_do_not_extend_the_sync_estimate_exception() {
    let mut sim = Sim::new();
    sim.impairment = Some(Box::new(|message, now| {
        if !matches!(
            message.message_type(),
            MessageType::Sync | MessageType::FollowUp
        ) {
            return Some(0);
        }
        let active = (now.saturating_sub(200 * SECOND) / (500 * MS)) % 2;
        let on_b = message.header.source.port == 2;
        (now < 200 * SECOND || u64::from(on_b) == active).then(|| sync_noise(message, 0))
    }));
    let master = sim.create_system(&config(1, true, true));
    let follower_config = ClockConfig {
        latency_class: LatencyClass::Host,
        ..config(2, false, true)
    };
    let follower = sim.start(&follower_config, stored(255, 0), 0, 0);
    sim.run_until(200 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);
    let samples = sim.trace(follower, master, 120 * SECOND);
    let states = sim.nodes[follower].states_since(200 * SECOND);
    // The first change: Syncs move to B at 200.5 s, and T_sync_rx expires
    // on A 375 ms later.
    let first_change = 200 * SECOND + 875 * MS;
    assert!(
        states.first().is_some_and(
            |&(at, state)| state == ClockState::Acquiring && at <= first_change + 3 * SECOND
        ) && samples[40..]
            .iter()
            .all(|(_, state)| *state != ClockState::Locked),
        "states {states:?}"
    );
}

/// CT-TIME-05 (b), [TIME-26], rows 6, 14 and 15, 05 section 5.4: with no
/// master, two master-capable devices listen for `T_listen`, claim with `E_s`
/// and priority1 128, BMCA keeps the lower device ID, and after `T_settle`
/// it is master with `E_s` + 1 and priority1 1. The other device follows; its
/// real-time clock was 2 ms off, so it steps once, after a full window.
#[test]
fn election_with_no_master() {
    let mut sim = Sim::new();
    let first = sim.start(&config(1, true, false), stored(128, 4), 0, 0);
    let second = sim.start(
        &config(2, true, false),
        stored(128, 4),
        30_000_000,
        2_000_000,
    );
    sim.run_until(6 * SECOND);

    let winner = &sim.nodes[first];
    assert_eq!(winner.machine.state(), ClockState::Master);
    assert_eq!(winner.machine.master_epoch(), Some(Epoch(5)));
    assert_eq!(winner.authority(), [Authority::Start { epoch: Epoch(5) }]);
    let announces = winner.announces();
    let (first_at, first_announce) = announces[0];
    assert!(first_at >= SECOND, "Announce before T_listen at {first_at}");
    assert_eq!(first_announce.announce.grandmaster.priority1, 128);
    assert_eq!(
        (first_announce.tlv.epoch, first_announce.tlv.established),
        (Epoch(4), false)
    );
    let (established_at, established) = announces
        .iter()
        .find(|(_, announce)| announce.tlv.established)
        .unwrap();
    assert_eq!(established_at - first_at, SECOND);
    assert_eq!(established.announce.grandmaster.priority1, 1);
    assert_eq!(established.tlv.epoch, Epoch(5));
    // ROUTE-11: the epoch is stored before authority starts.
    let order: Vec<&Output> = winner
        .outputs_since(0)
        .map(|(_, output)| output)
        .filter(|output| matches!(output, Output::Store(_) | Output::Authority(_)))
        .collect();
    assert_eq!(
        order[order.len() - 2..],
        [
            &Output::Store(StoredClock {
                role: ClockRole {
                    priority1: 1,
                    priority2: 128
                },
                epoch: Epoch(5)
            }),
            &Output::Authority(Authority::Start { epoch: Epoch(5) }),
        ]
    );

    let loser = &sim.nodes[second];
    assert!(loser.authority().is_empty());
    assert_eq!(loser.machine.state(), ClockState::Locked);
    let followed_at = loser
        .states_since(0)
        .iter()
        .find(|(_, state)| *state == ClockState::Acquiring)
        .unwrap()
        .0;
    let steps = loser.steps_since(0);
    assert_eq!(steps.len(), 1);
    assert!(steps[0] - followed_at >= 7 * 125 * MS);
    let grandmaster = loser.machine.grandmaster().unwrap();
    assert_eq!(
        (
            grandmaster.device,
            grandmaster.epoch,
            grandmaster.established
        ),
        (device_id(1), Epoch(5), true)
    );
}

/// CT-ROUTE-08, rows 12, 13 and 15, 05 section 5.3: the master goes
/// silent. The backup claims `T_announce_rx` after the master's last
/// Announce, takes epoch `E_s` + 1 after `T_settle`, and the other follower
/// moves to it with no clock step.
#[test]
fn master_loss_with_backup() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, false));
    let backup = sim.start(&config(3, true, false), stored(2, 0), 20_000_000, 0);
    let other = sim.start(&config(2, false, false), stored(255, 0), -30_000_000, 0);
    sim.run_until(6 * SECOND);
    assert_eq!(sim.nodes[backup].machine.state(), ClockState::Locked);
    assert_eq!(sim.nodes[other].machine.state(), ClockState::Locked);

    sim.nodes[master].silent = true;
    let last_announce = sim.nodes[master].announces().last().unwrap().0;
    sim.run_for(3 * SECOND);

    let announces = sim.nodes[backup].announces();
    let (claim_at, claim) = announces[0];
    let since_last = claim_at - last_announce;
    assert!(
        (750 * MS..1_000 * MS).contains(&since_last),
        "claimed {since_last} ns after the last Announce"
    );
    assert_eq!(
        (
            claim.announce.grandmaster.priority1,
            claim.tlv.epoch,
            claim.tlv.established
        ),
        (2, Epoch(1), false)
    );
    assert_eq!(sim.nodes[backup].machine.master_epoch(), Some(Epoch(2)));
    assert_eq!(
        sim.nodes[backup].authority(),
        [Authority::Start { epoch: Epoch(2) }]
    );

    let other_node = &sim.nodes[other];
    assert!(other_node.steps_since(last_announce).is_empty());
    let states: Vec<ClockState> = other_node
        .states_since(last_announce)
        .into_iter()
        .map(|(_, state)| state)
        .collect();
    assert_eq!(states[0], ClockState::Holdover);
    assert_eq!(
        other_node.machine.grandmaster().map(|g| g.device),
        Some(device_id(3))
    );
    sim.run_for(2 * SECOND);
    assert_eq!(sim.nodes[other].machine.state(), ClockState::Locked);
    assert!(sim.max_offset_for(other, backup, SECOND) <= BOUND_A);
}

/// CT-ROUTE-07, 05 section 5.2: a transaction gives the locked target
/// priority1 1 and the master 2. The target claims (row 13), the old master
/// follows (row 16) and keeps priority1 2, the target becomes master with
/// `E_s` + 1, and neither clock steps.
#[test]
fn handover() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, false));
    let target = sim.start(&config(2, true, false), stored(128, 0), 10_000_000, 0);
    sim.run_until(6 * SECOND);
    assert_eq!(sim.nodes[target].machine.state(), ClockState::Locked);

    let commit = sim.now;
    let now = Instant::from_nanos(commit);
    let role = |priority1| ClockRole {
        priority1,
        priority2: 128,
    };
    sim.nodes[target]
        .machine
        .set_clock_role(now, role(1))
        .unwrap();
    sim.nodes[master]
        .machine
        .set_clock_role(now, role(2))
        .unwrap();
    sim.drain(target);
    sim.drain(master);
    sim.run_for(4 * SECOND);

    let new_master = &sim.nodes[target];
    assert_eq!(new_master.machine.master_epoch(), Some(Epoch(2)));
    assert_eq!(
        new_master.authority(),
        [Authority::Start { epoch: Epoch(2) }]
    );
    let old = &sim.nodes[master];
    assert_eq!(
        old.authority(),
        [Authority::Start { epoch: Epoch(1) }, Authority::Stop]
    );
    assert_eq!(old.machine.stored().role.priority1, 2);
    assert_eq!(old.machine.state(), ClockState::Locked);
    assert!(old.steps_since(commit).is_empty());
    assert!(new_master.steps_since(commit).is_empty());
}

/// Rows 17 and 18, 02 section 11 "Split, then rejoin": the master with the
/// higher epoch survives and ignores the other (check 8); with equal
/// epochs the BMCA winner survives on a new epoch.
#[test]
fn split_rejoin() {
    // Higher epoch wins, although its device ID is higher.
    let mut sim = Sim::new();
    let low = sim.create_system(&config(1, true, false));
    let high = sim.create_system(&config(2, true, false));
    sim.nodes[low].silent = true;
    sim.nodes[high].silent = true;
    sim.run_until(SECOND);
    sim.nodes[high]
        .machine
        .note_device_epoch(Instant::from_nanos(sim.now), Epoch(5));
    sim.drain(high);
    assert_eq!(sim.nodes[high].machine.master_epoch(), Some(Epoch(6)));
    sim.nodes[low].silent = false;
    sim.nodes[high].silent = false;
    sim.run_for(3 * SECOND);

    assert_eq!(sim.nodes[high].machine.master_epoch(), Some(Epoch(6)));
    assert_eq!(
        sim.nodes[high].authority(),
        [
            Authority::Start { epoch: Epoch(1) },
            Authority::NewEpoch { epoch: Epoch(6) }
        ]
    );
    let stepped_down = &sim.nodes[low];
    assert_eq!(
        stepped_down.authority(),
        [Authority::Start { epoch: Epoch(1) }, Authority::Stop]
    );
    assert_eq!(stepped_down.machine.stored().role.priority1, 128);
    assert_eq!(
        stepped_down.machine.grandmaster().map(|g| g.device),
        Some(device_id(2))
    );

    // Equal epochs: the lower device ID wins BMCA and moves to a new epoch.
    let mut sim = Sim::new();
    let winner = sim.create_system(&config(1, true, false));
    let loser = sim.create_system(&config(2, true, false));
    sim.run_until(3 * SECOND);
    let epoch = sim.nodes[winner].machine.master_epoch().unwrap();
    assert!(epoch > Epoch(1));
    assert!(sim.nodes[loser].machine.master_epoch().is_none());
    assert_eq!(sim.nodes[loser].authority().last(), Some(&Authority::Stop));
    let grandmaster = sim.nodes[loser].machine.grandmaster().unwrap();
    assert_eq!(
        (grandmaster.device, grandmaster.epoch),
        (device_id(1), epoch)
    );
}

/// CT-TIME-04, [TIME-23]: Announce messages from a better clock with no
/// TLV, another system ID, a bad hmac or a stale epoch do not move a locked
/// follower. The master reports the first three for preflight, not the
/// stale epoch (check 8) and not another domain.
#[test]
fn foreign_and_forged_announces_are_ignored() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, false));
    let follower = sim.start(&config(3, true, false), stored(128, 0), 0, 0);
    sim.run_until(5 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);

    let forged = |change: &dyn Fn(&mut Header, &mut TunnelTlv), system_key: &SystemKey| {
        let better = device_id(0);
        let mut header = Header::new(
            MessageType::Announce,
            84,
            tunnel_ptp::PortIdentity {
                clock: better,
                port: 1,
            },
            9,
        );
        let announce = Announce {
            origin_timestamp: PtpTimestamp::new(1_790_000_000, 0).unwrap(),
            current_utc_offset: 37,
            grandmaster: tunnel_ptp::ClockDataSet::tunnel(
                better,
                LatencyClass::Hardware,
                true,
                ClockRole {
                    priority1: 1,
                    priority2: 0,
                },
            ),
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        };
        let mut tlv = TunnelTlv {
            system_id: SYSTEM,
            epoch: Epoch(9),
            established: true,
            control: ControlAddresses {
                a: SocketAddrV4::new(address(Path::A, 0), 5141),
                b: None,
            },
        };
        change(&mut header, &mut tlv);
        seal_announce(&header, &announce, &tlv, system_key).into_bytes()
    };
    let no_tlv = forged(&|_, _| {}, &key())[..64].to_vec();
    let mut no_tlv = no_tlv;
    no_tlv[2..4].copy_from_slice(&64_u16.to_be_bytes());
    let other_system = forged(&|_, tlv| tlv.system_id = SystemId([1; 16]), &key());
    let bad_hmac = forged(&|_, _| {}, &SystemKey::from_bytes([1; 32]));
    let stale_epoch = forged(&|_, tlv| tlv.epoch = Epoch(0), &key());
    let other_domain = forged(&|header, _| header.domain = 85, &key());
    let attacks = [no_tlv, other_system, bad_hmac, stale_epoch, other_domain];

    let from = sim.now;
    for _ in 0..4 {
        for bytes in &attacks {
            sim.inject(follower, 0, bytes.clone());
            sim.inject(master, 0, bytes.clone());
        }
        sim.run_for(250 * MS);
    }
    sim.run_for(SECOND);

    let follower_node = &sim.nodes[follower];
    assert!(follower_node.states_since(from).is_empty());
    assert!(follower_node.steps_since(from).is_empty());
    assert_eq!(
        follower_node.machine.grandmaster().map(|g| g.device),
        Some(device_id(1))
    );
    assert!(sim.nodes[master].authority() == [Authority::Start { epoch: Epoch(1) }]);
    let reported: Vec<AnnounceError> = sim.nodes[master]
        .outputs_since(from)
        .filter_map(|(_, output)| match output {
            Output::ForeignAnnounce(foreign) => Some(foreign.error),
            _ => None,
        })
        .collect();
    let expected = [
        AnnounceError::NoTlv,
        AnnounceError::System,
        AnnounceError::Hmac,
    ];
    assert_eq!(reported, expected.repeat(4));

    // NET-24: a flood of forged sources reaches the control layer at a
    // bounded rate.
    let from = sim.now;
    for _ in 0..500 {
        sim.inject(master, 0, attacks[0].clone());
    }
    sim.run_for(MS);
    let flood = sim.nodes[master]
        .outputs_since(from)
        .filter(|(_, output)| matches!(output, Output::ForeignAnnounce(_)))
        .count();
    assert_eq!(flood, 32);
}

/// [`Profile::Open`]: a slave-only follower on another domain than the
/// master ignores it and sends nothing. On the master's domain it locks,
/// ignoring the Tunnel TLV, and sends only `Delay_Req`, to the PTP group
/// without unicastFlag. It reports the grandmaster identity, but no Tunnel
/// G, and stores nothing.
#[test]
fn open_follower_ignores_other_domains_and_tlvs() {
    let open = |n, domain| ClockConfig {
        profile: Profile::Open { master: None },
        domain,
        ..config(n, false, false)
    };
    let mut sim = Sim::new();
    sim.create_system(&config(1, true, false));
    let other_domain = sim.start(&open(2, 0), stored(255, 0), 0, 0);
    let follower = sim.start(&open(3, 84), stored(255, 0), 0, i128::from(SECOND));
    // The open lock needs 64 good Syncs: 8 s.
    sim.run_until(15 * SECOND);

    let other_domain = &sim.nodes[other_domain];
    assert_eq!(other_domain.machine.state(), ClockState::Listening);
    assert!(
        other_domain
            .log
            .iter()
            .all(|(_, event)| !matches!(event, Event::Sent { .. }))
    );

    let follower = &sim.nodes[follower];
    assert_eq!(follower.machine.state(), ClockState::Locked);
    assert_eq!(follower.machine.grandmaster_identity(), Some(device_id(1)));
    assert_eq!(follower.machine.grandmaster(), None);
    assert!(follower.sent(MessageType::DelayReq).count() > 20);
    for (_, event) in &follower.log {
        match event {
            Event::Sent {
                message_type,
                to,
                bytes,
                ..
            } => {
                assert_eq!(*message_type, MessageType::DelayReq);
                assert_eq!(*to, Target::Multicast);
                let header = Message::decode(bytes).unwrap().header;
                assert!(!header.flags.contains(Flags::UNICAST));
            }
            Event::Output(output) => assert!(!matches!(
                output,
                Output::Store(_) | Output::Authority(_) | Output::Grandmaster(Some(_))
            )),
        }
    }
}

/// An open-profile host-class clock on domain 0 with the default master
/// settings and `priority1`.
fn open_master(n: u8, priority1: u8) -> ClockConfig {
    ClockConfig {
        profile: Profile::Open {
            master: Some(OpenMaster {
                priority1,
                ..OpenMaster::default()
            }),
        },
        domain: 0,
        ..host_config(n, false)
    }
}

/// Returns whether a node gave an output that the open profile never
/// gives: a store, authority or a Tunnel G.
fn has_tunnel_outputs(node: &Node) -> bool {
    node.outputs_since(0).any(|(_, output)| {
        matches!(
            output,
            Output::Store(_) | Output::Authority(_) | Output::Grandmaster(Some(_))
        )
    })
}

/// [`OpenMaster`], local best: two open masters claim after 3 Announce
/// intervals (6 s). The worse one (priority1 251) follows the better one
/// (250), which stays master and serves it and a slave-only follower: both
/// lock. The master sends plain Announce messages (no TLV) with its own
/// data set, two-step Sync and `Follow_Up` to the group, and a multicast
/// `Delay_Resp` without unicastFlag, at the AES67 media profile intervals.
/// There are no epochs, no authority and nothing to store.
#[test]
fn open_master_serves_while_its_data_set_is_best() {
    let mut sim = Sim::new();
    let best = sim.start(&open_master(2, 250), stored(255, 0), 0, 0);
    let worse = sim.start(&open_master(3, 251), stored(255, 0), 30_000_000, 2_000_000);
    let follower_config = ClockConfig {
        profile: Profile::Open { master: None },
        ..open_master(4, 255)
    };
    let follower = sim.start(&follower_config, stored(255, 0), -50_000_000, -3_000_000);
    sim.run_until(6 * SECOND - MS);
    for node in [best, worse, follower] {
        assert_eq!(sim.nodes[node].machine.state(), ClockState::Listening);
    }
    sim.run_until(60 * SECOND);

    let master = &sim.nodes[best];
    assert_eq!(master.machine.state(), ClockState::Master);
    assert_eq!(master.machine.master_epoch(), None);
    assert!(master.steps_since(0).is_empty());
    let announces: Vec<_> = master.sent(MessageType::Announce).collect();
    // One each 2 s from 6 s.
    assert!((26..=28).contains(&announces.len()), "{}", announces.len());
    for (_, _, to, bytes) in announces {
        assert_eq!(to, Target::Multicast);
        assert_eq!(bytes.len(), tunnel_ptp::ANNOUNCE_LEN);
        let message = Message::decode(bytes).unwrap();
        assert_eq!(message.header.log_message_interval, 1);
        let Body::Announce(announce) = message.body else {
            panic!("not an Announce");
        };
        assert_eq!(announce.grandmaster, master.machine.own_data_set());
        assert_eq!(announce.grandmaster.priority1, 250);
        assert_eq!(announce.grandmaster.quality.clock_class, 248);
    }
    for message_type in [
        MessageType::Sync,
        MessageType::FollowUp,
        MessageType::DelayResp,
    ] {
        let mut sent = master.sent(message_type).peekable();
        assert!(sent.peek().is_some(), "{message_type:?}");
        for (_, _, to, bytes) in sent {
            assert_eq!(to, Target::Multicast);
            let header = Message::decode(bytes).unwrap().header;
            assert_eq!(header.log_message_interval, -3);
            assert!(!header.flags.contains(Flags::UNICAST));
            assert_eq!(
                header.flags.contains(Flags::TWO_STEP),
                message_type == MessageType::Sync
            );
        }
    }
    for node in [worse, follower] {
        assert_eq!(sim.nodes[node].machine.state(), ClockState::Locked);
        assert_eq!(
            sim.nodes[node].machine.grandmaster_identity(),
            Some(device_id(2))
        );
        assert!(sim.nodes[node].sent(MessageType::Announce).count() <= 2);
        let largest = sim.max_offset_for(node, best, 4 * SECOND);
        assert!(largest <= HOST_BOUND_A, "offset {largest} ns");
    }
    assert!(sim.nodes.iter().all(|node| !has_tunnel_outputs(node)));
}

/// [`OpenMaster`], handover: a lone open master (priority1 250) gives up
/// the master role to a better one (priority1 100) when it qualifies (2
/// Announce messages), and follows it. When the better master goes
/// silent, the first master holds over when Sync stops. The better
/// master's record ends 3 Announce intervals (6 s) after its last
/// Announce, and the first master is master again at once, on its own
/// time base: it does not step.
#[test]
fn open_master_hands_over_to_a_better_master_and_takes_back() {
    let mut sim = Sim::new();
    let first = sim.start(&open_master(3, 250), stored(255, 0), 20_000_000, 0);
    sim.run_until(10 * SECOND);
    assert_eq!(sim.nodes[first].machine.state(), ClockState::Master);

    let better = sim.start(&open_master(2, 100), stored(255, 0), 0, 1_000_000);
    sim.run_until(40 * SECOND);
    assert_eq!(sim.nodes[better].machine.state(), ClockState::Master);
    let states = sim.nodes[first].states_since(10 * SECOND);
    let (followed_at, _) = states[0];
    assert_eq!(states[0].1, ClockState::Acquiring);
    // The better master claims at 16 s: its second Announce is at 18 s.
    assert!(
        (18 * SECOND..18 * SECOND + 10 * MS).contains(&followed_at),
        "{followed_at}"
    );
    assert_eq!(sim.nodes[first].machine.state(), ClockState::Locked);
    let worst = sim.max_offset_for(first, better, 2 * SECOND);
    assert!(worst <= HOST_BOUND_A, "offset {worst} ns");

    sim.nodes[better].silent = true;
    let silent_at = sim.now;
    let (last_announce, ..) = sim.nodes[better]
        .sent(MessageType::Announce)
        .last()
        .unwrap();
    let steps = sim.nodes[first].steps_since(0).len();
    sim.run_for(10 * SECOND);
    let first_node = &sim.nodes[first];
    let back = first_node.states_since(silent_at);
    let [(_, ClockState::Holdover), (master_at, ClockState::Master)] = back[..] else {
        panic!("{back:?}");
    };
    let timeout = last_announce + PATH_DELAY + 6 * SECOND;
    assert!(
        (timeout..timeout + MS).contains(&master_at),
        "master at {master_at}, timeout {timeout}"
    );
    assert_eq!(first_node.steps_since(0).len(), steps);
    assert!(
        first_node
            .sent(MessageType::Announce)
            .any(|(at, ..)| at == master_at)
    );
    assert!(sim.nodes.iter().all(|node| !has_tunnel_outputs(node)));
}

/// CT-AB-05, [AB-17] to [AB-20]: an A/B follower takes time from path A,
/// sends `Delay_Req` on both paths, moves to path B when path A loses PTP,
/// does not move back, and enters holdover only while both paths are lost.
/// No change steps the clock.
#[test]
fn two_paths() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, true));
    let follower = sim.start(&config(2, false, true), stored(255, 0), 40_000_000, 0);
    sim.run_until(6 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Locked);
    assert_eq!(sim.nodes[follower].machine.parent_path(), Some(Path::A));
    let locked_at = sim.now;

    let master_announce = sim.nodes[master].announces().last().unwrap().1;
    assert_eq!(master_announce.tlv.control.count(), 2);
    for path in [Path::A, Path::B] {
        let delay_reqs = sim.nodes[follower]
            .sent(MessageType::DelayReq)
            .filter(|(_, sent_path, to, _)| {
                *sent_path == path && *to == Target::Unicast(address(path, 1))
            })
            .count();
        assert!(delay_reqs > 10, "{delay_reqs} Delay_Req on {path:?}");
    }

    sim.blocked[0] = true;
    let blocked_at = sim.now;
    sim.run_for(500 * MS);
    assert_eq!(sim.nodes[follower].machine.parent_path(), Some(Path::B));
    sim.blocked[0] = false;
    let worst = sim.max_offset_for(follower, master, 2 * SECOND);
    assert!(worst <= BOUND_A, "offset {worst} ns after the port change");
    assert_eq!(sim.nodes[follower].machine.parent_path(), Some(Path::B));
    assert!(sim.nodes[follower].states_since(blocked_at).is_empty());

    sim.blocked = [true, true];
    let lost_at = sim.now;
    sim.run_for(2 * SECOND);
    assert_eq!(sim.nodes[follower].machine.state(), ClockState::Holdover);
    sim.blocked = [false, false];
    sim.run_for(3 * SECOND);
    let follower_node = &sim.nodes[follower];
    assert_eq!(follower_node.machine.state(), ClockState::Locked);
    let states: Vec<ClockState> = follower_node
        .states_since(lost_at)
        .into_iter()
        .map(|(_, state)| state)
        .collect();
    assert_eq!(
        states,
        [
            ClockState::Holdover,
            ClockState::Acquiring,
            ClockState::Locked
        ]
    );
    assert!(follower_node.steps_since(locked_at).is_empty());
}

/// 02 section 11 "Master link loss", [TIME-26] and CT-TIME-05 (a): the
/// master's links go down, the backup takes over, and at link-up the old
/// master listens, drops priority1 1 to 128 before BMCA uses the new
/// master's Announce, and follows. It sends no Announce after link-up.
#[test]
fn master_link_loss() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, false));
    let backup = sim.start(&config(2, true, false), stored(2, 0), 0, 0);
    sim.run_until(5 * SECOND);
    assert_eq!(sim.nodes[backup].machine.state(), ClockState::Locked);

    let down = Instant::from_nanos(sim.now);
    sim.nodes[master].machine.set_link(down, Path::A, false);
    sim.drain(master);
    sim.run_for(3 * SECOND);
    assert_eq!(sim.nodes[backup].machine.master_epoch(), Some(Epoch(2)));
    assert_eq!(sim.nodes[master].machine.state(), ClockState::Master);

    let up = sim.now;
    sim.nodes[master]
        .machine
        .set_link(Instant::from_nanos(up), Path::A, true);
    sim.drain(master);
    sim.run_for(4 * SECOND);

    let old = &sim.nodes[master];
    assert_eq!(
        old.authority(),
        [Authority::Start { epoch: Epoch(1) }, Authority::Stop]
    );
    assert_eq!(old.machine.stored().role.priority1, 128);
    assert_eq!(old.machine.state(), ClockState::Locked);
    assert_eq!(
        old.machine.grandmaster().map(|g| g.device),
        Some(device_id(2))
    );
    assert!(old.sent(MessageType::Announce).all(|(at, ..)| at < up));
    assert!(old.steps_since(up).is_empty());
    assert_eq!(
        sim.nodes[backup].authority(),
        [Authority::Start { epoch: Epoch(2) }]
    );
}

/// 02 section 7.4 rows 4a and 4b, [TIME-26]: a master whose only link
/// goes down and up while no other master exists (the peer of a
/// point-to-point link restarts) keeps its authority and its epoch. It
/// sends no Announce for `T_listen` after link-up, then announces again.
#[test]
fn lone_master_keeps_authority_over_a_link_flap() {
    let mut sim = Sim::new();
    let master = sim.create_system(&config(1, true, false));
    sim.run_until(2 * SECOND);

    let down = Instant::from_nanos(sim.now);
    sim.nodes[master].machine.set_link(down, Path::A, false);
    sim.drain(master);
    sim.run_for(3 * SECOND);
    let up = sim.now;
    sim.nodes[master]
        .machine
        .set_link(Instant::from_nanos(up), Path::A, true);
    sim.drain(master);
    sim.run_for(3 * SECOND);

    let node = &sim.nodes[master];
    assert_eq!(node.authority(), [Authority::Start { epoch: Epoch(1) }]);
    assert_eq!(node.machine.state(), ClockState::Master);
    assert_eq!(node.machine.master_epoch(), Some(Epoch(1)));
    let after: Vec<u64> = node
        .sent(MessageType::Announce)
        .map(|(at, ..)| at)
        .filter(|at| *at >= up)
        .collect();
    assert!(!after.is_empty());
    assert!(after.iter().all(|at| *at >= up + SECOND));
}

/// [TIME-51]: a claimer whose only link goes down before `T_settle` expires
/// takes no epoch and no authority, and listens again at link-up (row 4).
#[test]
fn no_master_role_while_links_are_down() {
    let mut sim = Sim::new();
    let node = sim.start(&config(1, true, false), stored(128, 4), 0, 0);
    sim.run_until(SECOND + 500 * MS);
    assert_eq!(sim.nodes[node].machine.state(), ClockState::Claiming);

    let down = Instant::from_nanos(sim.now);
    sim.nodes[node].machine.set_link(down, Path::A, false);
    sim.drain(node);
    sim.run_for(2 * SECOND);
    let claimer = &sim.nodes[node];
    assert_eq!(claimer.machine.state(), ClockState::Claiming);
    assert_eq!(claimer.machine.stored().epoch, Epoch(4));
    assert!(claimer.authority().is_empty());

    let up = sim.now;
    sim.nodes[node]
        .machine
        .set_link(Instant::from_nanos(up), Path::A, true);
    sim.drain(node);
    assert_eq!(sim.nodes[node].machine.state(), ClockState::Listening);
}

/// [TIME-19]: at boot a stored priority1 of 1 becomes 128 and is stored,
/// and a device that is not master-capable uses 255.
#[test]
fn boot_rule() {
    let mut machine =
        ClockMachine::start(config(1, true, false), stored(1, 7), Instant::from_nanos(0));
    assert_eq!(machine.poll_output(), Some(Output::Store(stored(128, 7))));
    assert_eq!(machine.poll_output(), None);
    assert_eq!(machine.state(), ClockState::Listening);
    assert!(!machine.time_valid());

    let mut backup =
        ClockMachine::start(config(1, true, false), stored(2, 7), Instant::from_nanos(0));
    assert_eq!(backup.poll_output(), None);

    let mut slave_only = ClockMachine::start(
        config(1, false, false),
        stored(128, 7),
        Instant::from_nanos(0),
    );
    assert_eq!(
        slave_only.poll_output(),
        Some(Output::Store(stored(255, 7)))
    );
    assert!(
        ClockMachine::create_system(config(1, false, false), 128, Instant::from_nanos(0)).is_err()
    );
}
