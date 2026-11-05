//! Real Receiver/TxFlow fixtures for the bounded two-layout RTL proof.
//! Usage: `tunnel-fpga-layout-oracle NEW_OUTPUT_DIRECTORY`.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use tunnel_media::{
    Arrival, InternalTime, MediaHeader, PayloadShape, Receiver, Sample, TxFlow, pack,
};
use tunnel_types::{
    ChannelRef, Destination, DeviceId, EndpointId, FlowId, FlowRx, FlowTx, Generation, MediaTime,
    PacketTime, Path, PtpTimestamp, RxMap, SampleRate,
};

const FLOW: u32 = 42;
const BASE: u64 = 96;
const COMMIT: u64 = 120;
const RATE: SampleRate = SampleRate::Hz96000;

fn id() -> FlowId {
    FlowId::new(FLOW).unwrap()
}
fn channel(channel: u16) -> ChannelRef {
    ChannelRef {
        endpoint: EndpointId([1; 16]),
        channel,
    }
}
fn instant(time: u64) -> u128 {
    MediaTime(time).instant(RATE).unwrap().as_nanos()
}
fn ptp(ns: u128) -> PtpTimestamp {
    PtpTimestamp::from_nanos(ns).unwrap()
}
fn receiver() -> Receiver {
    Receiver::new(RATE, InternalTime::Hardware(Duration::ZERO), 48)
}
fn rx_layout(generation: u16, latency: u32, sinks: [u16; 2]) -> FlowRx {
    FlowRx {
        id: id(),
        generation: Generation(generation),
        packet_time: PacketTime::N3,
        channel_count: 2,
        map: sinks
            .into_iter()
            .enumerate()
            .map(|(position, sink)| RxMap {
                position: u16::try_from(position).unwrap(),
                sink: channel(sink),
            })
            .collect(),
        declared_latency: latency,
        sender: DeviceId([2; 8]),
        group_a: None,
        group_b: None,
        protect: None,
    }
}
fn tx_layout(generation: u16, sources: [u16; 2]) -> FlowTx {
    FlowTx {
        id: id(),
        generation: Generation(generation),
        packet_time: PacketTime::N3,
        channels: sources.into_iter().map(channel).collect(),
        destinations: vec![Destination {
            a: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5140),
            b: None,
        }],
        ab: false,
        protected: false,
    }
}
fn packet(time: u64, generation: u16) -> Vec<u8> {
    let samples: Vec<Sample> = (time..time + 3)
        .flat_map(|t| {
            (0..2).map(move |c| {
                let t = i32::try_from(t).unwrap();
                Sample::new(if c == 0 {
                    100_000 + 17 * t
                } else {
                    -200_000 - 19 * t
                })
                .unwrap()
            })
        })
        .collect();
    let shape = PayloadShape::new(PacketTime::N3, 2).unwrap();
    let mut bytes = MediaHeader {
        flow: id(),
        generation: Generation(generation),
        timestamp: MediaTime(time),
        path: Path::A,
    }
    .encode()
    .to_vec();
    bytes.resize(shape.datagram_len(), 0);
    pack(shape, &samples, &mut bytes[16..]).unwrap();
    bytes
}

struct Oracle {
    rx: Receiver,
    presence: Receiver,
    tx: Option<TxFlow>,
    script: String,
    now: u128,
    valid: bool,
    gated: u64,
    pending_tx: Vec<Vec<u8>>,
    counts: BTreeMap<&'static str, usize>,
    scenarios: Vec<&'static str>,
    dispositions: BTreeMap<String, usize>,
    history: Vec<serde_json::Value>,
}
impl Oracle {
    fn new() -> Self {
        Self {
            rx: receiver(),
            presence: receiver(),
            tx: None,
            script: String::new(),
            now: 0,
            valid: true,
            gated: 0,
            pending_tx: Vec::new(),
            counts: BTreeMap::new(),
            scenarios: Vec::new(),
            dispositions: BTreeMap::new(),
            history: Vec::new(),
        }
    }
    fn count(&mut self, key: &'static str, amount: usize) {
        *self.counts.entry(key).or_default() += amount;
    }
    fn reset(&mut self, name: &'static str) {
        self.rx = receiver();
        self.presence = receiver();
        self.tx = None;
        self.now = 0;
        self.valid = true;
        self.gated = 0;
        self.pending_tx.clear();
        self.scenarios.push(name);
        writeln!(self.script, "RESET {name}").unwrap();
        self.count("scenarios", 1);
    }
    fn time(&mut self, ns: u128, valid: bool) {
        self.now = ns;
        self.valid = valid;
        if valid {
            self.rx.advance(ptp(ns));
            self.presence.advance(ptp(ns));
        }
        writeln!(self.script, "TIME {ns} {}", u8::from(valid)).unwrap();
        self.count("time_events", 1);
    }
    fn configure(&mut self, generation: u16, at: u64, latency: u32, sinks: [u16; 2]) {
        let rx = rx_layout(generation, latency, sinks);
        self.rx.commit(&rx, MediaTime(at)).unwrap();
        self.presence.commit(&rx, MediaTime(at)).unwrap();
        let tx = tx_layout(generation, sinks);
        if let Some(current) = &mut self.tx {
            current.commit(&tx, MediaTime(at)).unwrap();
        } else {
            self.tx = Some(TxFlow::new(&tx, MediaTime(at)).unwrap());
        }
        writeln!(
            self.script,
            "CFG {FLOW} {generation} {at} {latency} {} {} 2 3 96000 1",
            sinks[0], sinks[1]
        )
        .unwrap();
        self.count("configs", 1);
        self.history.push(
            json!({"scenario":self.scenarios.last(),"activation":at,"generation":generation,
            "latency":latency,"wire_position_to_sink":sinks,"presentation_start":at + 16}),
        );
    }
    fn pair(&mut self) {
        self.configure(7, BASE, 16, [0, 1]);
        self.configure(8, COMMIT, 8, [1, 0]);
    }
    fn refuse(&mut self, args: &str) {
        writeln!(self.script, "CFG {args} 0").unwrap();
        self.count("refused_configs", 1);
    }
    fn receive(&mut self, bytes: &[u8], at: u128, good: bool) {
        self.time(at, self.valid);
        let disposition = if good && self.valid {
            let arrival = Arrival {
                time: ptp(at),
                interface: Path::A,
                dscp: None,
            };
            let result = self.rx.receive(bytes, &arrival);
            let mut marker = bytes.to_vec();
            for sample in marker.get_mut(16..).unwrap_or_default().chunks_exact_mut(3) {
                sample.copy_from_slice(&[0, 0, 1]);
            }
            assert_eq!(self.presence.receive(&marker, &arrival), result);
            // Processing an arrival precedes its equal-time loss decision.
            self.rx.advance(ptp(at));
            self.presence.advance(ptp(at));
            format!("{result:?}")
        } else {
            self.gated += 1;
            "GatedInvalid".to_owned()
        };
        *self.dispositions.entry(disposition).or_default() += 1;
        writeln!(
            self.script,
            "RX {at} {} {}",
            u8::from(good),
            if bytes.is_empty() {
                "-".to_owned()
            } else {
                hex::encode(bytes)
            }
        )
        .unwrap();
        self.count("rx_packets", 1);
        self.count("rx_bytes", bytes.len());
    }
    fn capture(&mut self, time: u64, hold: bool) -> [Sample; 2] {
        if self.valid && self.now < instant(time) {
            self.time(instant(time), true);
        }
        let mut samples = [Sample::ZERO; 2];
        let mut markers = [Sample::ZERO; 2];
        if self.valid {
            self.rx.present(MediaTime(time), |sink, sample| {
                samples[usize::from(sink.channel)] = sample;
            });
            self.presence.present(MediaTime(time), |sink, sample| {
                markers[usize::from(sink.channel)] = sample;
            });
        }
        writeln!(
            self.script,
            "{} {time} {} {} {} {}",
            if hold { "HOLD" } else { "PRESENT" },
            samples[0].get(),
            u8::from(markers[0] == Sample::ZERO),
            samples[1].get(),
            u8::from(markers[1] == Sample::ZERO)
        )
        .unwrap();
        self.count(
            if hold {
                "held_frames"
            } else {
                "capture_frames"
            },
            1,
        );
        samples
    }
    fn source(&mut self, time: u64, samples: [Sample; 2]) {
        self.tx.as_mut().unwrap().send(
            MediaTime(time),
            1,
            false,
            |source, _| samples[usize::from(source.channel)],
            |packet| self.pending_tx.push(packet.datagram.to_vec()),
        );
        writeln!(
            self.script,
            "SOURCE {time} {} {}",
            samples[0].get(),
            samples[1].get()
        )
        .unwrap();
        self.count("source_frames", 1);
    }
    fn check_tx(&mut self) {
        for packet in std::mem::take(&mut self.pending_tx) {
            writeln!(self.script, "DATAGRAM {}", hex::encode(&packet)).unwrap();
            self.count("tx_packets", 1);
            self.count("tx_bytes", packet.len());
        }
    }
    fn step(&mut self) {
        self.rx.clock_step();
        self.presence.clock_step();
        self.tx.as_mut().unwrap().restart();
        self.count("cancelled_tx_packets", self.pending_tx.len());
        self.pending_tx.clear();
        writeln!(self.script, "STEP").unwrap();
        self.count("clock_steps", 1);
    }
    fn status(&mut self) {
        let d = self.rx.counters();
        let f = self.rx.flow(id()).unwrap().counters();
        writeln!(
            self.script,
            "STATUS {} {} {} {} {} {} {} {} 0",
            f.received,
            f.duplicate,
            f.late,
            f.lost,
            d.invalid + self.gated,
            d.unknown_flow,
            d.wrong_generation,
            d.path_mismatch
        )
        .unwrap();
        self.count("status_snapshots", 1);
    }
    fn old(&mut self, retired: bool, lost: u32) {
        writeln!(self.script, "OLD {} {lost}", u8::from(retired)).unwrap();
        self.count("old_segment_snapshots", 1);
    }
    fn end(&mut self) {
        self.check_tx();
        self.status();
        writeln!(self.script, "END").unwrap();
    }
}

fn layout_and_loss(o: &mut Oracle) {
    o.reset("layout-swap-latency-decrease-and-presentation-time-loopback");
    o.pair();
    for time in (BASE..117).step_by(3) {
        o.receive(&packet(time, 7), instant(time), true);
    }
    o.receive(&packet(117, 7), instant(117), true);
    o.receive(&packet(120, 8), instant(117), true); // future layout before T
    // Interleave arrivals and presentations on the real timeline. RX buffering
    // has a finite retention span; historic reads after overwrite are not tests.
    for p in 117..=143 {
        if (120..=132).contains(&p) && p % 3 == 0 {
            o.receive(&packet(p + 3, 8), instant(p), true);
        }
        if p == 132 {
            let mut wrong = packet(135, 7);
            wrong.pop();
            o.receive(&wrong, instant(132), true);
        }
        if p == 133 {
            o.receive(&packet(117, 7), instant(133), true);
            o.receive(&packet(117, 7), instant(133) + 1, true);
            let mut wrong = packet(117, 8);
            wrong.pop();
            o.receive(&wrong, instant(133) + 1, true);
            o.old(false, 0);
            o.status();
        }
        // Capture ownership remains old through p=T+15. TX uses p, NOT p-L.
        let samples = o.capture(p, false);
        o.source(p, samples);
        o.check_tx();
    }
    o.time(instant(149), true);
    o.old(false, 0);
    o.status();
    o.time(instant(149) + 1, true);
    o.old(true, 0);
    o.status();
    let mut old = packet(117, 8);
    old.pop();
    o.receive(&old, instant(150), true);
    o.end();

    o.reset("ordered-loss-cursor-handoff-and-end-equality");
    o.pair();
    o.receive(&packet(96, 7), instant(96), true);
    // No new packet at T. The cursor must still count its missing slot.
    o.receive(&packet(123, 8), instant(120), true);
    o.time(instant(136) + 1, true);
    o.old(false, 2);
    o.status();
    o.time(instant(149), true);
    o.old(false, 6);
    o.status();
    o.time(instant(149) + 1, true);
    o.old(true, 7);
    o.status();
    o.time(instant(170), true);
    o.old(true, 7);
    o.status();
    o.receive(&packet(117, 7), instant(170), true);
    o.end();

    o.reset("future-packet-first-does-not-start-old-losses");
    o.pair();
    o.receive(&packet(120, 8), instant(117), true);
    o.receive(&packet(117, 7), instant(117) + 1, true);
    o.capture(133, false);
    o.status();
    o.time(instant(136), true);
    o.old(true, 0);
    o.capture(136, false);
    o.status();
    o.time(instant(200), true);
    o.old(true, 0);
    o.end();
}

fn step_and_capacity(o: &mut Oracle) {
    o.reset("clock-step-flushes-held-capture-partial-rx-and-queued-tx");
    o.pair();
    o.receive(&packet(96, 7), instant(96), true);
    o.receive(&packet(114, 7), instant(114), true);
    o.receive(&packet(120, 8), instant(117), true);
    o.capture(130, true);
    writeln!(o.script, "PREFIX {}", hex::encode(&packet(117, 7)[..10])).unwrap();
    o.count("rx_prefix_bytes", 10);
    writeln!(o.script, "TX_HOLD 1").unwrap();
    for p in 126..129 {
        o.source(
            p,
            [
                Sample::new(3000 + i32::try_from(p).unwrap()).unwrap(),
                Sample::new(-4000).unwrap(),
            ],
        );
    }
    writeln!(o.script, "PARTIAL 129 12345").unwrap();
    o.count("partial_source_samples", 1);
    o.status();
    o.step();
    o.status();
    writeln!(o.script, "TX_HOLD 0").unwrap();
    o.time(instant(118), true);
    o.receive(&packet(120, 8), instant(118), true);
    o.capture(132, false); // old retained map, flushed old samples -> zero
    o.receive(&packet(126, 8), instant(123), true);
    o.capture(136, false);
    for p in 138..141 {
        let s = o.capture(p, false);
        o.source(p, s);
    }
    o.end();

    o.reset("capacity-shape-map-and-commit-refusals");
    for args in [
        "42 7 96 16 0 1 3 3 96000",
        "42 7 96 16 0 1 2 6 96000",
        "42 7 96 16 0 1 2 3 48000",
        "42 7 96 16 0 0 2 3 96000",
        "0 7 96 16 0 1 2 3 96000",
        "42 7 97 16 0 1 2 3 96000",
        "42 7 96 8 0 1 2 3 96000",
    ] {
        o.refuse(args);
    }
    o.configure(7, BASE, 16, [0, 1]);
    for args in [
        "43 8 120 8 1 0 2 3 96000",
        "42 7 120 8 1 0 2 3 96000",
        "42 8 96 8 1 0 2 3 96000",
        "42 8 120 12 1 0 2 3 96000",
    ] {
        o.refuse(args);
    }
    o.configure(8, COMMIT, 8, [1, 0]);
    o.refuse("42 9 144 8 0 1 2 3 96000");
    o.time(instant(160), true);
    o.refuse("42 9 192 8 0 1 2 3 96000");
    o.old(true, 0);
    o.receive(&packet(162, 8), instant(160), true);
    o.capture(170, false);
    o.end();
}

fn admission_and_validity(o: &mut Oracle) {
    o.reset("per-layout-deadline-equality-and-one-nanosecond-late");
    o.pair();
    o.receive(&packet(96, 7), instant(112), true);
    o.receive(&packet(99, 7), instant(115) + 1, true);
    o.receive(&packet(120, 8), instant(128), true);
    o.receive(&packet(123, 8), instant(131) + 1, true);
    o.status();
    o.time(instant(149) + 1, true);
    o.status();
    o.end();

    o.reset("configuration-refuses-inflight-capture-and-ingress");
    o.configure(7, BASE, 16, [0, 1]);
    o.receive(&packet(96, 7), instant(96), true);
    o.capture(112, true);
    o.refuse("42 8 120 8 1 0 2 3 96000");
    o.step();
    writeln!(o.script, "PREFIX {}", hex::encode(&packet(99, 7)[..6])).unwrap();
    o.count("rx_prefix_bytes", 6);
    o.refuse("42 8 120 8 1 0 2 3 96000");
    o.step();
    o.configure(8, COMMIT, 8, [1, 0]);
    o.receive(&packet(120, 8), instant(117), true);
    o.capture(128, false);
    o.status();
    o.end();

    o.reset("late-second-commit-refused-without-changing-layout");
    o.configure(7, BASE, 16, [0, 1]);
    o.time(instant(121), true);
    o.refuse("42 8 120 8 1 0 2 3 96000");
    o.configure(8, 144, 8, [1, 0]);
    o.receive(&packet(144, 8), instant(141), true);
    o.receive(&packet(150, 8), instant(147), true);
    o.capture(160, false);
    o.end();

    o.reset("empty-invalid-frame-and-time-valid-gates");
    o.pair();
    o.receive(&[], instant(96), true);
    o.receive(&packet(96, 7), instant(96), false);
    o.receive(&packet(96, 7), instant(96), true);
    o.capture(112, true);
    o.time(instant(112), false);
    o.receive(&packet(120, 8), instant(117), true);
    o.status();
    o.step();
    o.capture(113, false);
    o.status();
    o.time(instant(118), true);
    o.receive(&packet(120, 8), instant(118), true);
    o.capture(128, false);
    o.end();
}

fn retirement_and_tx_commit(o: &mut Oracle) {
    o.reset("invalid-time-cannot-retire-old-map-before-clock-step");
    o.pair();
    o.time(instant(136), false);
    o.old(false, 0);
    o.step();
    o.time(instant(117), true);
    o.receive(&packet(117, 7), instant(117), true);
    o.status();
    o.capture(133, false);
    o.time(instant(149), true);
    o.old(false, 0);
    o.time(instant(149) + 1, true);
    o.old(true, 0);
    o.end();

    o.reset("commit-at-deadline-defers-generation-and-map-together");
    o.configure(7, BASE, 16, [0, 1]);
    o.time(instant(120), true);
    source_pattern(o, 120);
    // Drain wrapper staging. The immutable packetizer is still collecting.
    o.time(instant(120), true);
    o.configure(8, COMMIT, 8, [1, 0]);
    // RX still selects the requested activation, not the deferred TX boundary.
    o.receive(&packet(120, 8), instant(120), true);
    writeln!(o.script, "TX_HOLD 1").unwrap();
    for time in 121..126 {
        o.time(instant(time), true);
        source_pattern(o, time);
    }
    // Both banks are held: old packet 120 and new packet 123 must stay intact.
    o.time(instant(125), true);
    o.status();
    writeln!(o.script, "TX_HOLD 0").unwrap();
    o.check_tx();
    o.end();

    o.reset("strict-future-commit-defers-past-started-future-packet");
    o.configure(7, BASE, 16, [0, 1]);
    o.time(instant(117), true);
    source_pattern(o, 129);
    source_pattern(o, 130);
    o.time(instant(117), true);
    o.configure(8, COMMIT, 8, [1, 0]);
    o.receive(&packet(120, 8), instant(117), true);
    for time in 131..135 {
        source_pattern(o, time);
    }
    o.end();

    o.reset("completed-held-future-packet-also-defers-commit");
    o.configure(7, BASE, 16, [0, 1]);
    o.time(instant(117), true);
    writeln!(o.script, "TX_HOLD 1").unwrap();
    for time in 129..132 {
        source_pattern(o, time);
    }
    o.time(instant(117), true);
    o.configure(8, COMMIT, 8, [1, 0]);
    o.status();
    o.step();
    o.status();
    writeln!(o.script, "TX_HOLD 0").unwrap();
    // A completed packet still advanced TxFlow's cursor to 132. Restart
    // cannot move the committed layout back to its originally requested T.
    for time in 129..135 {
        source_pattern(o, time);
        o.check_tx();
    }
    o.end();

    o.reset("deferred-tx-boundary-survives-clock-step-with-held-bank");
    o.configure(7, BASE, 16, [0, 1]);
    o.time(instant(120), true);
    source_pattern(o, 120);
    o.time(instant(120), true);
    o.configure(8, COMMIT, 8, [1, 0]);
    writeln!(o.script, "TX_HOLD 1").unwrap();
    source_pattern(o, 121);
    source_pattern(o, 122);
    o.time(instant(120), true);
    o.status();
    o.step();
    o.status();
    writeln!(o.script, "TX_HOLD 0").unwrap();
    // Restart drops the held packet, but does not undo the committed boundary.
    for time in 120..126 {
        source_pattern(o, time);
        o.check_tx();
    }
    o.end();
}

fn source_pattern(o: &mut Oracle, time: u64) {
    let time32 = i32::try_from(time).unwrap();
    o.source(
        time,
        [
            Sample::new(1000 + time32).unwrap(),
            Sample::new(-2000 - time32).unwrap(),
        ],
    );
}

fn main() -> Result<(), Box<dyn Error>> {
    let directory = PathBuf::from(std::env::args().nth(1).ok_or("output directory required")?);
    fs::create_dir_all(&directory)?;
    let mut oracle = Oracle::new();
    layout_and_loss(&mut oracle);
    step_and_capacity(&mut oracle);
    admission_and_validity(&mut oracle);
    retirement_and_tx_commit(&mut oracle);
    fs::write(directory.join("trace.txt"), &oracle.script)?;
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version":1,"oracle":"real Receiver::commit/receive/advance/present and TxFlow::commit/send/restart",
            "scenarios":oracle.scenarios,"counts":oracle.counts,"dispositions":oracle.dispositions,"map_history":oracle.history,
            "limits":{"flows":1,"layouts":2,"channels":2,"packet_samples":3,"rate_hz":96000,"latencies":[16,8],
                "channel_maps":"two-channel permutations; common local sinks; no cross-flow reassignment"},
            "scope":"bounded runtime selection; injected timeline; no generic runtime shape table or board integration"
        }))?,
    )?;
    println!(
        "PASS real Rust layout oracle: scenarios={} counts={:?}",
        oracle.scenarios.len(),
        oracle.counts
    );
    Ok(())
}
