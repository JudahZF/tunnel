//! Independent Ethernet TX frames using the real Tunnel media encoding APIs.

use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};
use tunnel_media::{MediaHeader, PayloadShape, Sample, pack};
use tunnel_types::{FlowId, Generation, MediaTime, PacketTime, Path};

#[derive(Clone, Copy)]
struct Config {
    src_mac: u64,
    dst_mac: u64,
    src_ip: u32,
    dst_ip: u32,
    src_port: u16,
    dst_port: u16,
    dscp: u8,
    multicast: bool,
    zero: bool,
    tagged: bool,
    tci: u16,
    path: Path,
    epoch: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            src_mac: 0x0200_0000_0002,
            dst_mac: 0x0200_0000_0001,
            src_ip: 0xc000_0202,
            dst_ip: 0xc000_0201,
            src_port: 5140,
            dst_port: 5140,
            dscp: 34,
            multicast: false,
            zero: false,
            tagged: false,
            tci: 84,
            path: Path::A,
            epoch: 7,
        }
    }
}

// Wide word sum, folded after accumulation; independent of the byte-clock RTL.
fn checksum(bytes: &[u8]) -> u16 {
    let mut sum: u64 = bytes
        .chunks(2)
        .map(|pair| u64::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !u16::try_from(sum).unwrap()
}

fn frame(config: Config, payload: &[u8], id: u32) -> Vec<u8> {
    assert!(payload.len() <= 1472);
    let mut bytes = config.dst_mac.to_be_bytes()[2..].to_vec();
    bytes.extend_from_slice(&config.src_mac.to_be_bytes()[2..]);
    if config.tagged {
        bytes.extend_from_slice(&[0x81, 0]);
        bytes.extend_from_slice(&config.tci.to_be_bytes());
    }
    bytes.extend_from_slice(&[8, 0]);
    let ip = bytes.len();
    bytes.extend_from_slice(&[0x45, config.dscp << 2]);
    bytes.extend_from_slice(&u16::try_from(28 + payload.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(&id.to_be_bytes()[2..]);
    bytes.extend_from_slice(&[0x40, 0, if config.multicast { 1 } else { 64 }, 17, 0, 0]);
    bytes.extend_from_slice(&config.src_ip.to_be_bytes());
    bytes.extend_from_slice(&config.dst_ip.to_be_bytes());
    let ip_checksum = checksum(&bytes[ip..]);
    bytes[ip + 10..ip + 12].copy_from_slice(&ip_checksum.to_be_bytes());
    let udp = bytes.len();
    bytes.extend_from_slice(&config.src_port.to_be_bytes());
    bytes.extend_from_slice(&config.dst_port.to_be_bytes());
    let length = u16::try_from(8 + payload.len()).unwrap();
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(payload);
    if !config.zero {
        let mut pseudo = bytes[ip + 12..ip + 20].to_vec();
        pseudo.extend_from_slice(&[0, 17]);
        pseudo.extend_from_slice(&length.to_be_bytes());
        pseudo.extend_from_slice(&bytes[udp..]);
        let sum = checksum(&pseudo);
        bytes[udp + 6..udp + 8]
            .copy_from_slice(&(if sum == 0 { 0xffff } else { sum }).to_be_bytes());
    }
    bytes.resize(bytes.len().max(60), 0);
    bytes
}

fn header_from(value: &Value) -> MediaHeader {
    MediaHeader {
        path: if value["path"] == "a" {
            Path::A
        } else {
            Path::B
        },
        generation: Generation(u16::try_from(value["generation"].as_u64().unwrap()).unwrap()),
        flow: FlowId::new(u32::try_from(value["flow_id"].as_u64().unwrap()).unwrap()).unwrap(),
        timestamp: MediaTime(value["timestamp"].as_u64().unwrap()),
    }
}

fn official_headers() -> usize {
    let file: Value =
        serde_json::from_str(include_str!("../../../../spec/vectors/media-header.json")).unwrap();
    let vectors = file["vectors"].as_array().unwrap();
    for vector in vectors {
        match vector["op"].as_str().unwrap() {
            "encode" => assert_eq!(
                hex::encode(header_from(&vector["inputs"]).encode()),
                vector["expected"]["header_hex"].as_str().unwrap()
            ),
            "decode" => {
                let bytes = hex::decode(vector["inputs"]["header_hex"].as_str().unwrap()).unwrap();
                let decoded = MediaHeader::decode(&bytes);
                if let Some(error) = vector["expected"]["error"].as_str() {
                    assert_eq!(decoded.unwrap_err().code(), error);
                } else {
                    assert_eq!(decoded.unwrap(), header_from(&vector["expected"]));
                }
            }
            op => panic!("unknown header operation {op}"),
        }
    }
    vectors.len()
}

fn media(channels: u16, time: u64) -> (Vec<u8>, Vec<i32>) {
    let shape = PayloadShape::new(PacketTime::N3, channels).unwrap();
    let values: Vec<_> = (0..shape.samples())
        .map(|index| [0x0012_3456, -0x0012_3456, 1, -1, 0x007f_ffff, -0x0080_0000][index % 6])
        .collect();
    let samples: Vec<_> = values
        .iter()
        .map(|&value| Sample::new(value).unwrap())
        .collect();
    let mut data = vec![0; shape.datagram_len()];
    data[..16].copy_from_slice(
        &MediaHeader {
            path: Path::A,
            generation: Generation(7),
            flow: FlowId::new(42).unwrap(),
            timestamp: MediaTime(time),
        }
        .encode(),
    );
    pack(shape, &samples, &mut data[16..]).unwrap();
    (data, values)
}

struct Case {
    name: String,
    config: Config,
    payload: Vec<u8>,
}

fn cases() -> Vec<Case> {
    let mut cases = vec![];
    for length in [
        0, 1, 2, 3, 15, 16, 17, 18, 19, 33, 34, 45, 46, 47, 1456, 1471, 1472,
    ] {
        for tagged in [false, true] {
            for zero in [false, true] {
                for multicast in [false, true] {
                    let mut config = Config {
                        multicast,
                        zero,
                        tagged,
                        ..Config::default()
                    };
                    if multicast {
                        config.dst_ip = 0xef_d4_80_2a;
                        config.dst_mac = 0x0100_5e54_802a;
                    }
                    cases.push(Case {
                        name: format!("length-{length}-tag-{tagged}-zero-{zero}-group-{multicast}"),
                        config,
                        payload: (0..length)
                            .map(|i| u8::try_from((i * 37 + 17) & 255).unwrap())
                            .collect(),
                    });
                }
            }
        }
    }
    for dscp in [0, 1, 34, 63] {
        for port in [1, 6000, 65535] {
            cases.push(Case {
                name: format!("dscp-{dscp}-port-{port}"),
                config: Config {
                    dscp,
                    src_port: port,
                    dst_port: port,
                    path: Path::B,
                    epoch: 0xfedc_ba98,
                    tci: 0xf054,
                    tagged: true,
                    ..Config::default()
                },
                payload: media(2, 96_000).0,
            });
        }
    }
    // Mathematical zero in UDP's complement is represented by all ones.
    let config = Config::default();
    let mut pseudo = config.src_ip.to_be_bytes().to_vec();
    pseudo.extend_from_slice(&config.dst_ip.to_be_bytes());
    pseudo.extend_from_slice(&[0, 17, 0, 10]);
    pseudo.extend_from_slice(&config.src_port.to_be_bytes());
    pseudo.extend_from_slice(&config.dst_port.to_be_bytes());
    pseudo.extend_from_slice(&[0, 10, 0, 0, 0, 0]);
    let correction = checksum(&pseudo).to_be_bytes().to_vec();
    let bytes = frame(config, &correction, 1);
    assert_eq!(&bytes[40..42], &[255, 255]);
    cases.push(Case {
        name: "computed-zero-ffff".into(),
        config,
        payload: correction,
    });
    let mut random = 0x6130_0a08_u32;
    for index in 0..128 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let length = usize::try_from(random % 1473).unwrap();
        let payload = (0..length)
            .map(|_| {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                random.to_be_bytes()[0]
            })
            .collect();
        cases.push(Case {
            name: format!("varied-{index}"),
            config: Config {
                tagged: index % 2 == 1,
                ..config
            },
            payload,
        });
    }
    for value in [0, 255] {
        cases.push(Case {
            name: format!("maximum-repeated-{value}"),
            config,
            payload: vec![value; 1472],
        });
    }
    cases.push(Case {
        name: "media-c2".into(),
        config,
        payload: media(2, 96_000).0,
    });
    cases
}

fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("usage: tunnel-fpga-net-tx-oracle OUTPUT_DIRECTORY")?,
    );
    fs::create_dir_all(&output)?;
    let official = official_headers();
    // RFC 1071 section 3: fixed octets and independently published folded sum.
    assert_eq!(checksum(&hex::decode("0001f203f4f5f6f7")?), 0x220d);
    assert_eq!(
        checksum(&hex::decode("45000073000040004011b861c0a80001c0a800c7")?),
        0
    );
    let cases = cases();
    let mut trace = String::new();
    let mut manifest = vec![];
    for (index, case) in cases.iter().enumerate() {
        let c = case.config;
        let id = 0xdead_0000 + u32::try_from(index).unwrap();
        let time = (1_u128 << 72) + 1_000_000_000 + u128::try_from(index).unwrap();
        let bytes = frame(c, &case.payload, id);
        writeln!(
            trace,
            "{} {id} {} {} {:x} {:x} {:x} {:x} {} {} {} {} {} {} {} {} {} {} {}",
            case.name,
            time & u128::from(u64::MAX),
            time >> 64,
            c.src_mac,
            c.dst_mac,
            c.src_ip,
            c.dst_ip,
            c.src_port,
            c.dst_port,
            c.dscp,
            u8::from(c.multicast),
            u8::from(c.zero),
            u8::from(c.tagged),
            c.tci,
            u8::from(c.path == Path::B),
            c.epoch,
            if case.payload.is_empty() {
                "-".into()
            } else {
                hex::encode(&case.payload)
            },
            hex::encode(&bytes)
        )?;
        manifest.push(
            json!({"name":case.name,"payload_bytes":case.payload.len(),"frame_bytes":bytes.len()}),
        );
    }
    fs::write(output.join("trace.txt"), trace)?;
    let mut composition = String::new();
    for channels in [2, 128] {
        for index in 0..32_u32 {
            let time = 96_000 + 3 * u64::from(index);
            let (data, samples) = media(channels, time);
            writeln!(
                composition,
                "{channels} {index} {time} {} {} {}",
                hex::encode(&data),
                hex::encode(frame(Config::default(), &data, index)),
                samples
                    .iter()
                    .map(i32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
        }
    }
    fs::write(output.join("composition.txt"), composition)?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_string_pretty(&json!({
            "pass":true,"cases":manifest,"official_header_vectors":official,"checksum_anchors":2,
            "composition_packets_per_profile":32,"composition_channels":[2,128],
            "payload_bytes":cases.iter().map(|case|case.payload.len()).sum::<usize>(),
            "frame_bytes":cases.iter().enumerate().map(|(i,case)|frame(case.config,&case.payload,u32::try_from(i).unwrap()).len()).sum::<usize>()
        }))? + "\n",
    )?;
    println!(
        "PASS oracle cases={} official_headers={official} checksum_anchors=2 composition_packets=64",
        cases.len()
    );
    Ok(())
}
