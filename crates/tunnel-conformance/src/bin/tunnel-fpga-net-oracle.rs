//! Independent network fixtures and real Tunnel media results for fpga/net.
//! No Tunnel Ethernet parser exists: network checks below are a specification
//! oracle; only MediaHeader/pack/Receiver results claim Rust-core provenance.

use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tunnel_media::{
    Arrival, Disposition, InternalTime, MediaHeader, PayloadShape, Receiver, Sample, pack,
};
use tunnel_types::{
    DeviceId, Dscp, FlowId, FlowRx, Generation, MediaTime, PacketTime, Path, PtpTimestamp,
    SampleRate,
};

const LOCAL_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const LOCAL_IP: [u8; 4] = [192, 0, 2, 1];
const GROUP_IP: [u8; 4] = [239, 84, 0, 42];
const ARRIVAL: u128 = 1_000_000_000;

#[derive(Clone, Copy)]
struct Policy {
    flags: u8, // unicast, multicast, untagged, tagged
    vid: u16,
    port: u16,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            flags: 15,
            vid: 84,
            port: 5140,
        }
    }
}

#[derive(Clone)]
struct Case {
    name: String,
    frame: Vec<u8>,
    policy: Policy,
    fcs: bool,
    path: Path,
    arrival: u128,
    reason: u8,
}

impl Case {
    fn new(name: impl Into<String>, frame: Vec<u8>, reason: u8) -> Self {
        Self {
            name: name.into(),
            frame,
            policy: Policy::default(),
            fcs: true,
            path: Path::A,
            arrival: ARRIVAL,
            reason,
        }
    }
}

// Word-oriented end-around carry, independent of the RTL's byte clock parser.
fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0_u32;
    for pair in bytes.chunks(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !u16::try_from(sum).unwrap()
}

fn get16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}
fn set16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_be_bytes());
}
fn ip_at(bytes: &[u8]) -> usize {
    if get16(bytes, 12) == 0x8100 { 18 } else { 14 }
}

fn fix_ip(frame: &mut [u8]) {
    let start = ip_at(frame);
    let ihl = usize::from(frame[start] & 15) * 4;
    set16(frame, start + 10, 0);
    let sum = checksum(&frame[start..start + ihl]);
    set16(frame, start + 10, sum);
}

fn pseudo(ip: &[u8], udp: &[u8]) -> Vec<u8> {
    let mut bytes = ip[12..20].to_vec();
    bytes.extend_from_slice(&[0, 17]);
    bytes.extend_from_slice(&udp[4..6]);
    bytes.extend_from_slice(udp);
    bytes
}

fn fix_udp(frame: &mut [u8]) {
    let start = ip_at(frame);
    let udp_start = start + usize::from(frame[start] & 15) * 4;
    let length = usize::from(get16(frame, udp_start + 4));
    set16(frame, udp_start + 6, 0);
    let sum = checksum(&pseudo(
        &frame[start..],
        &frame[udp_start..udp_start + length],
    ));
    set16(frame, udp_start + 6, if sum == 0 { 0xffff } else { sum });
}

fn frame(payload: &[u8], vlan: Option<u16>, nonzero_checksum: bool, multicast: bool) -> Vec<u8> {
    let mut bytes = if multicast {
        vec![1, 0, 0x5e, 0x54, 0, 42]
    } else {
        LOCAL_MAC.to_vec()
    };
    bytes.extend_from_slice(&[2, 0, 0, 0, 0, 2]);
    if let Some(tci) = vlan {
        bytes.extend_from_slice(&[0x81, 0]);
        bytes.extend_from_slice(&tci.to_be_bytes());
    }
    bytes.extend_from_slice(&[8, 0]);
    let ip_start = bytes.len();
    bytes.extend_from_slice(&[0x45, 0x88, 0, 0, 0x12, 0x34, 0x40, 0, 64, 17, 0, 0]);
    bytes.extend_from_slice(&[192, 0, 2, 2]);
    bytes.extend_from_slice(if multicast { &GROUP_IP } else { &LOCAL_IP });
    set16(
        &mut bytes,
        ip_start + 2,
        u16::try_from(28 + payload.len()).unwrap(),
    );
    let udp_start = bytes.len();
    bytes.extend_from_slice(&[0x14, 0x14, 0x14, 0x14, 0, 0, 0, 0]);
    set16(
        &mut bytes,
        udp_start + 4,
        u16::try_from(8 + payload.len()).unwrap(),
    );
    bytes.extend_from_slice(payload);
    fix_ip(&mut bytes);
    if nonzero_checksum {
        fix_udp(&mut bytes);
    }
    bytes.resize(bytes.len().max(60), 0);
    bytes
}

fn media() -> Vec<u8> {
    let shape = PayloadShape::new(PacketTime::N3, 2).unwrap();
    let mut bytes = vec![0; shape.datagram_len()];
    bytes[..16].copy_from_slice(
        &MediaHeader {
            path: Path::A,
            generation: Generation(7),
            flow: FlowId::new(42).unwrap(),
            timestamp: MediaTime(96_000),
        }
        .encode(),
    );
    let samples = [0x0012_3456, -0x0012_3456, 1, -1, 0x007f_ffff, -0x0080_0000]
        .map(|sample| Sample::new(sample).unwrap());
    pack(shape, &samples, &mut bytes[16..]).unwrap();
    assert_eq!(
        hex::encode(&bytes),
        "000000070000002a0000000000017700123456edcbaa000001ffffff7fffff800000"
    );
    bytes
}

fn downstream(payload: &[u8], path: Path, arrival: u128, dscp: u8) -> (u8, u64) {
    let mut receiver = Receiver::new(
        SampleRate::Hz96000,
        InternalTime::Hardware(Duration::ZERO),
        48,
    );
    receiver
        .commit(
            &FlowRx {
                id: FlowId::new(42).unwrap(),
                generation: Generation(7),
                packet_time: PacketTime::N3,
                channel_count: 2,
                map: vec![],
                declared_latency: 16,
                sender: DeviceId([2; 8]),
                group_a: None,
                group_b: None,
                protect: None,
            },
            MediaTime(96_000),
        )
        .unwrap();
    let disposition = receiver.receive(
        payload,
        &Arrival {
            interface: path,
            time: PtpTimestamp::from_nanos(arrival).unwrap(),
            dscp: Some(Dscp::new(dscp).unwrap()),
        },
    );
    let code = match disposition {
        Disposition::Accepted => 0,
        Disposition::UnknownFlow => 1,
        Disposition::WrongGeneration => 2,
        Disposition::Invalid(_) => 3,
        Disposition::Late => 4,
        Disposition::Duplicate => 5,
    };
    (code, receiver.counters().path_mismatch)
}

// Full-frame slice parser. It has no byte-stream or queue state shared with RTL.
fn network(case: &Case) -> Result<&[u8], u8> {
    let bytes = &case.frame;
    if !case.fcs {
        return Err(1);
    }
    if bytes.len() < 60 {
        return Err(2);
    }
    let vlan = get16(bytes, 12) == 0x8100;
    let start = if vlan { 18 } else { 14 };
    if bytes.len() > if vlan { 1518 } else { 1514 } {
        return Err(2);
    }
    if get16(bytes, start - 2) != 0x0800 {
        return Err(3);
    }
    let vid = if vlan { get16(bytes, 14) & 0x0fff } else { 0 };
    if (vlan && (case.policy.flags & 8 == 0 || vid == 4095 || vid != case.policy.vid))
        || (!vlan && case.policy.flags & 4 == 0)
    {
        return Err(4);
    }
    let ip = &bytes[start..];
    let unicast = case.policy.flags & 1 != 0 && bytes[..6] == LOCAL_MAC && ip[16..20] == LOCAL_IP;
    let multicast = case.policy.flags & 2 != 0
        && ip[16..20] == GROUP_IP
        && bytes[..6] == [1, 0, 0x5e, 0x54, 0, 42];
    if !(unicast || multicast) {
        return Err(5);
    }
    if ip[0] != 0x45 || ip[9] != 17 || ip[8] == 0 || get16(ip, 6) & 0x8000 != 0 {
        return Err(6);
    }
    if get16(ip, 6) & 0x3fff != 0 {
        return Err(7);
    }
    if checksum(&ip[..20]) != 0 {
        return Err(8);
    }
    let length = usize::from(get16(ip, 2));
    let expected = start + length;
    if !(28..=1500).contains(&length)
        || bytes.len() < expected.max(60)
        || bytes.len() > expected.max(if vlan { 64 } else { 60 })
    {
        return Err(2);
    }
    let udp = &ip[20..length];
    if get16(udp, 2) != case.policy.port {
        return Err(9);
    }
    if usize::from(get16(udp, 4)) != udp.len() || udp.len() < 8 {
        return Err(10);
    }
    if get16(udp, 6) != 0 && checksum(&pseudo(ip, udp)) != 0 {
        return Err(11);
    }
    Ok(&udp[8..])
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
            op => panic!("unknown official header vector operation {op}"),
        }
    }
    vectors.len()
}

#[allow(clippy::too_many_lines)] // Keep the named, reviewed fixture corpus together.
fn cases() -> Vec<Case> {
    let payload = media();
    let good = frame(&payload, None, true, false);
    let mut cases = vec![
        Case::new("media-good", good.clone(), 0),
        Case::new("media-udp-zero", frame(&payload, None, false, false), 0),
        Case::new("media-vlan", frame(&payload, Some(84), true, false), 0),
        Case::new("media-multicast", frame(&payload, Some(84), true, true), 0),
    ];
    for length in [
        0, 1, 2, 15, 16, 17, 18, 19, 33, 35, 46, 47, 1456, 1471, 1472,
    ] {
        for vlan in [None, Some(84)] {
            for nonzero in [false, true] {
                let data: Vec<_> = (0..length)
                    .map(|i| u8::try_from((i * 37 + 17) & 255).unwrap())
                    .collect();
                cases.push(Case::new(
                    format!(
                        "length-{length}-vlan-{}-checksum-{}",
                        vlan.is_some(),
                        nonzero
                    ),
                    frame(&data, vlan, nonzero, false),
                    0,
                ));
            }
        }
    }
    for flags in [0, 1, 2, 3, 0x40, 0xfe, 0xff] {
        let mut data = payload.clone();
        data[1] = flags;
        cases.push(Case::new(
            format!("media-reserved-flags-{flags}"),
            frame(&data, None, true, false),
            0,
        ));
    }
    for (name, data) in [
        ("short-before-kind", vec![0x11; 15]),
        ("version-before-type-and-flow", {
            let mut b = payload.clone();
            b[0] = 0x11;
            b[4..8].fill(0);
            b
        }),
        ("type-before-flow", {
            let mut b = payload.clone();
            b[0] = 1;
            b[4..8].fill(0);
            b
        }),
        ("unknown-before-generation-and-length", {
            let mut b = payload[..16].to_vec();
            b[7] = 43;
            b[3] = 8;
            b
        }),
        ("zero-flow-before-generation", {
            let mut b = payload[..16].to_vec();
            b[4..8].fill(0);
            b[3] = 8;
            b
        }),
        ("generation-before-length", {
            let mut b = payload[..16].to_vec();
            b[3] = 8;
            b
        }),
        ("generation-before-alignment", {
            let mut b = payload.clone();
            b[3] = 8;
            b[15] += 1;
            b
        }),
        ("aligned-length-wrong", payload[..33].to_vec()),
        ("misaligned-before-length", {
            let mut b = payload[..16].to_vec();
            b[15] += 1;
            b
        }),
    ] {
        cases.push(Case::new(name, frame(&data, None, true, false), 0));
    }
    let mut late = Case::new("media-late", good.clone(), 0);
    late.arrival += 166_668;
    cases.push(late);
    let mut early = Case::new("media-early", good.clone(), 0);
    early.arrival -= 31_251;
    cases.push(early);
    let mut deadline = Case::new("media-at-deadline", good.clone(), 0);
    deadline.arrival += 166_667;
    cases.push(deadline);
    let mut mismatch = Case::new("interface-path-mismatch", good.clone(), 0);
    mismatch.path = Path::B;
    cases.push(mismatch);
    for (name, offset, value, reason, repair) in [
        ("foreign-mac", 5, 3, 5, false),
        ("broadcast-mac", 0, 255, 5, false),
        ("foreign-ip", 33, 3, 5, true),
        ("wrong-ethertype", 13, 0xdd, 3, false),
        ("pause-ethertype", 12, 0x88, 3, false),
        ("ipv6-version", 14, 0x65, 6, true),
        ("ihl-too-small", 14, 0x44, 6, false),
        ("ihl-zero", 14, 0x40, 6, false),
        ("protocol-tcp", 23, 6, 6, true),
        ("ttl-zero", 22, 0, 6, true),
        ("reserved-ip-flag", 20, 0x80, 6, true),
        ("first-fragment", 20, 0x60, 7, true),
        ("fragment-offset", 21, 1, 7, true),
        ("ip-header-checksum", 24, 0, 8, false),
        ("wrong-port", 37, 0x15, 9, false),
        ("udp-checksum-high", 40, 0, 11, false),
        ("udp-checksum-low", 41, 0, 11, false),
        ("udp-body-corrupt", 75, 1, 11, false),
        ("ip-header-bit-corrupt", 18, 0x13, 8, false),
    ] {
        let mut bytes = good.clone();
        bytes[offset] = value;
        if repair {
            fix_ip(&mut bytes);
        }
        cases.push(Case::new(name, bytes, reason));
    }
    for ihl in 6..=15 {
        let mut bytes = good.clone();
        bytes.splice(34..34, vec![1; (ihl - 5) * 4]);
        bytes[14] = 0x40 | u8::try_from(ihl).unwrap();
        let total = get16(&bytes, 16) + u16::try_from((ihl - 5) * 4).unwrap();
        set16(&mut bytes, 16, total);
        fix_ip(&mut bytes);
        cases.push(Case::new(format!("ipv4-options-ihl-{ihl}"), bytes, 6));
    }
    for flags in [0, 0x40] {
        let mut bytes = good.clone();
        bytes[20] = flags;
        fix_ip(&mut bytes);
        cases.push(Case::new(format!("df-{flags}"), bytes, 0));
    }
    for tos in [0, 1, 3, 0x88, 0xfc, 0xff] {
        let mut bytes = good.clone();
        bytes[15] = tos;
        fix_ip(&mut bytes);
        cases.push(Case::new(format!("tos-{tos}"), bytes, 0));
    }
    for ttl in [1, 63, 64, 255] {
        let mut bytes = good.clone();
        bytes[22] = ttl;
        fix_ip(&mut bytes);
        cases.push(Case::new(format!("ttl-{ttl}"), bytes, 0));
    }
    for source in [[0, 0, 0, 0], [198, 51, 100, 255], [255, 255, 255, 255]] {
        let mut bytes = good.clone();
        bytes[26..30].copy_from_slice(&source);
        fix_ip(&mut bytes);
        fix_udp(&mut bytes);
        cases.push(Case::new(
            format!("source-ip-{}", hex::encode(source)),
            bytes,
            0,
        ));
    }
    for port in [0, 1, 5140, 65535] {
        let mut bytes = good.clone();
        set16(&mut bytes, 34, port);
        fix_udp(&mut bytes);
        cases.push(Case::new(format!("source-port-{port}"), bytes, 0));
    }
    let mut custom = good.clone();
    set16(&mut custom, 36, 6000);
    fix_udp(&mut custom);
    let mut custom_case = Case::new("configured-media-port", custom, 0);
    custom_case.policy.port = 6000;
    cases.push(custom_case);
    for ip_length in [0, 19, 20, 27, 28, 61, 63, 1501, 65535] {
        let mut bytes = good.clone();
        set16(&mut bytes, 16, ip_length);
        fix_ip(&mut bytes);
        cases.push(Case::new(format!("ip-length-{ip_length}"), bytes, 2));
    }
    for udp_length in [0, 1, 7, 8, 41, 43, 65535] {
        let mut bytes = good.clone();
        set16(&mut bytes, 38, udp_length);
        cases.push(Case::new(format!("udp-length-{udp_length}"), bytes, 10));
    }
    for length in 1..good.len() {
        cases.push(Case::new(
            format!("truncated-{length}"),
            good[..length].to_vec(),
            2,
        ));
    }
    for length in [77, 1514, 1515, 1518, 1519, 1600, 4096] {
        let mut bytes = good.clone();
        bytes.resize(length, 0);
        cases.push(Case::new(
            format!("trailing-or-oversize-{length}"),
            bytes,
            2,
        ));
    }
    for length in [60, 61, 62, 63, 64, 65] {
        let mut bytes = frame(&[1], Some(84), true, false);
        bytes.resize(length, 0xa5);
        cases.push(Case::new(
            format!("vlan-padding-{length}"),
            bytes,
            if length <= 64 { 0 } else { 2 },
        ));
    }
    for tci in [0, 1, 83, 84, 4094, 4095, 0x1054, 0xe054, 0xf054] {
        let reason = if tci & 4095 == 84 { 0 } else { 4 };
        cases.push(Case::new(
            format!("vlan-tci-{tci}"),
            frame(&payload, Some(tci), true, false),
            reason,
        ));
    }
    for vid in [0, 1, 4094] {
        let mut case = Case::new(
            format!("configured-vid-{vid}"),
            frame(&payload, Some(vid), true, false),
            0,
        );
        case.policy.vid = vid;
        cases.push(case);
    }
    for (name, flags, vlan, multicast, reason) in [
        ("tagged-disabled", 7, Some(84), false, 4),
        ("untagged-disabled", 11, None, false, 4),
        ("unicast-disabled", 14, None, false, 5),
        ("multicast-disabled", 13, None, true, 5),
    ] {
        let mut case = Case::new(name, frame(&payload, vlan, true, multicast), reason);
        case.policy.flags = flags;
        cases.push(case);
    }
    let mut double = frame(&payload, Some(84), true, false);
    double.splice(16..16, [0x81, 0, 0, 84]);
    cases.push(Case::new("double-vlan", double, 3));
    let mut service = frame(&payload, Some(84), true, false);
    service[12..14].copy_from_slice(&[0x88, 0xa8]);
    cases.push(Case::new("service-vlan", service, 3));
    let mut wrong_mapping = frame(&payload, None, true, true);
    wrong_mapping[5] ^= 1;
    cases.push(Case::new("multicast-wrong-mapping", wrong_mapping, 5));
    let mut wrong_group = frame(&payload, None, true, true);
    wrong_group[33] ^= 1;
    fix_ip(&mut wrong_group);
    cases.push(Case::new("multicast-not-joined", wrong_group, 5));
    let mut mac_ip_mix = good.clone();
    mac_ip_mix[..6].copy_from_slice(&[1, 0, 0x5e, 0x54, 0, 42]);
    cases.push(Case::new("unicast-ip-multicast-mac", mac_ip_mix, 5));
    let mut bad_fcs = Case::new("bad-fcs-last-beat", good.clone(), 1);
    bad_fcs.fcs = false;
    cases.push(bad_fcs);
    let mut bad_fcs_priority = Case::new("fcs-before-bad-port", good.clone(), 1);
    bad_fcs_priority.fcs = false;
    bad_fcs_priority.frame[37] = 0;
    cases.push(bad_fcs_priority);
    // A mathematical zero must be transmitted as 0xffff, not checksum absent.
    let mut zero_sum = frame(&[0, 0], None, false, false);
    let correction = checksum(&pseudo(&zero_sum[14..], &zero_sum[34..44]));
    set16(&mut zero_sum, 42, correction);
    fix_udp(&mut zero_sum);
    assert_eq!(get16(&zero_sum, 40), 0xffff);
    cases.push(Case::new("udp-computed-zero-as-ffff", zero_sum, 0));
    let mut high_arrival = Case::new("arrival-high-80", good.clone(), 0);
    high_arrival.arrival = (1_u128 << 72) + ARRIVAL;
    cases.push(high_arrival);
    // Deterministic varied lengths and values exercise accumulation and carry.
    let mut random = 0x6130_0a08_u32;
    for index in 0..128 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let length = usize::try_from(random % 1473).unwrap();
        let bytes: Vec<u8> = (0..length)
            .map(|_| {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                random.to_be_bytes()[0]
            })
            .collect();
        cases.push(Case::new(
            format!("varied-{index}"),
            frame(
                &bytes,
                if index % 2 == 0 { None } else { Some(84) },
                true,
                index % 3 == 0,
            ),
            0,
        ));
    }
    cases
}

fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("usage: tunnel-fpga-net-oracle OUTPUT_DIRECTORY")?,
    );
    fs::create_dir_all(&output)?;
    let official_count = official_headers();
    // RFC 1071 section 3 and a fixed IPv4 header independently anchor checksum.
    assert_eq!(checksum(&hex::decode("0001f203f4f5f6f7")?), 0x220d);
    assert_eq!(
        checksum(&hex::decode("45000073000040004011b861c0a80001c0a800c7")?),
        0
    );
    let cases = cases();
    let mut trace = String::new();
    let mut accepted = 0;
    let mut payload_bytes = 0;
    let mut empty = 0;
    let mut manifest_cases = vec![];
    for (index, case) in cases.iter().enumerate() {
        let result = network(case);
        assert_eq!(
            result.as_ref().err().copied().unwrap_or(0),
            case.reason,
            "independent network fixture {}",
            case.name
        );
        let (payload, disposition, mismatch, dscp) = if let Ok(payload) = result {
            accepted += 1;
            payload_bytes += payload.len();
            empty += usize::from(payload.is_empty());
            let dscp = case.frame[ip_at(&case.frame) + 1] >> 2;
            let (disposition, mismatch) = downstream(payload, case.path, case.arrival, dscp);
            (hex::encode(payload), disposition, mismatch, dscp)
        } else {
            (String::new(), 255, 0, 0)
        };
        writeln!(
            trace,
            "CASE {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
            case.name,
            index + 1,
            case.policy.flags,
            case.policy.vid,
            case.policy.port,
            u8::from(case.fcs),
            u8::from(case.path == Path::B),
            case.arrival & u128::from(u64::MAX),
            case.reason,
            disposition,
            mismatch,
            dscp,
            hex::encode(&case.frame),
            if payload.is_empty() { "-" } else { &payload },
            if case.reason == 0 {
                (payload.len() / 2).to_string()
            } else {
                "0".into()
            },
            case.arrival >> 64
        )?;
        manifest_cases.push(json!({ "name": case.name, "network_reject": case.reason,
            "media_disposition": disposition, "frame_bytes": case.frame.len(), "payload_bytes": payload.len()/2 }));
    }
    fs::write(output.join("trace.txt"), trace)?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_string_pretty(&json!({
            "official_header_vectors": official_count, "known_checksum_vectors": 2,
            "cases": manifest_cases, "accepted": accepted, "rejected": cases.len()-accepted,
            "payload_bytes": payload_bytes, "empty_packets": empty,
            "network_provenance": "independent specification parser; no Rust Tunnel Ethernet parser exists",
            "media_provenance": "real MediaHeader, PayloadShape, pack, Receiver::receive",
        }))?,
    )?;
    println!(
        "PASS oracle cases={} accepted={accepted} rejected={} payload_bytes={payload_bytes} empty={empty} official_headers={official_count} checksum_vectors=2",
        cases.len(),
        cases.len() - accepted
    );
    Ok(())
}
