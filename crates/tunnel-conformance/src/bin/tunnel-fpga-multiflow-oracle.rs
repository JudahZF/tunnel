//! Independent real Receiver/TxFlow traces for the fixed four-flow N12 fabric.

use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

use serde_json::json;
use tunnel_media::{
    Arrival, InternalTime, MediaHeader, PayloadShape, Receiver, Sample, TxFlow, pack, test_pattern,
};
use tunnel_types::{
    ChannelRef, Destination, DeviceId, EndpointId, FlowId, FlowRx, FlowTx, Generation, MediaTime,
    PacketTime, Path, PtpTimestamp, RxMap, SampleRate,
};

const BASE: u64 = 96_000;
const LATENCY: u64 = 144;
const BURSTS: u64 = 64;
const CHANNELS: [u16; 4] = [40, 40, 40, 8];
const OFFSETS: [u16; 4] = [0, 40, 80, 120];
const RATE: SampleRate = SampleRate::Hz96000;

fn instant(time: u64) -> u128 {
    MediaTime(time).instant(RATE).unwrap().as_nanos()
}
fn ptp(ns: u128) -> PtpTimestamp {
    PtpTimestamp::from_nanos(ns).unwrap()
}
fn channel(c: u16) -> ChannelRef {
    ChannelRef {
        endpoint: EndpointId([1; 16]),
        channel: c,
    }
}
fn receivers() -> [Receiver; 4] {
    std::array::from_fn(|f| {
        let mut rx = Receiver::new(
            RATE,
            InternalTime::Host {
                cycle: PacketTime::N12,
            },
            384,
        );
        rx.commit(
            &FlowRx {
                id: FlowId::new(42 + u32::try_from(f).unwrap()).unwrap(),
                generation: Generation(7),
                packet_time: PacketTime::N12,
                channel_count: CHANNELS[f],
                map: (0..CHANNELS[f])
                    .map(|position| RxMap {
                        position,
                        sink: channel(OFFSETS[f] + position),
                    })
                    .collect(),
                declared_latency: u32::try_from(LATENCY).unwrap(),
                sender: DeviceId([2; 8]),
                group_a: None,
                group_b: None,
                protect: None,
            },
            MediaTime(BASE),
        )
        .unwrap();
        rx
    })
}
fn tx_flow(f: usize) -> TxFlow {
    TxFlow::new(
        &FlowTx {
            id: FlowId::new(42 + u32::try_from(f).unwrap()).unwrap(),
            generation: Generation(7),
            packet_time: PacketTime::N12,
            channels: (0..CHANNELS[f]).map(|c| channel(OFFSETS[f] + c)).collect(),
            destinations: vec![Destination {
                a: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5140),
                b: None,
            }],
            ab: false,
            protected: false,
        },
        MediaTime(BASE),
    )
    .unwrap()
}
fn pattern(c: u16, time: u64) -> Sample {
    test_pattern(c, MediaTime(time))
}
fn packet(f: usize, timestamp: u64) -> Vec<u8> {
    let shape = PayloadShape::new(PacketTime::N12, CHANNELS[f]).unwrap();
    let samples: Vec<_> = (0..12)
        .flat_map(|s| (0..CHANNELS[f]).map(move |c| pattern(OFFSETS[f] + c, timestamp + s)))
        .collect();
    let mut bytes = MediaHeader {
        path: Path::A,
        generation: Generation(7),
        flow: FlowId::new(42 + u32::try_from(f).unwrap()).unwrap(),
        timestamp: MediaTime(timestamp),
    }
    .encode()
    .to_vec();
    bytes.resize(shape.datagram_len(), 0);
    pack(shape, &samples, &mut bytes[16..]).unwrap();
    bytes
}
struct Event {
    cycle: u64,
    bytes: Vec<u8>,
    arrival: u128,
    path: Path,
    good: bool,
    drift: i32,
}
#[expect(
    clippy::too_many_lines,
    reason = "Sequential oracle trace construction"
)]
fn emit(
    output: &std::path::Path,
    name: &str,
    events: &[Event],
    frames: u64,
    source: bool,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let directory = output.join(name);
    fs::create_dir_all(&directory)?;
    let mut rx = receivers();
    let mut trace = format!("PROFILE {frames} {}\n", u8::from(source));
    let mut routed = 0;
    let mut unknown = 0;
    let mut refused = 0;
    let mut metadata = 0;
    let mut gated = Vec::new();
    for (id, event) in events.iter().enumerate() {
        writeln!(
            trace,
            "RX {} {} {} {} {id} {} {}",
            event.cycle,
            u8::from(event.path == Path::B),
            u8::from(event.good),
            event.arrival,
            event.drift,
            hex::encode(&event.bytes)
        )?;
        if event.bytes.len() < 8 {
            refused += 1;
            continue;
        }
        let flow = u32::from_be_bytes(event.bytes[4..8].try_into().unwrap());
        if !(42..46).contains(&flow) {
            unknown += 1;
            continue;
        }
        routed += 1;
        let mut bytes = event.bytes.clone();
        if !event.good || event.drift >= 0 || bytes.len() > 1472 {
            refused += 1;
            bytes[0] = 0xff; // Accepted-interface gating feeds the core's invalid path.
        }
        metadata += u32::from(event.drift >= 0);
        let f = usize::try_from(flow - 42).unwrap();
        gated.push((event.cycle, f, bytes, event.arrival, event.path));
    }
    writeln!(
        trace,
        "ROUTER {routed} {unknown} {refused} {metadata} {}",
        events.len()
    )?;
    for f in 0..4 {
        if source {
            tx_flow(f).send(
                MediaTime(BASE),
                u32::try_from(frames).unwrap(),
                false,
                |c, t| pattern(c.channel, t.0),
                |packet| {
                    writeln!(trace, "TX {f} {}", hex::encode(packet.datagram)).unwrap();
                },
            );
        }
    }
    if source {
        for s in 0..frames {
            for c in 0..128 {
                writeln!(trace, "SOURCE {}", pattern(c, BASE + s).get())?;
            }
        }
    }
    let mut next_rx = 0;
    for s in 0..frames {
        let time = BASE + LATENCY + s;
        while let Some((cycle, f, bytes, arrival, path)) = gated.get(next_rx) {
            if source && u128::from(*cycle) * 20 > instant(time) - instant(BASE) {
                break;
            }
            rx[*f].receive(
                bytes,
                &Arrival {
                    time: ptp(*arrival),
                    interface: *path,
                    dscp: None,
                },
            );
            next_rx += 1;
        }
        let mut values = [Sample::ZERO; 128];
        for receiver in &mut rx {
            receiver.advance(ptp(instant(time)));
            receiver.present(MediaTime(time), |sink, sample| {
                values[usize::from(sink.channel)] = sample;
            });
        }
        for (c, value) in values.iter().enumerate() {
            writeln!(
                trace,
                "SAMPLE {} {c} {time} {}",
                value.get(),
                u8::from(*value == Sample::ZERO)
            )?;
        }
    }
    // Samples are deliberately nonzero here, so the missing flag is independent of silence.
    assert!((0..frames).all(|s| (0..128).all(|c| pattern(c, BASE + s) != Sample::ZERO)));
    for (f, receiver) in rx.iter().enumerate() {
        let device = receiver.counters();
        let flow = receiver
            .flow(FlowId::new(42 + u32::try_from(f).unwrap()).unwrap())
            .unwrap()
            .counters();
        writeln!(
            trace,
            "STATUS {f} {} {} {} {} {} {} {} {} 0",
            flow.received,
            flow.duplicate,
            flow.late,
            flow.lost,
            device.invalid,
            device.unknown_flow,
            device.wrong_generation,
            device.path_mismatch
        )?;
    }
    fs::write(directory.join("trace.txt"), trace)?;
    Ok(
        json!({"name":name,"frames":frames,"source_samples":if source {frames*128} else {0},"capture_samples":frames*128,"rx_packets":events.len(),"rx_bytes":events.iter().map(|e|e.bytes.len()).sum::<usize>(),"tx_packets":if source {frames/12*4} else {0},"tx_bytes":if source {frames/12*4672} else {0},"router":{"routed":routed,"unknown":unknown,"refused":refused,"metadata":metadata}}),
    )
}
#[expect(
    clippy::too_many_lines,
    reason = "Explicit diagnostic packet fixture sequence"
)]
fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(std::env::args().nth(1).ok_or("OUTPUT directory required")?);
    fs::create_dir_all(&output)?;
    let bursts: Vec<_> = (0..BURSTS)
        .flat_map(|burst| {
            (0..4).map(move |f| Event {
                cycle: burst * 6250,
                bytes: packet(f, BASE + burst * 12),
                arrival: instant(BASE + burst * 12),
                path: Path::A,
                good: true,
                drift: -1,
            })
        })
        .collect();
    let burst = emit(&output, "paced-burst", &bursts, BURSTS * 12, true)?;
    let mut diagnostic: Vec<_> = (0..4)
        .map(|f| Event {
            cycle: 0,
            bytes: packet(f, BASE),
            arrival: instant(BASE),
            path: Path::A,
            good: true,
            drift: -1,
        })
        .collect();
    diagnostic.push(Event {
        cycle: 0,
        bytes: packet(0, BASE),
        arrival: instant(BASE),
        path: Path::A,
        good: true,
        drift: -1,
    });
    let mut wrong = packet(1, BASE + 12);
    wrong[3] = 8;
    diagnostic.push(Event {
        cycle: 0,
        bytes: wrong,
        arrival: instant(BASE + 12),
        path: Path::A,
        good: true,
        drift: -1,
    });
    diagnostic.push(Event {
        cycle: 0,
        bytes: packet(2, BASE + 12),
        arrival: instant(BASE + 12 + LATENCY) + 1,
        path: Path::A,
        good: true,
        drift: -1,
    });
    diagnostic.push(Event {
        cycle: 0,
        bytes: packet(3, BASE + 12),
        arrival: instant(BASE + 12),
        path: Path::B,
        good: true,
        drift: -1,
    });
    let mut unidentified = packet(0, BASE);
    unidentified[7] = 99;
    diagnostic.push(Event {
        cycle: 0,
        bytes: unidentified,
        arrival: instant(BASE),
        path: Path::A,
        good: true,
        drift: -1,
    });
    diagnostic.push(Event {
        cycle: 0,
        bytes: vec![0, 0, 7],
        arrival: instant(BASE),
        path: Path::A,
        good: true,
        drift: -1,
    });
    diagnostic.push(Event {
        cycle: 0,
        bytes: packet(0, BASE + 12),
        arrival: instant(BASE + 12),
        path: Path::A,
        good: true,
        drift: 24,
    });
    let mut oversized = packet(1, BASE + 12);
    oversized.resize(1473, 0);
    diagnostic.push(Event {
        cycle: 0,
        bytes: oversized,
        arrival: instant(BASE + 12),
        path: Path::A,
        good: true,
        drift: -1,
    });
    diagnostic.push(Event {
        cycle: 0,
        bytes: packet(2, BASE + 12),
        arrival: instant(BASE + 12),
        path: Path::A,
        good: false,
        drift: -1,
    });
    let diagnostics = emit(&output, "diagnostics", &diagnostic, 24, false)?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_string_pretty(
            &json!({"format_version":1,"profile":{"channels":CHANNELS,"offsets":OFFSETS,"n":12,"latency":LATENCY,"rate":96000,"clock_hz":50_000_000,"ring_slots":32,"internal":"Host cycle N12; D=0","base":BASE,"bursts":BURSTS,"duration_ms":8},"cases":[burst,diagnostics],"oracle":"real tunnel_media Receiver and TxFlow; global ChannelRef mapping; zero-loss nonzero test_pattern","limits":["Fixed elaborated four-flow profile","Accepted UDP payload interface; upstream retains a stalled packet and stable first-byte metadata","No physical MAC/PHY, DMA, board fit or sustained physical wire-rate proof"]}),
        )? + "\n",
    )?;
    println!(
        "PASS independent four-flow host N12 Rust oracle: 64 coincident bursts + routing diagnostics"
    );
    Ok(())
}
