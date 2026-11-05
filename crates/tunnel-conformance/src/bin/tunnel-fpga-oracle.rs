//! Differential fixtures for `fpga/sim/run.py`, derived from the real media core.
//!
//! Usage: `tunnel-fpga-oracle OUTPUT_DIRECTORY [C [N L RATE D HOST]]`.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tunnel_media::{
    Arrival, Disposition, InternalTime, MediaHeader, MergeArrival, MergeInput, PayloadShape,
    Receiver, Sample, TxFlow, ab_merge, pack, pack_test_pattern, test_pattern, unpack,
};
use tunnel_types::{
    ChannelRef, Destination, DeviceId, EndpointId, FlowId, FlowRx, FlowTx, Generation, MediaTime,
    PacketTime, Path, PtpTimestamp, RxMap, SampleRate,
};

const RATE: SampleRate = SampleRate::Hz96000;
const N: PacketTime = PacketTime::N3;
const L: u32 = 16;
const BASE: u64 = 96_000;
const FLOW: u32 = 42;
const GENERATION: u16 = 7;

#[derive(Clone, Copy)]
struct Profile {
    channels: u16,
    n: PacketTime,
    latency: u32,
    rate: SampleRate,
    delay_ns: u64,
    host: bool,
}

impl Profile {
    fn internal(self) -> InternalTime {
        if self.host {
            InternalTime::Host { cycle: self.n }
        } else {
            InternalTime::Hardware(Duration::from_nanos(self.delay_ns))
        }
    }

    fn receiver(self) -> Receiver {
        Receiver::new(
            self.rate,
            self.internal(),
            (self.latency + 2 * u32::from(self.n.samples())).max(48),
        )
    }

    fn instant(self, time: u64) -> u128 {
        MediaTime(time).instant(self.rate).unwrap().as_nanos()
    }

    fn deadline(self, time: u64) -> u128 {
        self.internal()
            .deadline(MediaTime(time), self.latency, self.rate)
            .unwrap()
            .as_nanos()
    }

    fn pattern(self, timestamp: u64, offset: u16) -> Vec<Sample> {
        (0..u64::from(self.n.samples()))
            .flat_map(|s| {
                (0..self.channels)
                    .map(move |c| test_pattern(c.wrapping_add(offset), MediaTime(timestamp + s)))
            })
            .collect()
    }

    fn packet(
        self,
        flow: u32,
        generation: u16,
        path: Path,
        timestamp: u64,
        samples: &[Sample],
    ) -> Vec<u8> {
        let shape = PayloadShape::new(self.n, self.channels).unwrap();
        let mut datagram = MediaHeader {
            path,
            generation: Generation(generation),
            flow: FlowId::new(flow).unwrap(),
            timestamp: MediaTime(timestamp),
        }
        .encode()
        .to_vec();
        datagram.resize(shape.datagram_len(), 0);
        pack(shape, samples, &mut datagram[16..]).unwrap();
        datagram
    }

    fn legacy(self) -> bool {
        self.n == N && self.latency == L && self.rate == RATE && self.delay_ns == 0 && !self.host
    }
}

#[derive(Deserialize)]
struct VectorFile {
    vectors: Vec<Vector>,
}

#[derive(Deserialize)]
struct Vector {
    name: String,
    op: String,
    inputs: Value,
    expected: Value,
}

fn integer<T: TryFrom<u64>>(value: &Value, key: &str) -> T {
    value[key]
        .as_u64()
        .and_then(|number| T::try_from(number).ok())
        .unwrap_or_else(|| panic!("invalid vector integer {key}: {value}"))
}

fn bytes(value: &Value, key: &str) -> Vec<u8> {
    hex::decode(value[key].as_str().expect("vector hex string")).expect("valid vector hex")
}

fn path(value: &Value) -> Path {
    match value["path"].as_str().expect("vector path") {
        "a" => Path::A,
        "b" => Path::B,
        other => panic!("unknown path {other}"),
    }
}

fn header(value: &Value) -> MediaHeader {
    MediaHeader {
        path: path(value),
        generation: Generation(integer(value, "generation")),
        flow: FlowId::new(integer(value, "flow_id")).expect("nonzero vector flow"),
        timestamp: MediaTime(integer(value, "timestamp")),
    }
}

fn header_fields(header: MediaHeader) -> Value {
    json!({
        "version": 0, "type": 0, "path": if header.path == Path::A { "a" } else { "b" },
        "generation": header.generation.0, "flow_id": header.flow.get(),
        "timestamp": header.timestamp.0,
    })
}

fn vector_samples(value: &Value) -> Vec<Sample> {
    value["samples"]
        .as_array()
        .expect("vector sample rows")
        .iter()
        .flat_map(|row| row.as_array().expect("vector sample row"))
        .map(|value| {
            Sample::new(i32::try_from(value.as_i64().expect("signed sample")).unwrap()).unwrap()
        })
        .collect()
}

fn instant(time: u64) -> u128 {
    MediaTime(time).instant(RATE).unwrap().as_nanos()
}

fn ptp(nanos: u128) -> PtpTimestamp {
    PtpTimestamp::from_nanos(nanos).unwrap()
}

fn channel(channel: u16) -> ChannelRef {
    ChannelRef {
        endpoint: EndpointId([1; 16]),
        channel,
    }
}

fn rx_flow(profile: Profile, flow: u32, generation: u16, channels: u16) -> FlowRx {
    FlowRx {
        id: FlowId::new(flow).unwrap(),
        generation: Generation(generation),
        packet_time: profile.n,
        channel_count: channels,
        map: (0..channels)
            .map(|position| RxMap {
                position,
                sink: channel(position),
            })
            .collect(),
        declared_latency: profile.latency,
        sender: DeviceId([2; 8]),
        group_a: None,
        group_b: None,
        protect: None,
    }
}

fn tx_flow(profile: Profile, flow: u32, generation: u16, channels: u16) -> FlowTx {
    FlowTx {
        id: FlowId::new(flow).unwrap(),
        generation: Generation(generation),
        packet_time: profile.n,
        channels: (0..channels).map(channel).collect(),
        destinations: vec![Destination {
            a: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5140),
            b: None,
        }],
        ab: false,
        protected: false,
    }
}

fn pattern(channels: u16, timestamp: u64, offset: u16) -> Vec<Sample> {
    (0..3)
        .flat_map(|s| {
            (0..channels)
                .map(move |c| test_pattern(c.wrapping_add(offset), MediaTime(timestamp + s)))
        })
        .collect()
}

fn packet(flow: u32, generation: u16, path: Path, timestamp: u64, samples: &[Sample]) -> Vec<u8> {
    let channels = u16::try_from(samples.len() / 3).unwrap();
    let shape = PayloadShape::new(N, channels).unwrap();
    let mut datagram = vec![0; shape.datagram_len()];
    datagram[..16].copy_from_slice(
        &MediaHeader {
            path,
            generation: Generation(generation),
            flow: FlowId::new(flow).unwrap(),
            timestamp: MediaTime(timestamp),
        }
        .encode(),
    );
    pack(shape, samples, &mut datagram[16..]).unwrap();
    datagram
}

/// A second real receiver with nonzero payloads exposes presence without guessing
/// whether a valid zero sample means loss. It uses exactly the same header/length
/// checks, ring storage, commits and presentation API as the signal receiver.
struct Oracle {
    profile: Profile,
    verified: BTreeMap<String, Vec<String>>,
    replayed: BTreeMap<String, Vec<String>>,
    rx: Receiver,
    presence: Receiver,
    tx: Option<TxFlow>,
    flow: Option<u32>,
    channels: u16,
    time_valid: bool,
    now_ns: u128,
    tx_clock_hz: Option<u32>,
    gated_rx: u64,
    script: String,
    counts: BTreeMap<&'static str, usize>,
    scenarios: Vec<String>,
}

impl Oracle {
    fn new(profile: Profile) -> Self {
        let channels = profile.channels;
        Self {
            profile,
            verified: BTreeMap::new(),
            replayed: BTreeMap::new(),
            rx: profile.receiver(),
            presence: profile.receiver(),
            tx: None,
            flow: None,
            channels,
            time_valid: true,
            now_ns: 0,
            tx_clock_hz: None,
            gated_rx: 0,
            script: format!(
                "FORMAT 2 {channels} {} {} {} 16 {}\n",
                profile.n.samples(),
                profile.latency,
                profile.rate.hz(),
                profile.delay_ns
            ),
            counts: BTreeMap::new(),
            scenarios: Vec::new(),
        }
    }

    fn vector(&mut self, set: &str, name: &str, replayed: bool) {
        self.verified
            .entry(set.to_owned())
            .or_default()
            .push(name.to_owned());
        if replayed {
            self.replayed
                .entry(set.to_owned())
                .or_default()
                .push(name.to_owned());
        }
    }

    fn clock_step(&mut self, nanos: u128) {
        self.rx.clock_step();
        self.presence.clock_step();
        if let Some(tx) = &mut self.tx {
            tx.restart();
        }
        self.now_ns = nanos;
        self.time_valid = true;
        writeln!(self.script, "CLOCK_STEP 1 {nanos}").unwrap();
        self.count("clock_steps", 1);
        self.status();
    }

    fn count(&mut self, name: &'static str, count: usize) {
        *self.counts.entry(name).or_default() += count;
    }

    fn scenario(&mut self, name: &str) {
        self.scenarios.push(name.to_owned());
        writeln!(self.script, "SCENARIO {name}").unwrap();
        self.reset();
    }

    fn reset(&mut self) {
        self.rx = self.profile.receiver();
        self.presence = self.profile.receiver();
        self.tx = None;
        self.flow = None;
        self.time_valid = true;
        self.now_ns = 0;
        self.tx_clock_hz = None;
        self.gated_rx = 0;
        writeln!(self.script, "RESET").unwrap();
        self.count("resets", 1);
    }

    fn config(&mut self, flow: u32, generation: u16, activation: u64) {
        let rx = rx_flow(self.profile, flow, generation, self.channels);
        self.rx.commit(&rx, MediaTime(activation)).unwrap();
        self.presence.commit(&rx, MediaTime(activation)).unwrap();
        let tx = tx_flow(self.profile, flow, generation, self.channels);
        if let Some(current) = &mut self.tx {
            current.commit(&tx, MediaTime(activation)).unwrap();
        } else {
            self.tx = Some(TxFlow::new(&tx, MediaTime(activation)).unwrap());
        }
        self.flow = Some(flow);
        writeln!(self.script, "CONFIG {flow} {generation} {activation} 0").unwrap();
        self.count("configs", 1);
    }

    fn reject_config(&mut self, flow: u32, generation: u16, activation: u64) {
        // The single-flow FPGA adapter is intentionally narrower than Receiver.
        assert!(
            flow == 0 || !activation.is_multiple_of(24) || self.flow.is_some_and(|id| id != flow)
        );
        writeln!(self.script, "CONFIG {flow} {generation} {activation} 1").unwrap();
        self.count("rejected_configs", 1);
    }

    fn time(&mut self, valid: bool, nanos: u128) {
        self.time_valid = valid;
        self.now_ns = nanos;
        if valid {
            self.rx.advance(ptp(nanos));
            self.presence.advance(ptp(nanos));
        }
        writeln!(self.script, "TIME {} {nanos}", u8::from(valid)).unwrap();
        self.status();
    }

    fn receive(&mut self, datagram: &[u8], path: Path, arrival: u128) -> Option<Disposition> {
        let disposition = if self.time_valid {
            let arrival = Arrival {
                time: ptp(arrival),
                interface: path,
                dscp: None,
            };
            let outcome = self.rx.receive(datagram, &arrival);
            let mut marker = datagram.to_vec();
            let shape = PayloadShape::new(self.profile.n, self.channels).unwrap();
            if marker.len() == shape.datagram_len() {
                pack(
                    shape,
                    &vec![Sample::new(1).unwrap(); shape.samples()],
                    &mut marker[16..],
                )
                .unwrap();
            }
            assert_eq!(self.presence.receive(&marker, &arrival), outcome);
            Some(outcome)
        } else {
            // The FPGA adapter records a datagram received without a valid
            // timeline as invalid. Receiver itself has no clock-lock input.
            self.gated_rx += 1;
            None
        };
        writeln!(self.script, "# RX disposition: {disposition:?}").unwrap();
        if datagram.is_empty() {
            writeln!(
                self.script,
                "RX_EMPTY {} 1 {arrival}",
                u8::from(path == Path::B)
            )
            .unwrap();
            self.count("rx_empty_packets", 1);
        } else {
            writeln!(
                self.script,
                "RX {} 1 {arrival} {}",
                u8::from(path == Path::B),
                hex::encode(datagram)
            )
            .unwrap();
        }
        self.count("rx_packets", 1);
        self.count("rx_bytes", datagram.len());
        self.status();
        disposition
    }

    fn receive_prefix(&mut self, datagram: &[u8], arrival: u128) {
        let prefix = &datagram[..datagram.len() - 1];
        writeln!(
            self.script,
            "RX_PREFIX 0 1 {arrival} {}",
            hex::encode(prefix)
        )
        .unwrap();
        self.count("rx_prefix_bytes", prefix.len());
        self.status();
    }

    fn present(&mut self, time: u64) -> Vec<Sample> {
        if self.time_valid && self.now_ns < self.profile.instant(time) {
            self.time(true, self.profile.instant(time));
        }
        let mut samples = vec![Sample::ZERO; usize::from(self.channels)];
        let mut markers = vec![Sample::ZERO; usize::from(self.channels)];
        if self.time_valid {
            self.rx.present(MediaTime(time), |sink, sample| {
                samples[usize::from(sink.channel)] = sample;
            });
            self.presence.present(MediaTime(time), |sink, sample| {
                markers[usize::from(sink.channel)] = sample;
            });
        }
        writeln!(self.script, "PRESENT {time} {}", self.channels).unwrap();
        for (position, (sample, marker)) in samples.iter().zip(&markers).enumerate() {
            writeln!(
                self.script,
                "SAMPLE {} {position} {time} {} {}",
                sample.get(),
                u8::from(position + 1 == usize::from(self.channels)),
                u8::from(*marker == Sample::ZERO)
            )
            .unwrap();
        }
        self.count("capture_samples", samples.len());
        samples
    }

    fn transmit(&mut self, time: u64, samples: &[Sample]) {
        assert_eq!(samples.len() % usize::from(self.channels), 0);
        let frames = samples.len() / usize::from(self.channels);
        let mut emitted = Vec::new();
        if self.time_valid
            && let Some(tx) = &mut self.tx
        {
            tx.send(
                MediaTime(time),
                u32::try_from(frames).unwrap(),
                false,
                |channel, sample_time| {
                    samples[usize::try_from(sample_time.0 - time).unwrap()
                        * usize::from(self.channels)
                        + usize::from(channel.channel)]
                },
                |packet| emitted.push(packet.datagram.to_vec()),
            );
        }
        if let Some(clock_hz) = self.tx_clock_hz {
            writeln!(
                self.script,
                "TX_PACED {time} {frames} {} {clock_hz} {}",
                emitted.len(),
                self.profile.instant(time)
            )
            .unwrap();
            self.count("paced_source_frames", frames);
        } else {
            writeln!(self.script, "TX {time} {frames} {}", emitted.len()).unwrap();
        }
        for datagram in emitted {
            self.count("tx_packets", 1);
            self.count("tx_bytes", datagram.len());
            writeln!(self.script, "DATAGRAM {}", hex::encode(datagram)).unwrap();
        }
        for sample in samples {
            writeln!(self.script, "SOURCE {}", sample.get()).unwrap();
        }
        self.count("source_samples", samples.len());
    }

    fn status(&mut self) {
        let device = self.rx.counters();
        let flow = self
            .flow
            .and_then(|id| self.rx.flow(FlowId::new(id).unwrap()))
            .map_or_else(Default::default, tunnel_media::RxFlow::counters);
        writeln!(
            self.script,
            "STATUS {} {} {} {} {} {} {} {} 0",
            flow.received,
            flow.duplicate,
            flow.late,
            flow.lost,
            device.invalid + self.gated_rx,
            device.unknown_flow,
            device.wrong_generation,
            device.path_mismatch
        )
        .unwrap();
        self.count("status_snapshots", 1);
    }

    fn end(&mut self) {
        self.status();
        writeln!(self.script, "END").unwrap();
    }
}

fn load_vectors(set: &str) -> Result<Vec<Vector>, Box<dyn Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors");
    let file: VectorFile = serde_json::from_slice(&fs::read(root.join(format!("{set}.json")))?)?;
    Ok(file.vectors)
}

fn official_headers(oracle: &mut Oracle) -> Result<usize, Box<dyn Error>> {
    let vectors = load_vectors("media-header")?;
    for vector in &vectors {
        let wire = match vector.op.as_str() {
            "encode" => {
                let wire = header(&vector.inputs).encode().to_vec();
                assert_eq!(
                    json!({"header_hex": hex::encode(&wire)}),
                    vector.expected,
                    "{}",
                    vector.name
                );
                wire
            }
            "decode" => {
                let wire = bytes(&vector.inputs, "header_hex");
                let output = MediaHeader::decode(&wire)
                    .map_or_else(|error| json!({"error": error.code()}), header_fields);
                assert_eq!(output, vector.expected, "{}", vector.name);
                wire
            }
            other => panic!("unsupported header operation {other}"),
        };
        oracle.vector("media-header", &vector.name, true);
        oracle.scenario(&format!("header-{}", vector.name));
        let decoded = MediaHeader::decode(&wire).ok();
        oracle.config(
            decoded.map_or(FLOW, |h| h.flow.get()),
            decoded.map_or(GENERATION, |h| h.generation.0),
            0,
        );
        let timestamp = decoded.map_or(BASE, |h| h.timestamp.0);
        let samples = oracle.profile.pattern(BASE, 128);
        let mut datagram = wire;
        if datagram.len() >= 16 {
            let mut payload = vec![0; oracle.profile.n.payload_len(oracle.channels)];
            pack(
                PayloadShape::new(oracle.profile.n, oracle.channels).unwrap(),
                &samples,
                &mut payload,
            )
            .unwrap();
            datagram.extend_from_slice(&payload);
        }
        let arrival = MediaTime(timestamp)
            .instant(oracle.profile.rate)
            .ok()
            .map_or(0, PtpTimestamp::as_nanos);
        if oracle.receive(&datagram, decoded.map_or(Path::A, |h| h.path), arrival)
            == Some(Disposition::Accepted)
        {
            for s in 0..u64::from(oracle.profile.n.samples()) {
                oracle.present(timestamp + s + u64::from(oracle.profile.latency));
            }
            if decoded.is_some_and(|h| h.path == Path::A) {
                oracle.transmit(timestamp, &samples);
            }
        }
        oracle.end();
        oracle.count("rtl_header_vectors", 1);
    }
    Ok(vectors.len())
}

fn official_payloads(oracle: &mut Oracle) -> Result<usize, Box<dyn Error>> {
    let vectors = load_vectors("payload-packing")?;
    for vector in &vectors {
        let input = &vector.inputs;
        let n = PacketTime::from_samples(integer(input, "packet_time")).unwrap();
        let channels = if vector.op == "pattern" {
            u16::try_from(input["source_channels"].as_array().unwrap().len()).unwrap()
        } else {
            integer(input, "channels")
        };
        let shape = PayloadShape::new(n, channels).unwrap();
        let (payload, samples) = match vector.op.as_str() {
            "pack" => {
                let samples = vector_samples(input);
                let mut payload = vec![0; n.payload_len(channels)];
                pack(shape, &samples, &mut payload).unwrap();
                assert_eq!(
                    json!({"payload_hex": hex::encode(&payload)}),
                    vector.expected,
                    "{}",
                    vector.name
                );
                (payload, Some(samples))
            }
            "pattern" => {
                let source: Vec<u16> = input["source_channels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| u16::try_from(v.as_u64().unwrap()).unwrap())
                    .collect();
                let mut payload = vec![0; n.payload_len(channels)];
                pack_test_pattern(
                    n,
                    &source,
                    MediaTime(integer(input, "timestamp")),
                    &mut payload,
                )
                .unwrap();
                assert_eq!(
                    json!({"payload_hex": hex::encode(&payload)}),
                    vector.expected,
                    "{}",
                    vector.name
                );
                let mut samples = vec![Sample::ZERO; shape.samples()];
                unpack(shape, &payload, &mut samples).unwrap();
                (payload, Some(samples))
            }
            "unpack" => {
                let payload = bytes(input, "payload_hex");
                let mut samples = vec![Sample::ZERO; shape.samples()];
                let result = unpack(shape, &payload, &mut samples);
                let output = match result {
                    Ok(()) => json!({"samples": samples.chunks(usize::from(channels))
                        .map(|row| row.iter().map(|s| s.get()).collect::<Vec<_>>()).collect::<Vec<_>>() }),
                    Err(error) => json!({"error": error.code()}),
                };
                assert_eq!(output, vector.expected, "{}", vector.name);
                (payload, result.ok().map(|()| samples))
            }
            other => panic!("unsupported payload operation {other}"),
        };
        let replayed = n == oracle.profile.n && channels == oracle.channels;
        oracle.vector("payload-packing", &vector.name, replayed);
        if !replayed {
            continue;
        }
        oracle.scenario(&format!("payload-{}", vector.name));
        oracle.config(FLOW, GENERATION, BASE);
        let mut datagram = MediaHeader {
            path: Path::A,
            flow: FlowId::new(FLOW).unwrap(),
            generation: Generation(GENERATION),
            timestamp: MediaTime(BASE),
        }
        .encode()
        .to_vec();
        datagram.extend_from_slice(&payload);
        oracle.receive(
            &datagram,
            Path::A,
            oracle.profile.instant(BASE + u64::from(n.samples())),
        );
        for s in 0..u64::from(n.samples()) {
            oracle.present(BASE + s + u64::from(oracle.profile.latency));
        }
        if let Some(samples) = samples {
            oracle.transmit(BASE, &samples);
        }
        oracle.end();
        oracle.count("rtl_payload_vectors", 1);
    }
    Ok(vectors.len())
}

#[allow(clippy::too_many_lines)] // Sequential scenario scripts stay readable together.
fn scenarios(oracle: &mut Oracle) {
    let c = oracle.channels;
    let a = |t, generation, offset| packet(FLOW, generation, Path::A, t, &pattern(c, t, offset));
    let b = |t, generation, offset| packet(FLOW, generation, Path::B, t, &pattern(c, t, offset));

    oracle.scenario("ab-first-valid-wins-and-loopback");
    oracle.config(FLOW, GENERATION, BASE);
    oracle.receive(&b(BASE, GENERATION, 128), Path::B, instant(BASE + 3));
    oracle.receive(&a(BASE, GENERATION, 1), Path::A, instant(BASE + 4));
    oracle.receive(&a(BASE + 3, GENERATION, 255), Path::A, instant(BASE + 6));
    oracle.receive(&b(BASE + 3, GENERATION, 0), Path::B, instant(BASE + 7));
    let mut captured = Vec::new();
    for t in BASE..BASE + 9 {
        captured.extend(oracle.present(t + u64::from(L)));
    }
    // Both surviving packets and the missing packet are packetised by TxFlow.
    oracle.transmit(BASE, &captured);
    oracle.time(true, instant(BASE + 6 + 2 * u64::from(L)));
    oracle.time(true, instant(BASE + 6 + 2 * u64::from(L)) + 1);
    oracle.end();

    oracle.scenario("earliest-and-deadline-nanosecond-boundaries");
    oracle.config(FLOW, GENERATION, BASE);
    let wire = a(BASE + 3, GENERATION, 128);
    oracle.receive(&wire, Path::A, instant(BASE) - 1);
    oracle.receive(&wire, Path::A, instant(BASE));
    oracle.receive(
        &b(BASE + 3, GENERATION, 1),
        Path::B,
        instant(BASE + 3 + u64::from(L)),
    );
    oracle.receive(&wire, Path::A, instant(BASE + 3 + u64::from(L)) + 1);
    // A fresh slot at equality must be accepted; one at +1 ns must be late.
    oracle.receive(
        &a(BASE + 6, GENERATION, 255),
        Path::A,
        instant(BASE + 6 + u64::from(L)),
    );
    oracle.receive(
        &a(BASE + 9, GENERATION, 255),
        Path::A,
        instant(BASE + 9 + u64::from(L)) + 1,
    );
    for t in BASE..BASE + 12 {
        oracle.present(t + u64::from(L));
    }
    oracle.time(true, instant(BASE + 9 + 2 * u64::from(L)) + 1);
    oracle.end();

    oracle.scenario("validation-precedence-and-invalid-atomicity");
    oracle.config(FLOW, GENERATION, BASE);
    let good = a(BASE, GENERATION, 128);
    let arrival = instant(BASE + 3);
    let mut cases = Vec::new();
    cases.push(good[..15].to_vec());
    let mut wire = good.clone();
    wire[0] = 0x11;
    wire[4..8].fill(0);
    cases.push(wire);
    let mut wire = good.clone();
    wire[0] = 0x01;
    wire[4..8].fill(0);
    cases.push(wire);
    let mut wire = good.clone();
    wire[4..8].fill(0);
    wire.pop();
    cases.push(wire);
    let mut wire = a(BASE + 1, GENERATION + 1, 1);
    wire.pop();
    cases.push(wire);
    let mut wire = a(BASE + 1, GENERATION, 1);
    wire.pop();
    cases.push(wire);
    let mut wire = good.clone();
    wire.pop();
    cases.push(wire);
    let mut wire = good.clone();
    wire.push(0x55);
    cases.push(wire);
    let mut wire = good.clone();
    wire.extend_from_slice(&vec![0xaa; 1500]);
    cases.push(wire);
    for wire in cases {
        oracle.receive(&wire, Path::A, arrival);
        oracle.present(BASE + u64::from(L));
    }
    oracle.receive(&good, Path::A, arrival);
    // An invalid later packet must not overwrite an already valid slot.
    let mut replacement = a(BASE, GENERATION, 1);
    replacement.push(0);
    oracle.receive(&replacement, Path::A, arrival);
    for t in BASE..BASE + 3 {
        oracle.present(t + u64::from(L));
    }
    // Reserved bits are ignored; the path mismatch counts even for bad length.
    let mut wire = a(BASE + 3, GENERATION, 128);
    wire[1] = 0xfe;
    oracle.receive(&wire, Path::B, instant(BASE + 6));
    let mut wire = b(BASE + 6, GENERATION + 1, 1);
    wire.pop();
    oracle.receive(&wire, Path::A, instant(BASE + 9));
    oracle.end();

    oracle.scenario("unarmed-loss-and-late-seen-window");
    oracle.config(FLOW, GENERATION, BASE);
    oracle.time(true, instant(BASE + 96)); // No accepted packet: no loss.
    oracle.receive(&a(BASE + 96, GENERATION, 128), Path::A, instant(BASE + 99));
    // Late by 1ns, but seen within the loss window: missing audio, no lost slot.
    oracle.receive(
        &b(BASE + 99, GENERATION, 128),
        Path::B,
        instant(BASE + 99 + u64::from(L)) + 1,
    );
    oracle.time(true, instant(BASE + 99 + 2 * u64::from(L)) + 1);
    oracle.receive(
        &b(BASE + 102, GENERATION, 128),
        Path::B,
        instant(BASE + 102 + 2 * u64::from(L)),
    );
    oracle.time(true, instant(BASE + 102 + 2 * u64::from(L)) + 1);
    oracle.time(true, instant(BASE + 105 + 2 * u64::from(L)));
    oracle.time(true, instant(BASE + 105 + 2 * u64::from(L)) + 1);
    oracle.receive(
        &a(BASE + 105, GENERATION, 1),
        Path::A,
        instant(BASE + 105 + 2 * u64::from(L)) + 1,
    );
    oracle.time(true, instant(BASE + 108 + 2 * u64::from(L)) + 1);
    oracle.end();

    oracle.scenario("future-generation-selected-by-packet-time");
    oracle.config(FLOW, GENERATION, BASE);
    let activation = BASE + 24;
    oracle.config(FLOW, GENERATION + 1, activation);
    // A future packet is valid before activation, exactly at its early boundary.
    oracle.time(true, instant(activation - 3));
    oracle.receive(
        &a(activation - 3, GENERATION, 255),
        Path::A,
        instant(activation - 3),
    );
    oracle.receive(
        &a(activation, GENERATION + 1, 128),
        Path::A,
        instant(activation - 3),
    );
    oracle.receive(&a(activation, GENERATION, 1), Path::A, instant(activation));
    oracle.receive(
        &a(activation - 3, GENERATION + 1, 1),
        Path::A,
        instant(activation),
    );
    for t in activation - 3..activation + 3 {
        oracle.present(t + u64::from(L));
    }
    let mut source = pattern(c, activation - 3, 255);
    source.extend(pattern(c, activation, 128));
    oracle.transmit(activation - 3, &source);
    oracle.time(true, instant(activation - 3 + 2 * u64::from(L)) + 1);
    oracle.time(true, instant(activation + 3 + 2 * u64::from(L)) + 1);
    oracle.end();

    oracle.scenario("ordered-signed-tx-and-partial-reset");
    oracle.config(FLOW, GENERATION, BASE);
    let values = pattern(c, BASE, 128);
    // Reset after one source frame. Re-arming must discard this partial packet.
    oracle.transmit(BASE, &values[..usize::from(c)]);
    oracle.reset();
    oracle.config(FLOW, GENERATION, BASE);
    oracle.transmit(BASE + 3, &pattern(c, BASE + 3, 255));
    // Three separate consecutive frames must still produce one packet.
    for frame in 0..3 {
        oracle.transmit(
            BASE + 6 + frame,
            &pattern(c, BASE + 6 + frame, 128)[..usize::from(c)],
        );
    }
    // Valid zero samples have sample_missing=0.
    let zero = vec![Sample::ZERO; 3 * usize::from(c)];
    oracle.receive(
        &packet(FLOW, GENERATION, Path::A, BASE, &zero),
        Path::A,
        instant(BASE + 3),
    );
    for s in 0..3 {
        oracle.present(BASE + s + u64::from(L));
    }
    oracle.transmit(BASE + 9, &zero);
    oracle.end();

    oracle.scenario("ring-wrap-stale-tags-and-long-idle-loss");
    oracle.config(FLOW, GENERATION, BASE);
    oracle.receive(&a(BASE, GENERATION, 128), Path::A, instant(BASE + 3));
    for packet_index in 0..24_u64 {
        let t = BASE + 3 * packet_index;
        if packet_index != 0 {
            oracle.receive(&a(t, GENERATION, 128), Path::A, instant(t + 3));
        }
        for s in 0..3 {
            oracle.present(t + s + u64::from(L));
        }
    }
    // 528 is a common multiple of Rust's 22-frame ring and the FPGA's
    // 16 N3 packet slots. Both real stores have overwritten this old sample.
    oracle.time(true, instant(BASE + 525));
    oracle.receive(
        &a(BASE + 528, GENERATION, 255),
        Path::A,
        instant(BASE + 531),
    );
    for s in 0..3 {
        oracle.present(BASE + s + u64::from(L));
    }
    for s in 0..3 {
        oracle.present(BASE + 528 + s + u64::from(L));
    }
    oracle.time(true, instant(BASE + 528 + 2 * u64::from(L)) + 1);
    oracle.end();

    oracle.scenario("incomplete-packet-never-visible-and-reset");
    oracle.config(FLOW, GENERATION, BASE);
    oracle.receive_prefix(&a(BASE, GENERATION, 128), instant(BASE + 3));
    for s in 0..3 {
        oracle.present(BASE + s + u64::from(L));
    }
    oracle.reset();
    oracle.config(FLOW, GENERATION, BASE);
    oracle.receive(&a(BASE, GENERATION, 128), Path::A, instant(BASE + 3));
    for s in 0..3 {
        oracle.present(BASE + s + u64::from(L));
    }
    oracle.end();

    oracle.scenario("time-invalid-reset-and-rearm");
    oracle.config(FLOW, GENERATION, BASE);
    oracle.receive(&a(BASE, GENERATION, 128), Path::A, instant(BASE + 3));
    // Stall an actual Rust-derived TX packet before invalidating time, then
    // reset. No byte of that old generation may escape after re-arming.
    writeln!(oracle.script, "HOLD_TX").unwrap();
    oracle.transmit(BASE, &pattern(c, BASE, 128));
    oracle.time(false, instant(BASE + 3));
    oracle.receive(&a(BASE + 3, GENERATION, 255), Path::A, instant(BASE + 6));
    oracle.present(BASE + u64::from(L));
    oracle.reset();
    oracle.present(BASE + u64::from(L));
    oracle.receive(&a(BASE, GENERATION, 128), Path::A, instant(BASE + 3)); // Unarmed flow.
    // An incomplete datagram must not publish data, count a packet or survive reset.
    oracle.receive_prefix(&a(BASE, GENERATION, 128), instant(BASE + 3));
    oracle.reset();
    oracle.config(FLOW, GENERATION + 1, BASE + 24);
    oracle.receive(&a(BASE + 24, GENERATION, 128), Path::A, instant(BASE + 27));
    oracle.receive(
        &a(BASE + 24, GENERATION + 1, 255),
        Path::A,
        instant(BASE + 27),
    );
    for s in 0..3 {
        oracle.present(BASE + 24 + s + u64::from(L));
    }
    oracle.transmit(BASE + 24, &pattern(c, BASE + 24, 255));
    oracle.end();

    oracle.scenario("config-rejection-preserves-armed-flow");
    oracle.reject_config(0, GENERATION, BASE);
    oracle.reject_config(FLOW, GENERATION, BASE + 1);
    oracle.config(FLOW, GENERATION, BASE);
    oracle.reject_config(FLOW + 1, GENERATION + 1, BASE + 24);
    oracle.receive(&a(BASE, GENERATION, 128), Path::A, instant(BASE + 3));
    for s in 0..3 {
        oracle.present(BASE + s + u64::from(L));
    }
    oracle.transmit(BASE, &pattern(c, BASE, 128));
    oracle.end();
}

#[allow(clippy::too_many_lines)] // Chronological replay follows the committed merge operation.
fn official_merges(oracle: &mut Oracle) -> Result<usize, Box<dyn Error>> {
    let vectors = load_vectors("ab-merge")?;
    for vector in &vectors {
        assert_eq!(vector.op, "merge");
        let input = &vector.inputs;
        let rate = SampleRate::from_hz(integer(input, "rate")).unwrap();
        let n = PacketTime::from_samples(integer(input, "packet_time")).unwrap();
        let channels = integer(input, "channels");
        let latency: u32 = integer(input, "declared_latency");
        let start: u64 = integer(input, "start");
        let end: u64 = integer(input, "end");
        let copies: Vec<(Path, u64, u128, Vec<u8>)> = input["arrivals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|copy| {
                (
                    path(copy),
                    integer(copy, "timestamp"),
                    integer(copy, "arrival_ns"),
                    bytes(copy, "payload_hex"),
                )
            })
            .collect();
        let arrivals: Vec<_> = copies
            .iter()
            .map(|(path, time, arrival, payload)| MergeArrival {
                path: *path,
                timestamp: MediaTime(*time),
                arrival: ptp(*arrival),
                payload,
            })
            .collect();
        let merged = ab_merge(&MergeInput {
            rate,
            packet_time: n,
            channels,
            declared_latency: latency,
            start: MediaTime(start),
            end: MediaTime(end),
            arrivals: &arrivals,
        })
        .unwrap();
        let c = merged.counters;
        assert_eq!(
            json!({"output_hex": hex::encode(&merged.output), "counters": {
                "received": c.received, "late": c.late, "lost": c.lost, "duplicate": c.duplicate,
            }}),
            vector.expected,
            "{}",
            vector.name
        );
        let p = oracle.profile;
        let replayed = p.rate == rate
            && p.n == n
            && p.channels == channels
            && p.latency == latency
            && p.delay_ns == 0;
        oracle.vector("ab-merge", &vector.name, replayed);
        if !replayed {
            continue;
        }
        oracle.scenario(&format!("official-{}", vector.name));
        oracle.config(1, 0, 0);
        let finish = p.instant(end + 2 * u64::from(latency));
        let mut copies: Vec<_> = copies.iter().collect();
        // Stable sorting preserves the committed order of equal-time copies.
        copies.sort_by_key(|copy| copy.2);
        let mut copies = copies.into_iter().peekable();
        let mut output = Vec::new();
        for time in start..end {
            let presentation = time + u64::from(latency);
            let at = p.instant(presentation);
            // Every arrival at equality is committed before presentation.
            while copies.peek().is_some_and(|copy| copy.2 <= at) {
                let (path, timestamp, arrival, payload) = copies.next().unwrap();
                oracle.time(true, (*arrival).min(finish));
                let mut datagram = MediaHeader {
                    path: *path,
                    generation: Generation(0),
                    flow: FlowId::MIN,
                    timestamp: MediaTime(*timestamp),
                }
                .encode()
                .to_vec();
                datagram.extend_from_slice(payload);
                oracle.receive(&datagram, *path, *arrival);
            }
            oracle.time(true, at);
            for sample in oracle.present(presentation) {
                output.extend_from_slice(&sample.to_be_bytes());
            }
        }
        for (path, timestamp, arrival, payload) in copies {
            oracle.time(true, (*arrival).min(finish));
            let mut datagram = MediaHeader {
                path: *path,
                generation: Generation(0),
                flow: FlowId::MIN,
                timestamp: MediaTime(*timestamp),
            }
            .encode()
            .to_vec();
            datagram.extend_from_slice(payload);
            oracle.receive(&datagram, *path, *arrival);
        }
        oracle.time(true, finish);
        assert_eq!(
            output, merged.output,
            "chronological Receiver replay: {}",
            vector.name
        );
        assert_eq!(
            oracle.rx.flow(FlowId::MIN).unwrap().counters(),
            merged.counters,
            "chronological counters: {}",
            vector.name
        );
        // Exercise the real TxFlow with the complete merged stream too.
        let samples: Vec<_> = output
            .chunks_exact(3)
            .map(|word| {
                let bits = u32::from_be_bytes([0, word[0], word[1], word[2]]);
                Sample::new(i32::try_from(bits ^ 0x80_0000).unwrap() - 0x80_0000).unwrap()
            })
            .collect();
        oracle.transmit(start, &samples);
        oracle.end();
        oracle.count("rtl_ab_vectors", 1);
    }
    Ok(vectors.len())
}

#[allow(clippy::too_many_lines)] // Keep sequential boundary/flush scenario scripts together.
fn extended_scenarios(oracle: &mut Oracle) {
    let p = oracle.profile;
    let n = u64::from(p.n.samples());
    let l = u64::from(p.latency);
    let base = u64::from(p.rate.hz());
    let packet = |time, offset| p.packet(FLOW, GENERATION, Path::A, time, &p.pattern(time, offset));

    if u128::from(p.delay_ns) > p.instant(l) {
        oracle.scenario("internal-deadline-saturates-at-epoch");
        oracle.config(FLOW, GENERATION, 0);
        assert_eq!(p.deadline(0), 0);
        assert_eq!(
            oracle.receive(&packet(0, 128), Path::A, 0),
            Some(Disposition::Accepted)
        );
        assert_eq!(
            oracle.receive(&packet(0, 255), Path::A, 1),
            Some(Disposition::Late)
        );
        for t in 0..n {
            oracle.present(t + l);
        }
        oracle.transmit(0, &p.pattern(0, 128));
        oracle.end();
        oracle.scenario("clock-step-keeps-config-and-cumulative-counters");
        oracle.config(FLOW, GENERATION, 0);
        oracle.receive(&packet(0, 128), Path::A, 0);
        writeln!(oracle.script, "HOLD_CAPTURE").unwrap();
        oracle.present(l);
        writeln!(oracle.script, "HOLD_TX").unwrap();
        oracle.transmit(0, &p.pattern(0, 128));
        oracle.receive_prefix(&packet(0, 255), 0);
        oracle.clock_step(0);
        for t in 0..n {
            oracle.present(t + l);
        }
        oracle.receive(&packet(0, 255), Path::A, 0);
        for t in 0..n {
            oracle.present(t + l);
        }
        oracle.transmit(2 * n, &p.pattern(2 * n, 255));
        oracle.end();
        return;
    }

    oracle.scenario("shape-signed-byte-order-and-zero-presence");
    oracle.config(FLOW, GENERATION, base);
    // Rotate all signed edge values through every position and sample index.
    let edges = [
        -8_388_608, -8_388_607, -65_537, -256, -1, 0, 1, 255, 256, 65_536, 8_388_606, 8_388_607,
    ];
    let words = usize::from(p.channels) * usize::from(p.n.samples());
    let edge_packets = u64::try_from(edges.len().div_ceil(words)).unwrap();
    for packet_index in 0..edge_packets {
        let values: Vec<_> = (0..words)
            .map(|i| {
                Sample::new(
                    edges[(i + usize::try_from(packet_index).unwrap() * words) % edges.len()],
                )
                .unwrap()
            })
            .collect();
        let timestamp = base + packet_index * n;
        assert_eq!(
            oracle.receive(
                &p.packet(FLOW, GENERATION, Path::A, timestamp, &values),
                Path::A,
                p.deadline(timestamp)
            ),
            Some(Disposition::Accepted)
        );
        for s in 0..n {
            oracle.present(timestamp + s + l);
        }
        oracle.transmit(timestamp, &values);
    }
    let zero_time = base + edge_packets * n;
    let zeros = vec![Sample::ZERO; words];
    oracle.receive(
        &p.packet(FLOW, GENERATION, Path::A, zero_time, &zeros),
        Path::A,
        p.deadline(zero_time),
    );
    for s in 0..n {
        oracle.present(zero_time + s + l);
    }
    oracle.transmit(zero_time, &zeros);
    oracle.end();

    oracle.scenario("internal-deadline-equality-plus-one-and-early-boundary");
    oracle.config(FLOW, GENERATION, base);
    let wire = packet(base, 128);
    assert!(matches!(
        oracle.receive(&wire, Path::A, p.instant(base - n) - 1),
        Some(Disposition::Invalid(_))
    ));
    assert_eq!(
        oracle.receive(&wire, Path::A, p.instant(base - n)),
        Some(Disposition::Accepted)
    );
    assert_eq!(
        oracle.receive(&wire, Path::A, p.deadline(base)),
        Some(Disposition::Duplicate)
    );
    assert_eq!(
        oracle.receive(&wire, Path::A, p.deadline(base) + 1),
        Some(Disposition::Late)
    );
    assert_eq!(
        oracle.receive(&packet(base + n, 255), Path::A, p.deadline(base + n)),
        Some(Disposition::Accepted)
    );
    assert_eq!(
        oracle.receive(
            &packet(base + 2 * n, 1),
            Path::A,
            p.deadline(base + 2 * n) + 1
        ),
        Some(Disposition::Late)
    );
    for t in base..base + 3 * n {
        oracle.present(t + l);
    }
    oracle.time(true, p.instant(base + 2 * n + 2 * l));
    oracle.time(true, p.instant(base + 2 * n + 2 * l) + 1);
    oracle.end();

    oracle.scenario("clock-step-keeps-config-and-cumulative-counters");
    oracle.config(FLOW, GENERATION, base);
    oracle.receive(&packet(base, 128), Path::A, p.deadline(base));
    oracle.receive(&packet(base, 1), Path::A, p.deadline(base));
    oracle.receive(&packet(base + n, 255), Path::A, p.deadline(base + n) + 1);
    // One whole held TX packet, one partial RX packet, and one partial TX
    // packet are abandoned by real Receiver::clock_step / TxFlow::restart.
    writeln!(oracle.script, "HOLD_CAPTURE").unwrap();
    oracle.present(base + l);
    writeln!(oracle.script, "HOLD_TX").unwrap();
    let mut queued = p.pattern(base, 128);
    queued.extend(p.pattern(base + n, 255));
    oracle.transmit(base, &queued);
    oracle.receive_prefix(&packet(base + n, 255), p.deadline(base + n));
    oracle.clock_step(p.instant(base));
    for t in base..base + n {
        oracle.present(t + l);
    }
    // Loss accounting is unarmed until the new timeline's first acceptance.
    oracle.time(true, p.instant(base + 100 * n));
    let fresh = base + 102 * n;
    oracle.receive(&packet(fresh, 255), Path::A, p.deadline(fresh));
    for t in fresh..fresh + n {
        oracle.present(t + l);
    }
    oracle.transmit(fresh, &p.pattern(fresh, 255));
    oracle.transmit(
        fresh + n,
        &p.pattern(fresh + n, 128)[..usize::from(p.channels)],
    );
    oracle.clock_step(p.instant(fresh));
    // No reconfiguration: the flow still sends and receives in this timeline.
    oracle.transmit(fresh + 2 * n, &p.pattern(fresh + 2 * n, 128));
    oracle.receive(
        &packet(fresh + 2 * n, 128),
        Path::A,
        p.deadline(fresh + 2 * n),
    );
    for t in fresh + 2 * n..fresh + 3 * n {
        oracle.present(t + l);
    }
    oracle.end();

    oracle.scenario("full-ptp-range-above-u64-nanoseconds");
    let large = if p.rate == SampleRate::Hz48000 {
        (PtpTimestamp::MAX_SECONDS - 1) * u64::from(p.rate.hz())
    } else {
        u64::MAX - 192
    };
    let large = large - large % 24;
    assert!(p.instant(large) > u128::from(u64::MAX));
    oracle.config(FLOW, GENERATION, large);
    assert_eq!(
        oracle.receive(&packet(large, 128), Path::A, p.deadline(large)),
        Some(Disposition::Accepted)
    );
    assert_eq!(
        oracle.receive(&packet(large, 255), Path::A, p.deadline(large) + 1),
        Some(Disposition::Late)
    );
    for t in large..large + n {
        oracle.present(t + l);
    }
    oracle.transmit(large, &p.pattern(large, 128));
    oracle.time(true, p.instant(large + 2 * l));
    oracle.time(true, p.instant(large + 2 * l) + 1);
    oracle.end();

    oracle.scenario("tx-two-bank-fifo-order-and-full-backpressure");
    oracle.config(FLOW, GENERATION, base);
    let burst: Vec<_> = (0..8)
        .flat_map(|index| p.pattern(base + index * n, u16::try_from(128 + index).unwrap()))
        .collect();
    oracle.transmit(base, &burst);
    oracle.end();

    if p.channels == 128 && p.legacy() {
        oracle.scenario("tx-c128-n3-96k-paced-at-50mhz");
        oracle.config(FLOW, GENERATION, base);
        let paced: Vec<_> = (0..64)
            .flat_map(|index| p.pattern(base + index * n, u16::try_from(128 + index).unwrap()))
            .collect();
        oracle.tx_clock_hz = Some(50_000_000);
        oracle.transmit(base, &paced);
        oracle.tx_clock_hz = None;
        oracle.end();
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let output = PathBuf::from(
        args.next()
            .ok_or("usage: tunnel-fpga-oracle OUTPUT [C [N L RATE D HOST]]")?,
    );
    let channels = args.next().map_or(Ok(2), |v| v.parse::<u16>())?;
    let n = args.next().map_or(Ok(3), |v| v.parse::<u8>())?;
    let latency = args.next().map_or(Ok(16), |v| v.parse::<u32>())?;
    let rate = args.next().map_or(Ok(96_000), |v| v.parse::<u32>())?;
    let delay_ns = args.next().map_or(Ok(0), |v| v.parse::<u64>())?;
    let host = args.next().map_or(Ok(0), |v| v.parse::<u8>())?;
    let profile = Profile {
        channels,
        n: PacketTime::from_samples(n).ok_or("unsupported N")?,
        latency,
        rate: SampleRate::from_hz(rate).ok_or("unsupported rate")?,
        delay_ns,
        host: host == 1,
    };
    PayloadShape::new(profile.n, channels)?;
    if args.next().is_some()
        || host > 1
        || latency < 2 * u32::from(n)
        || 16 * u32::from(n) < 2 * latency + 2 * u32::from(n)
    {
        return Err("unsupported profile / insufficient 16-slot ring".into());
    }
    if profile.host {
        // For aligned N12 at 48k, the host-cycle remainder has a fixed
        // nanosecond difference. Verify the hardware projection with APIs.
        for timestamp in (0..192).step_by(usize::from(n)) {
            let handoff = profile.instant(timestamp + u64::from(latency));
            assert_eq!(handoff - profile.deadline(timestamp), u128::from(delay_ns));
        }
    }
    let mut oracle = Oracle::new(profile);
    let headers = official_headers(&mut oracle)?;
    let payloads = official_payloads(&mut oracle)?;
    let merges = official_merges(&mut oracle)?;
    if profile.legacy() {
        scenarios(&mut oracle);
    }
    extended_scenarios(&mut oracle);
    fs::create_dir_all(&output)?;
    let manifest = json!({
        "format_version": 2, "channels": channels, "packet_samples": n,
        "latency_samples": latency, "rate_hz": rate, "ring_slots": 16,
        "internal_delay_ns": delay_ns, "internal_time": if profile.host { "host" } else { "hardware" },
        "rust_official_header_vectors": headers, "rust_official_payload_vectors": payloads,
        "rust_official_ab_vectors": merges,
        "verified_vector_ids": oracle.verified, "replayed_vector_ids": oracle.replayed,
        "scenarios": oracle.scenarios, "compared": oracle.counts,
        "scope": {
            "header_projection": "All 22 exact official headers including empty UDP are replayed with profile-shaped payloads.",
            "payload_projection": "Exact committed payload bytes and signed samples are replayed only in matching N/C profiles; the full runner covers all 25 IDs.",
            "ab_replay": "Stable chronological arrivals precede equal-time presentation; all samples and counters match ab_merge plus real Receiver through the final loss deadline.",
            "presence": "A second real Receiver with nonzero marker samples derives sample_missing, including valid zeros.",
            "clock_step": "Real Receiver::clock_step and TxFlow::restart flush buffered media while preserving maps and counters.",
            "outside": ["Ethernet/IPv4 adapter", "PTP servo", "runtime variable N/C/L and flow maps", "board wiring", "sustained wire-rate throughput"],
        },
    });
    fs::write(output.join("trace.txt"), &oracle.script)?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;
    println!(
        "oracle C{channels}/N{n}/L{latency}/{rate}Hz/D{delay_ns}: {} scenarios; Rust verified {headers} header + {payloads} packing + {merges} AB vectors",
        oracle.scenarios.len()
    );
    println!("comparisons: {}", serde_json::to_string(&oracle.counts)?);
    Ok(())
}
