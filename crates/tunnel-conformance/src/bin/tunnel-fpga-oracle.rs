//! Differential fixtures for `fpga/sim/run.py`, derived from the real media core.
//!
//! Usage: `tunnel-fpga-oracle OUTPUT_DIRECTORY [CHANNELS=2|128]`.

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
    Arrival, Disposition, InternalTime, MediaHeader, PayloadShape, Receiver, Sample, TxFlow, pack,
    pack_test_pattern, test_pattern, unpack,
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

fn instant(time: u64) -> u64 {
    u64::try_from(MediaTime(time).instant(RATE).unwrap().as_nanos()).unwrap()
}

fn ptp(nanos: u64) -> PtpTimestamp {
    PtpTimestamp::from_nanos(u128::from(nanos)).unwrap()
}

fn channel(channel: u16) -> ChannelRef {
    ChannelRef {
        endpoint: EndpointId([1; 16]),
        channel,
    }
}

fn rx_flow(flow: u32, generation: u16, channels: u16) -> FlowRx {
    FlowRx {
        id: FlowId::new(flow).unwrap(),
        generation: Generation(generation),
        packet_time: N,
        channel_count: channels,
        map: (0..channels)
            .map(|position| RxMap {
                position,
                sink: channel(position),
            })
            .collect(),
        declared_latency: L,
        sender: DeviceId([2; 8]),
        group_a: None,
        group_b: None,
    }
}

fn tx_flow(flow: u32, generation: u16, channels: u16) -> FlowTx {
    FlowTx {
        id: FlowId::new(flow).unwrap(),
        generation: Generation(generation),
        packet_time: N,
        channels: (0..channels).map(channel).collect(),
        destinations: vec![Destination {
            a: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5140),
            b: None,
        }],
        ab: false,
    }
}

fn receiver() -> Receiver {
    Receiver::new(RATE, InternalTime::Hardware(Duration::ZERO), 48)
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
    rx: Receiver,
    presence: Receiver,
    tx: Option<TxFlow>,
    flow: Option<u32>,
    channels: u16,
    time_valid: bool,
    now_ns: u64,
    gated_rx: u64,
    script: String,
    counts: BTreeMap<&'static str, usize>,
    scenarios: Vec<String>,
}

impl Oracle {
    fn new(channels: u16) -> Self {
        Self {
            rx: receiver(),
            presence: receiver(),
            tx: None,
            flow: None,
            channels,
            time_valid: true,
            now_ns: 0,
            gated_rx: 0,
            script: format!("FORMAT 1 {channels} 3 16 96000\n"),
            counts: BTreeMap::new(),
            scenarios: Vec::new(),
        }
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
        self.rx = receiver();
        self.presence = receiver();
        self.tx = None;
        self.flow = None;
        self.time_valid = true;
        self.now_ns = 0;
        self.gated_rx = 0;
        writeln!(self.script, "RESET").unwrap();
        self.count("resets", 1);
    }

    fn config(&mut self, flow: u32, generation: u16, activation: u64) {
        let rx = rx_flow(flow, generation, self.channels);
        self.rx.commit(&rx, MediaTime(activation)).unwrap();
        self.presence.commit(&rx, MediaTime(activation)).unwrap();
        let tx = tx_flow(flow, generation, self.channels);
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

    fn time(&mut self, valid: bool, nanos: u64) {
        self.time_valid = valid;
        self.now_ns = nanos;
        if valid {
            self.rx.advance(ptp(nanos));
            self.presence.advance(ptp(nanos));
        }
        writeln!(self.script, "TIME {} {nanos}", u8::from(valid)).unwrap();
        self.status();
    }

    fn receive(&mut self, datagram: &[u8], path: Path, arrival: u64) -> Option<Disposition> {
        assert!(
            !datagram.is_empty(),
            "the byte-stream interface cannot express an empty UDP packet"
        );
        let disposition = if self.time_valid {
            let arrival = Arrival {
                time: ptp(arrival),
                interface: path,
                dscp: None,
            };
            let outcome = self.rx.receive(datagram, &arrival);
            let mut marker = datagram.to_vec();
            let shape = PayloadShape::new(N, self.channels).unwrap();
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
        writeln!(
            self.script,
            "RX {} 1 {arrival} {}",
            u8::from(path == Path::B),
            hex::encode(datagram)
        )
        .unwrap();
        self.count("rx_packets", 1);
        self.count("rx_bytes", datagram.len());
        self.status();
        disposition
    }

    fn receive_prefix(&mut self, datagram: &[u8], arrival: u64) {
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
        if self.time_valid && self.now_ns < instant(time) {
            self.time(true, instant(time));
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
                |channel, sample_time| {
                    samples[usize::try_from(sample_time.0 - time).unwrap()
                        * usize::from(self.channels)
                        + usize::from(channel.channel)]
                },
                |packet| emitted.push(packet.datagram.to_vec()),
            );
        }
        writeln!(self.script, "TX {time} {frames} {}", emitted.len()).unwrap();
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
        if wire.is_empty() {
            continue;
        }
        oracle.scenario(&format!("header-{}", vector.name));
        let decoded = MediaHeader::decode(&wire).ok();
        oracle.config(
            decoded.map_or(FLOW, |h| h.flow.get()),
            decoded.map_or(GENERATION, |h| h.generation.0),
            0,
        );
        let timestamp = decoded.map_or(BASE, |h| h.timestamp.0);
        let samples = pattern(oracle.channels, BASE, 128);
        let mut datagram = wire;
        if datagram.len() >= 16 {
            let mut payload = vec![0; N.payload_len(oracle.channels)];
            pack(
                PayloadShape::new(N, oracle.channels).unwrap(),
                &samples,
                &mut payload,
            )
            .unwrap();
            datagram.extend_from_slice(&payload);
        }
        let arrival = MediaTime(timestamp)
            .instant(RATE)
            .ok()
            .and_then(|time| u64::try_from(time.as_nanos()).ok())
            .unwrap_or(0);
        if oracle.receive(&datagram, decoded.map_or(Path::A, |h| h.path), arrival)
            == Some(Disposition::Accepted)
        {
            for s in 0..3 {
                oracle.present(timestamp + s + u64::from(L));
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
        if n != N || channels != oracle.channels {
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
        oracle.receive(&datagram, Path::A, instant(BASE + 3));
        for s in 0..3 {
            oracle.present(BASE + s + u64::from(L));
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

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(
        args.next()
            .ok_or("usage: tunnel-fpga-oracle OUTPUT_DIRECTORY [CHANNELS=2|128]")?,
    );
    let channels: u16 = args.next().map_or(Ok(2), |value| {
        value
            .to_str()
            .ok_or("invalid channels")?
            .parse()
            .map_err(|_| "invalid channels")
    })?;
    if ![2, 128].contains(&channels) || args.next().is_some() {
        return Err("channels must be 2 or 128".into());
    }
    let mut oracle = Oracle::new(channels);
    let headers = official_headers(&mut oracle)?;
    let payloads = official_payloads(&mut oracle)?;
    scenarios(&mut oracle);
    fs::create_dir_all(&output)?;
    let manifest = json!({
        "format_version": 1, "channels": channels, "packet_samples": 3,
        "latency_samples": 16, "rate_hz": 96000, "ring_slots": 16,
        "rust_official_header_vectors": headers, "rust_official_payload_vectors": payloads,
        "scenarios": oracle.scenarios, "compared": oracle.counts,
        "boundaries": [
            "RX at instant(t-N)-1ns rejects; equality accepts",
            "RX at instant(t+L) accepts or duplicates; +1ns is late, before duplicate",
            "loss at instant(t+2L) is unchanged; +1ns decides",
            "late copies through loss equality are seen and prevent lost",
            "future generation selected by timestamp before activation",
            "invalid datagrams publish no samples and do not overwrite valid samples",
            "source channel, signed 24-bit value, time and last compared on every transfer",
            "bounded deterministic source bubbles and output stalls, stable valid data",
        ],
        "scope": {
            "header_projection": "All nonempty official headers are replayed with an engine-shaped payload; empty UDP has no representation on this port. Full headers are checked through real Rust codec first.",
            "payload_projection": "Only vectors whose exact N/C match this build are replayed in RTL; all 25 are checked through real Rust pack/unpack/pattern first.",
            "presence": "A second real Receiver with nonzero marker samples derives sample_missing, including valid zeros and stale tags.",
            "adapter": "Reset recreates Receiver/TxFlow; time_valid gates RX/presentation and pauses an in-flight TX packet. Gated RX counts invalid. These pure Rust APIs do not model clock lock. Unsupported config rejection follows the FPGA single-flow contract.",
            "outside": ["MAC/IPv4 adapter", "PTP servo", "variable N/C/L commits", "board wiring"],
        },
    });
    fs::write(output.join("trace.txt"), &oracle.script)?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;
    println!(
        "oracle C{channels}: {} scenarios, {headers} header + {payloads} packing vectors checked in Rust; {} header + {} packing vectors replayed in RTL",
        oracle.scenarios.len(),
        oracle
            .counts
            .get("rtl_header_vectors")
            .copied()
            .unwrap_or(0),
        oracle
            .counts
            .get("rtl_payload_vectors")
            .copied()
            .unwrap_or(0)
    );
    println!("comparisons: {}", serde_json::to_string(&oracle.counts)?);
    Ok(())
}
