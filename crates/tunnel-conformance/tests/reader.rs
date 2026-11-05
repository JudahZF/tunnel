//! An independent reader of the committed vector files (vectors/README.md
//! section 2.3). It parses each file as plain JSON, checks the format rules
//! of section 2, and runs every vector through Tunnel core from its JSON
//! inputs alone: encode and decode, seal and verify, and every error case.
//! It shares no code with the generator, so a vector that leaves out an
//! input (VEC-08) or writes a value in the wrong form fails here.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;

use serde_json::{Value, json};
use tunnel_conformance::VECTOR_DIR;
use tunnel_core::control::{
    AdoptAad, AdoptError, AdoptKey, AdoptSecret, AdoptionKey, BodyError, Header, Membership,
    Message, OpenError, X25519Public, X25519Secret, open, seal,
};
use tunnel_core::media::{
    HeaderError, MediaHeader, MergeArrival, MergeInput, PayloadError, PayloadShape, Sample,
    ab_merge, pack, pack_test_pattern, unpack,
};
use tunnel_core::product::{
    AckBody, Body, Config, Datagram, Envelope, LaneKey, Location, LookupResult, Namespace, Output,
    Partial, ProductChannel, SessionId, seal_message,
};
use tunnel_core::ptp::{
    Announce, AnnounceError, ClockDataSet, ClockQuality, Correction, Flags, PortIdentity,
    TunnelTlv, VERSION_PTP, seal_announce, verify_announce,
};
use tunnel_core::routing::{
    Allocator, DeviceProfile, PlanError, RouteSet, Topology, check_routes, plan_tables,
};
use tunnel_core::types::constants::{CONTROL_PORT, PRODUCT_PORT};
use tunnel_core::types::{
    Capabilities, ChannelRef, ControlAddresses, DeviceAddresses, DeviceId, EndpointDecl,
    EndpointId, EndpointKind, Epoch, FlowId, Generation, Instant, Interface, LatencyClass,
    MediaTime, MulticastRange, PacketTime, Path as MediaPath, PtpTimestamp, RequestId, Route,
    SampleRate, SenderId, SystemConfig, SystemId, SystemKey, cbor,
};

const SETS: [&str; 9] = [
    "media-header",
    "payload-packing",
    "media-time",
    "announce-tlv",
    "control-envelope",
    "adoption",
    "product-channel",
    "flow-building",
    "ab-merge",
];

// ------------------------------------------------------------------ JSON access

fn read(set: &str) -> String {
    fs::read_to_string(Path::new(VECTOR_DIR).join(format!("{set}.json")))
        .unwrap_or_else(|error| panic!("{set}.json: {error}"))
}

/// Typed access to the members of a JSON object. A missing or mistyped
/// member is a broken vector, so it panics with the key.
trait Json {
    fn member(&self, key: &str) -> &Value;
    fn int<T: TryFrom<u64>>(&self, key: &str) -> T;
    fn signed<T: TryFrom<i64>>(&self, key: &str) -> T;
    fn text(&self, key: &str) -> &str;
    fn flag(&self, key: &str) -> bool;
    fn list(&self, key: &str) -> &[Value];
    fn bytes(&self, key: &str) -> Vec<u8>;
    fn fixed<const N: usize>(&self, key: &str) -> [u8; N];
    fn optional<const N: usize>(&self, key: &str) -> Option<[u8; N]>;
    fn rate(&self, key: &str) -> SampleRate;
    fn packet_time(&self, key: &str) -> PacketTime;
    fn addr(&self, key: &str) -> SocketAddrV4;
}

impl Json for Value {
    fn member(&self, key: &str) -> &Value {
        self.get(key)
            .unwrap_or_else(|| panic!("no member `{key}` in {self}"))
    }

    fn int<T: TryFrom<u64>>(&self, key: &str) -> T {
        self.member(key)
            .as_u64()
            .and_then(|value| T::try_from(value).ok())
            .unwrap_or_else(|| panic!("`{key}` is not an integer of its range"))
    }

    fn signed<T: TryFrom<i64>>(&self, key: &str) -> T {
        self.member(key)
            .as_i64()
            .and_then(|value| T::try_from(value).ok())
            .unwrap_or_else(|| panic!("`{key}` is not an integer of its range"))
    }

    fn text(&self, key: &str) -> &str {
        self.member(key)
            .as_str()
            .unwrap_or_else(|| panic!("`{key}` is not a string"))
    }

    fn flag(&self, key: &str) -> bool {
        self.member(key)
            .as_bool()
            .unwrap_or_else(|| panic!("`{key}` is not a bool"))
    }

    fn list(&self, key: &str) -> &[Value] {
        self.member(key)
            .as_array()
            .unwrap_or_else(|| panic!("`{key}` is not an array"))
    }

    fn bytes(&self, key: &str) -> Vec<u8> {
        hex::decode(self.text(key)).unwrap_or_else(|_| panic!("`{key}` is not hex"))
    }

    fn fixed<const N: usize>(&self, key: &str) -> [u8; N] {
        self.bytes(key)
            .try_into()
            .unwrap_or_else(|_| panic!("`{key}` is not {N} bytes"))
    }

    fn optional<const N: usize>(&self, key: &str) -> Option<[u8; N]> {
        (!self.member(key).is_null()).then(|| self.fixed(key))
    }

    fn rate(&self, key: &str) -> SampleRate {
        SampleRate::from_hz(self.int(key)).unwrap_or_else(|| panic!("`{key}` is not a rate"))
    }

    fn packet_time(&self, key: &str) -> PacketTime {
        PacketTime::from_samples(self.int(key))
            .unwrap_or_else(|| panic!("`{key}` is not a packet time"))
    }

    fn addr(&self, key: &str) -> SocketAddrV4 {
        socket_addr(self.member(key))
    }
}

fn socket_addr(value: &Value) -> SocketAddrV4 {
    value
        .as_str()
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| panic!("{value} is not a.b.c.d:port"))
}

/// An `a.b.c.d/len` string (VEC-05).
fn subnet(value: &Value) -> (Ipv4Addr, u8) {
    value
        .as_str()
        .and_then(|text| text.split_once('/'))
        .and_then(|(address, len)| Some((address.parse().ok()?, len.parse().ok()?)))
        .unwrap_or_else(|| panic!("{value} is not a.b.c.d/len"))
}

fn error(code: &str) -> Value {
    json!({ "error": code })
}

fn outcome(result: Result<Value, &str>) -> Value {
    result.unwrap_or_else(error)
}

/// `expected` without the `_edn` keys, which are for people only (VEC-06).
fn without_edn(value: &Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .iter()
                .filter(|(key, _)| !key.ends_with("_edn"))
                .map(|(key, value)| (key.clone(), without_edn(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_edn).collect()),
        other => other.clone(),
    }
}

/// The JSON path of the first place where `actual` and `expected` differ,
/// with both values there.
fn first_difference(actual: &Value, expected: &Value, path: &str) -> Option<String> {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) if a.len() == e.len() => {
            a.iter().find_map(|(key, value)| {
                e.get(key).map_or_else(
                    || Some(format!("{path}.{key}: not expected")),
                    |other| first_difference(value, other, &format!("{path}.{key}")),
                )
            })
        }
        (Value::Array(a), Value::Array(e)) if a.len() == e.len() => a
            .iter()
            .zip(e)
            .enumerate()
            .find_map(|(index, (value, other))| {
                first_difference(value, other, &format!("{path}[{index}]"))
            }),
        _ if actual == expected => None,
        _ => {
            let short = |value: &Value| value.to_string().chars().take(300).collect::<String>();
            Some(format!(
                "{path}: reader {} != file {}",
                short(actual),
                short(expected)
            ))
        }
    }
}

/// Runs every vector of `set` (VEC-11) and compares the reader's result
/// with `expected`.
fn run(set: &str, reader: impl Fn(&str, &Value) -> Value) {
    let file: Value = serde_json::from_str(&read(set)).expect("valid JSON");
    let vectors = file.list("vectors");
    assert!(!vectors.is_empty(), "{set} has no vectors");
    for vector in vectors {
        let name = vector.text("name");
        let actual = reader(vector.text("op"), vector.member("inputs"));
        if let Some(difference) =
            first_difference(&actual, &without_edn(vector.member("expected")), "expected")
        {
            panic!("{set}: {name}: {difference}");
        }
    }
}

// ------------------------------------------------------------------ format

/// Walks every member of `value` with its key.
fn walk(value: &Value, visit: &mut impl FnMut(&str, &Value)) {
    match value {
        Value::Object(members) => {
            for (key, member) in members {
                visit(key, member);
                walk(member, visit);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk(item, visit);
            }
        }
        _ => {}
    }
}

fn is_hex(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            text.len() % 2 == 0
                && text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        Value::Array(items) => items.iter().all(is_hex),
        Value::Null => true,
        _ => false,
    }
}

/// vectors/README.md section 2: the file header (VEC-11), LF line ends and
/// two-space indents (VEC-02), lower-case hex in `_hex` keys (VEC-03),
/// integers only (VEC-04), and unique names of lower-case words (VEC-10).
#[test]
fn files_follow_the_format() {
    for set in SETS {
        let text = read(set);
        assert!(
            text.ends_with("}\n") && !text.contains('\r'),
            "{set}: LF line ends"
        );
        assert!(
            text.lines()
                .all(|line| (line.len() - line.trim_start_matches(' ').len()) % 2 == 0),
            "{set}: two-space indents"
        );
        let file: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(file.text("format"), "tunnel-vectors", "{set}");
        assert_eq!(file.int::<u64>("format_version"), 0, "{set}");
        assert_eq!(file.text("set"), set);
        assert_eq!(file.text("spec_version"), "0.1", "{set}");
        assert!(file.text("generator").starts_with("tunnel-core "), "{set}");

        let mut names = BTreeSet::new();
        for vector in file.list("vectors") {
            let name = vector.text("name");
            assert!(
                name.split('-').all(|word| !word.is_empty()
                    && word
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
                "{set}: name {name}"
            );
            assert!(names.insert(name), "{set}: name {name} twice");
            assert!(!vector.text("description").is_empty(), "{set}: {name}");
            assert!(!vector.text("op").is_empty(), "{set}: {name}");
            assert!(vector.member("expected").is_object(), "{set}: {name}");
        }
        walk(&file, &mut |key, value| {
            if key.ends_with("_hex") {
                assert!(is_hex(value), "{set}: {key} is not lower-case hex");
            }
            if let Value::Number(number) = value {
                assert!(
                    number.is_u64() || number.is_i64(),
                    "{set}: {key} = {number}"
                );
            }
        });
    }
}

/// Named vectors equal the examples that the specification and RFC 7748
/// publish, so the files cannot agree with the code and drift from the
/// spec together.
#[test]
fn vectors_match_the_published_examples() {
    let expected = |set: &str, name: &str| -> Value {
        let file: Value = serde_json::from_str(&read(set)).expect("valid JSON");
        file.list("vectors")
            .iter()
            .find(|vector| vector.text("name") == name)
            .unwrap_or_else(|| panic!("{set}: no vector {name}"))
            .member("expected")
            .clone()
    };
    // 01 section 8 and vectors/README.md section 2.
    assert_eq!(
        expected("media-header", "encode-worked-example").text("header_hex"),
        "000000070000002a00009c499e293b80"
    );
    assert_eq!(
        expected("media-header", "encode-max-generation").text("header_hex"),
        "0000ffff000000070000000000017700"
    );
    assert_eq!(
        expected("payload-packing", "pack-worked-example").text("payload_hex"),
        "123456edcbaa000001ffffff7fffff800000"
    );
    // 02 section 2.3.
    assert_eq!(
        expected("media-time", "from-ptp-96k-after-sample-1").int::<u64>("media_time"),
        171_840_000_000_001
    );
    assert_eq!(
        expected("media-time", "to-ptp-48k-last-sample"),
        json!({ "seconds": 1_790_000_000_u64, "nanoseconds": 999_979_167 })
    );
    // 02 section 12.
    assert_eq!(
        expected("announce-tlv", "seal-worked-example").text("announce_hex"),
        "0b1200765400000c000000000000000000000000020000fffe00000100010123\
         05fe00006ab13b801dcd650000250001f822ffff80020000fffe0000010000a0\
         800000320a544e0000013b1f6c2e8d4a4f5b9c7e0a1b2c3d4e5f000000070101\
         c0a8010a1415781ea8a8f5cdd5e777676eb5b90c954d"
    );
    // RFC 7748 section 6.1.
    let exchange = expected("adoption", "exchange-rfc7748-96k");
    assert_eq!(
        exchange.text("shared_secret_hex"),
        "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
    );
    assert_eq!(
        exchange.text("master_public_hex"),
        "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
    );
    // 07 section 5.5: the largest data and ack datagrams.
    let fragments = expected("product-channel", "fragment-65536-largest-values");
    let last = fragments
        .list("datagrams_hex")
        .last()
        .and_then(Value::as_str);
    assert_eq!(last.map(|text| text.len() / 2), Some(1_162));
    let ack = expected("product-channel", "ack-eight-full-partials");
    assert_eq!(ack.text("datagram_hex").len() / 2, 269);
}

// ------------------------------------------------------------------ media-header

fn header_json(header: MediaHeader) -> Value {
    json!({
        "version": 0,
        "type": 0,
        "path": match header.path { MediaPath::A => "a", MediaPath::B => "b" },
        "generation": header.generation.0,
        "flow_id": header.flow.get(),
        "timestamp": header.timestamp.0,
    })
}

#[test]
fn media_header() {
    run("media-header", |op, inputs| match op {
        "encode" => {
            assert_eq!(
                (inputs.int::<u8>("version"), inputs.int::<u8>("type")),
                (0, 0)
            );
            let header = MediaHeader {
                path: match inputs.text("path") {
                    "a" => MediaPath::A,
                    _ => MediaPath::B,
                },
                generation: Generation(inputs.int("generation")),
                flow: FlowId::new(inputs.int("flow_id")).expect("not 0"),
                timestamp: MediaTime(inputs.int("timestamp")),
            };
            json!({ "header_hex": hex::encode(header.encode()) })
        }
        "decode" => outcome(
            MediaHeader::decode(&inputs.bytes("header_hex"))
                .map(header_json)
                .map_err(HeaderError::code),
        ),
        other => panic!("unknown op {other}"),
    });
}

// ------------------------------------------------------------------ payload-packing

#[test]
fn payload_packing() {
    run("payload-packing", |op, inputs| {
        let packet_time = inputs.packet_time("packet_time");
        match op {
            "pack" => {
                let shape = PayloadShape::new(packet_time, inputs.int("channels")).expect("shape");
                let samples: Vec<Sample> = inputs
                    .list("samples")
                    .iter()
                    .flat_map(|row| row.as_array().expect("a row"))
                    .map(|value| {
                        let value = value.as_i64().and_then(|v| i32::try_from(v).ok());
                        value.and_then(Sample::new).expect("a 24-bit sample")
                    })
                    .collect();
                let mut payload = vec![0; 3 * shape.samples()];
                pack(shape, &samples, &mut payload).expect("packs");
                json!({ "payload_hex": hex::encode(payload) })
            }
            "unpack" => {
                let channels: u16 = inputs.int("channels");
                let shape = PayloadShape::new(packet_time, channels).expect("shape");
                let mut samples = vec![Sample::ZERO; shape.samples()];
                outcome(
                    unpack(shape, &inputs.bytes("payload_hex"), &mut samples)
                        .map(|()| {
                            let rows: Vec<Vec<i32>> = samples
                                .chunks(usize::from(channels))
                                .map(|row| row.iter().map(|s| s.get()).collect())
                                .collect();
                            json!({ "samples": rows })
                        })
                        .map_err(PayloadError::code),
                )
            }
            "pattern" => {
                let channels: Vec<u16> = inputs
                    .list("source_channels")
                    .iter()
                    .map(|c| c.as_u64().and_then(|c| u16::try_from(c).ok()).expect("u16"))
                    .collect();
                let len = packet_time.payload_len(u16::try_from(channels.len()).expect("u16"));
                let mut payload = vec![0; len];
                pack_test_pattern(
                    packet_time,
                    &channels,
                    MediaTime(inputs.int("timestamp")),
                    &mut payload,
                )
                .expect("pattern");
                json!({ "payload_hex": hex::encode(payload) })
            }
            other => panic!("unknown op {other}"),
        }
    });
}

// ------------------------------------------------------------------ media-time

#[test]
fn media_time() {
    run("media-time", |op, inputs| {
        let rate = inputs.rate("rate");
        match op {
            "from-ptp" => outcome(
                PtpTimestamp::new(inputs.int("seconds"), inputs.int("nanoseconds"))
                    .map_err(|_| "range")
                    .and_then(|ptp| ptp.to_media_time(rate).map_err(|_| "overflow"))
                    .map(|media| json!({ "media_time": media.0 })),
            ),
            "to-ptp" => {
                let media = MediaTime(inputs.int("media_time"));
                outcome(media.instant(rate).map_err(|_| "overflow").map(|ptp| {
                    // TIME-02: instant(m) converts back to m.
                    assert_eq!(ptp.to_media_time(rate), Ok(media));
                    json!({ "seconds": ptp.seconds(), "nanoseconds": ptp.nanoseconds() })
                }))
            }
            other => panic!("unknown op {other}"),
        }
    });
}

// ------------------------------------------------------------------ announce-tlv

fn control_addrs(values: &[Value]) -> ControlAddresses {
    ControlAddresses {
        a: socket_addr(&values[0]),
        b: values.get(1).map(socket_addr),
    }
}

#[test]
fn announce_tlv() {
    run("announce-tlv", |op, inputs| {
        let key = SystemKey::from_bytes(inputs.fixed("system_key_hex"));
        match op {
            "seal" => {
                assert_eq!(inputs.int::<u8>("version_ptp"), VERSION_PTP);
                let source = inputs.member("source_port_identity");
                let origin = inputs.member("origin_timestamp");
                let quality = inputs.member("grandmaster_clock_quality");
                let header = tunnel_core::ptp::Header {
                    sdo_id: inputs.int("sdo_id"),
                    minor_version: inputs.int("minor_version_ptp"),
                    domain: inputs.int("domain_number"),
                    flags: Flags(inputs.int("flag_field")),
                    correction: Correction(inputs.signed("correction_field")),
                    message_type_specific: inputs.int("message_type_specific"),
                    source: PortIdentity {
                        clock: DeviceId(source.fixed("clock_identity_hex")),
                        port: source.int("port_number"),
                    },
                    sequence_id: inputs.int("sequence_id"),
                    control: inputs.int("control_field"),
                    log_message_interval: inputs.signed("log_message_interval"),
                };
                let announce = Announce {
                    origin_timestamp: PtpTimestamp::new(
                        origin.int("seconds"),
                        origin.int("nanoseconds"),
                    )
                    .expect("a PTP time"),
                    current_utc_offset: inputs.signed("current_utc_offset"),
                    grandmaster: ClockDataSet {
                        priority1: inputs.int("grandmaster_priority1"),
                        quality: ClockQuality {
                            clock_class: quality.int("clock_class"),
                            clock_accuracy: quality.int("clock_accuracy"),
                            offset_scaled_log_variance: quality.int("offset_scaled_log_variance"),
                        },
                        priority2: inputs.int("grandmaster_priority2"),
                        identity: DeviceId(inputs.fixed("grandmaster_identity_hex")),
                    },
                    steps_removed: inputs.int("steps_removed"),
                    time_source: inputs.int("time_source"),
                };
                let tlv = TunnelTlv {
                    system_id: SystemId(inputs.fixed("system_id_hex")),
                    epoch: Epoch(inputs.int("epoch")),
                    established: inputs.flag("established"),
                    control: control_addrs(inputs.list("control_addrs")),
                };
                let sealed = seal_announce(&header, &announce, &tlv, &key);
                json!({
                    "tlv_hex": hex::encode(sealed.tlv()),
                    "hmac_hex": hex::encode(sealed.tag().0),
                    "announce_hex": hex::encode(sealed.bytes()),
                })
            }
            "verify" => {
                let system = SystemId(inputs.fixed("system_id_hex"));
                outcome(
                    verify_announce(&inputs.bytes("announce_hex"), &key, system)
                        .map(|verified| {
                            let addrs: Vec<String> =
                                verified.tlv.control.iter().map(|a| a.to_string()).collect();
                            json!({
                                "system_id_hex": hex::encode(verified.tlv.system_id.0),
                                "epoch": verified.tlv.epoch.0,
                                "established": verified.tlv.established,
                                "control_addrs": addrs,
                            })
                        })
                        .map_err(|error| match error {
                            AnnounceError::NoTlv => "no-tlv",
                            AnnounceError::System => "system",
                            AnnounceError::Hmac => "hmac",
                            AnnounceError::Organization => "organization",
                            AnnounceError::Length => "length",
                            other => panic!("no code for {other:?}"),
                        }),
                )
            }
            other => panic!("unknown op {other}"),
        }
    });
}

// ------------------------------------------------------------------ control-envelope

fn key_and_system(inputs: &Value) -> (Option<SystemKey>, Option<SystemId>) {
    (
        inputs.optional("system_key_hex").map(SystemKey::from_bytes),
        inputs.optional("system_id_hex").map(SystemId),
    )
}

#[test]
fn control_envelope() {
    run("control-envelope", |op, inputs| match op {
        "seal" => {
            let (key, system) = key_and_system(inputs);
            let header = Header {
                system,
                sender: SenderId(inputs.fixed("sender_hex")),
                to: inputs.optional("to_hex").map(SenderId),
                epoch: Epoch(inputs.int("epoch")),
                request: RequestId(inputs.int("request_id")),
            };
            let sealed = seal(
                &header,
                inputs.int("message_type"),
                &inputs.bytes("body_hex"),
                key.as_ref(),
            )
            .expect("seals");
            let mut expected = json!({
                "envelope_hex": hex::encode(sealed.envelope()),
                "datagram_hex": hex::encode(sealed.as_bytes()),
            });
            if let Some(tag) = sealed.tag() {
                expected["tag_hex"] = json!(hex::encode(tag));
            }
            expected
        }
        "open" => {
            let (key, system) = key_and_system(inputs);
            let membership = match (&key, system) {
                (Some(key), Some(system)) => Membership::Member { system, key },
                _ => Membership::Unadopted,
            };
            let datagram = inputs.bytes("datagram_hex");
            outcome(
                open(&datagram, SenderId(inputs.fixed("own_id_hex")), membership)
                    .map_err(OpenError::vector_code)
                    .and_then(|opened| {
                        opened.message().map_err(BodyError::vector_code)?;
                        let header = opened.header;
                        Ok(json!({
                            "system_id_hex": header.system.map(|s| hex::encode(s.0)),
                            "sender_hex": hex::encode(header.sender.0),
                            "to_hex": header.to.map(|to| hex::encode(to.0)),
                            "epoch": header.epoch.0,
                            "request_id": header.request.0,
                            "message_type": opened.message_type,
                            "body_hex": hex::encode(opened.body()),
                        }))
                    }),
            )
        }
        "roundtrip" => outcome(
            Message::decode(inputs.int("message_type"), &inputs.bytes("body_hex"))
                .map(|message| json!({ "body_hex": hex::encode(message.encode_body()) }))
                .map_err(BodyError::vector_code),
        ),
        other => panic!("unknown op {other}"),
    });
}

// ------------------------------------------------------------------ adoption

fn secret_json(secret: &AdoptSecret) -> Value {
    json!({
        "system_key_hex": hex::encode(secret.system_key.as_bytes()),
        "sample_rate": secret.sample_rate.hz(),
        "priority2": secret.priority2,
        "domain": secret.ptp_domain,
    })
}

#[test]
fn adoption() {
    run("adoption", |op, inputs| match op {
        "exchange" => {
            let master = X25519Secret::from_bytes(inputs.fixed("master_private_hex"));
            let device = X25519Secret::from_bytes(inputs.fixed("device_private_hex"));
            let (master_public, device_public) = (master.public_key(), device.public_key());
            let shared = master.agree(&device_public).expect("contributory");
            let other_side = device.agree(&master_public).expect("contributory");
            assert_eq!(shared.as_bytes(), other_side.as_bytes(), "both sides agree");
            let system = SystemId(inputs.fixed("system_id_hex"));
            let key = AdoptionKey::derive(&system, &shared);
            let aad = AdoptAad::new(
                &system,
                DeviceId(inputs.fixed("master_id_hex")),
                DeviceId(inputs.fixed("device_id_hex")),
                &master_public,
                &device_public,
            );
            let secret_input = inputs.member("secret");
            let secret = AdoptSecret {
                system_key: SystemKey::from_bytes(secret_input.fixed("system_key_hex")),
                sample_rate: secret_input.rate("sample_rate"),
                priority2: secret_input.int("priority2"),
                ptp_domain: secret_input.int("domain"),
            };
            json!({
                "master_public_hex": hex::encode(master_public.0),
                "device_public_hex": hex::encode(device_public.0),
                "shared_secret_hex": hex::encode(shared.as_bytes()),
                "derived_key_hex": hex::encode(key.as_bytes()),
                "aad_hex": hex::encode(aad.0),
                "adopt_secret_hex": hex::encode(cbor::encode(&secret)),
                "adopt_key_hex": hex::encode(key.seal(&aad, &secret).sealed),
            })
        }
        "agree" => outcome(
            X25519Secret::from_bytes(inputs.fixed("private_hex"))
                .agree(&X25519Public(inputs.fixed("public_hex")))
                .map(|shared| json!({ "shared_secret_hex": hex::encode(shared.as_bytes()) }))
                .map_err(AdoptError::vector_code),
        ),
        "open-key" => outcome(
            AdoptionKey::from_bytes(inputs.fixed("derived_key_hex"))
                .open(
                    &AdoptAad(inputs.fixed("aad_hex")),
                    &AdoptKey {
                        sealed: inputs.bytes("adopt_key_hex"),
                    },
                )
                .map(|secret| json!({ "secret": secret_json(&secret) }))
                .map_err(AdoptError::vector_code),
        ),
        other => panic!("unknown op {other}"),
    });
}

// ------------------------------------------------------------------ product-channel

fn envelope(inputs: &Value) -> Envelope {
    Envelope {
        system: SystemId(inputs.fixed("system_id_hex")),
        sender: DeviceId(inputs.fixed("sender_hex")),
        lane: LaneKey {
            source: EndpointId(inputs.fixed("source_hex")),
            destination: EndpointId(inputs.fixed("destination_hex")),
            namespace: Namespace(inputs.int("namespace")),
            number: inputs.int("lane"),
        },
    }
}

fn lane_key(lane: &Value) -> LaneKey {
    LaneKey {
        source: EndpointId(lane.fixed("source_hex")),
        destination: EndpointId(lane.fixed("destination_hex")),
        namespace: Namespace(lane.int("namespace")),
        number: lane.int("lane"),
    }
}

fn lane_json(lane: LaneKey) -> Value {
    json!({
        "source_hex": hex::encode(lane.source.0),
        "destination_hex": hex::encode(lane.destination.0),
        "namespace": lane.namespace.0,
        "lane": lane.number,
    })
}

fn session(value: &Value, key: &str) -> SessionId {
    SessionId::new(value.int(key)).expect("a session is not 0")
}

/// The kind and the fields of one output of the state machine.
fn output_json(output: Output) -> (&'static str, Value) {
    match output {
        Output::Transmit { to, datagram } => (
            "transmit",
            json!({ "to": to.to_string(), "datagram_hex": hex::encode(datagram) }),
        ),
        Output::Lookup { endpoint } => {
            ("lookup", json!({ "endpoint_hex": hex::encode(endpoint.0) }))
        }
        Output::Delivered { handle } => ("delivered", json!({ "handle": handle.0 })),
        Output::Failed { handle, reason } => (
            "failed",
            json!({ "handle": handle.0, "reason": reason.to_string() }),
        ),
        Output::Ready {
            lane,
            session,
            sequence,
            session_start,
            message,
        } => (
            "ready",
            json!({
                "lane": lane_json(lane),
                "session": session.get(),
                "sequence": sequence,
                "session_start": session_start,
                "message_hex": hex::encode(message),
            }),
        ),
    }
}

/// Runs a trace: each event in order, then every output it caused.
fn trace(inputs: &Value) -> Value {
    let mut random = inputs
        .list("random")
        .iter()
        .map(|value| SessionId::new(value.as_u64().expect("u64")).expect("not 0"));
    let config = Config {
        queue_limit: inputs.int("queue_limit"),
        ..Config::new(
            SystemKey::from_bytes(inputs.fixed("system_key_hex")),
            SystemId(inputs.fixed("system_id_hex")),
            DeviceId(inputs.fixed("device_hex")),
        )
    };
    let mut channel = ProductChannel::new(config, || random.next().expect("a random value"));
    for endpoint in inputs.list("active_endpoints_hex") {
        let bytes = hex::decode(endpoint.as_str().expect("hex")).expect("hex");
        channel.set_endpoint_active(EndpointId(bytes.try_into().expect("16 bytes")), true);
    }
    for handler in inputs.list("handlers") {
        let [endpoint, namespace] = handler.as_array().map(Vec::as_slice).expect("a pair") else {
            panic!("a handler is [endpoint_hex, namespace]");
        };
        let endpoint = hex::decode(endpoint.as_str().expect("hex")).expect("hex");
        let namespace = u16::try_from(namespace.as_u64().expect("u16")).expect("u16");
        channel
            .register_handler(
                EndpointId(endpoint.try_into().expect("16 bytes")),
                Namespace(namespace),
            )
            .expect("a valid handler");
    }

    let mut outputs = Vec::new();
    let mut handle = 0_u64;
    for (index, event) in inputs.list("events").iter().enumerate() {
        let now = Instant::from_micros(event.int("at_us"));
        if let Some(send) = event.get("send") {
            let message = send.bytes("message_hex");
            if let Err(error) = channel.send(lane_key(send.member("lane")), message, now) {
                let reason = error.reason();
                outputs.push(
                    json!({ "event": index, "rejected": { "handle": handle, "reason": reason } }),
                );
            }
            handle += 1;
        } else if let Some(datagram) = event.get("datagram") {
            channel.handle_datagram(datagram.addr("from"), &datagram.bytes("datagram_hex"), now);
        } else if let Some(lookup) = event.get("lookup_result") {
            let location = lookup.member("location");
            let result = match location.as_str() {
                Some("not-found") => LookupResult::NotFound,
                Some("failed") => LookupResult::Failed,
                Some(other) => panic!("unknown lookup result {other}"),
                None => LookupResult::Found(Location {
                    host: DeviceId(location.fixed("device_hex")),
                    addr: location.addr("addr"),
                }),
            };
            channel.handle_lookup(EndpointId(lookup.fixed("endpoint_hex")), result, now);
        } else if let Some(state) = event.get("endpoint_state") {
            channel.set_endpoint_active(
                EndpointId(state.fixed("endpoint_hex")),
                state.flag("active"),
            );
        } else if let Some(take) = event.get("take") {
            let lane = lane_key(take.member("lane"));
            channel.take(lane, session(take, "session"), take.int("sequence"), now);
        } else if event.get("timer").is_some() {
            channel.handle_timer(now);
        } else if event.get("release").is_some() {
            channel.release();
        } else {
            panic!("unknown event {event}");
        }
        outputs.extend(std::iter::from_fn(|| channel.poll_output()).map(|output| {
            let (kind, fields) = output_json(output);
            json!({ "event": index, kind: fields })
        }));
    }
    json!({ "outputs": outputs })
}

#[test]
fn product_channel() {
    run("product-channel", |op, inputs| {
        let key = || SystemKey::from_bytes(inputs.fixed("system_key_hex"));
        match op {
            "fragment" => {
                let datagrams = seal_message(
                    &key(),
                    envelope(inputs),
                    session(inputs, "session"),
                    inputs.int("sequence"),
                    inputs.int("base"),
                    &inputs.bytes("message_hex"),
                )
                .expect("at most 65536 bytes");
                let datagrams: Vec<String> = datagrams.iter().map(hex::encode).collect();
                json!({ "datagrams_hex": datagrams })
            }
            "ack" => {
                let partial = inputs
                    .list("partial")
                    .iter()
                    .map(|entry| match entry.as_array().map(Vec::as_slice) {
                        Some([sequence, received]) => Partial {
                            sequence: sequence.as_u64().expect("u64"),
                            received: received.as_u64().expect("u64"),
                        },
                        _ => panic!("a partial entry is [sequence, received]"),
                    })
                    .collect();
                let datagram = Datagram {
                    envelope: envelope(inputs),
                    body: Body::Ack(AckBody {
                        session: session(inputs, "session"),
                        next: inputs.int("next"),
                        partial,
                    }),
                };
                json!({ "datagram_hex": hex::encode(datagram.seal(&key())) })
            }
            "trace" => trace(inputs),
            other => panic!("unknown op {other}"),
        }
    });
}

// ------------------------------------------------------------------ flow-building

fn capabilities(caps: &Value) -> Capabilities {
    let ints = |key: &str| -> Vec<u64> {
        caps.list(key)
            .iter()
            .map(|v| v.as_u64().expect("integer"))
            .collect()
    };
    Capabilities {
        latency_class: match caps.text("class") {
            "hardware" => LatencyClass::Hardware,
            "host" => LatencyClass::Host,
            other => panic!("unknown class {other}"),
        },
        master_capable: caps.flag("master_capable"),
        sample_rates: ints("rates")
            .into_iter()
            .map(|hz| SampleRate::from_hz(u32::try_from(hz).expect("u32")).expect("a rate"))
            .collect(),
        packet_times: ints("packet_times")
            .into_iter()
            .map(|n| PacketTime::from_samples(u8::try_from(n).expect("u8")).expect("a packet time"))
            .collect(),
        max_tx_flows: caps.int("max_tx_flows"),
        max_rx_flows: caps.int("max_rx_flows"),
        ab: caps.flag("ab"),
        max_unicast_destinations: caps.int("max_unicast_destinations"),
        protected_receive: false,
        protected_send: false,
    }
}

/// A `devices` entry: the device ID, its profile and its endpoints.
fn device(device: &Value) -> (DeviceId, DeviceProfile, Vec<EndpointDecl>) {
    let addr = device.addr("addr");
    let ipv4 = |value: &Value| -> Ipv4Addr {
        value
            .as_str()
            .and_then(|a| a.parse().ok())
            .expect("a.b.c.d")
    };
    let addresses = DeviceAddresses {
        a: Interface {
            address: *addr.ip(),
            prefix: subnet(device.member("subnet")).1,
        },
        b: device.get("addr_b").map(|address| Interface {
            address: ipv4(address),
            prefix: subnet(device.member("subnet_b")).1,
        }),
        control_port: CONTROL_PORT,
        media_port: addr.port(),
        product_port: PRODUCT_PORT,
    };
    let endpoints = device
        .list("endpoints")
        .iter()
        .map(|endpoint| EndpointDecl {
            id: EndpointId(endpoint.fixed("id_hex")),
            kind: match endpoint.text("kind") {
                "source" => EndpointKind::Source,
                "sink" => EndpointKind::Sink,
                other => panic!("unknown kind {other}"),
            },
            channel_count: endpoint.int("channels"),
            label: String::new(),
            channel_labels: None,
        })
        .collect();
    let profile = DeviceProfile {
        capabilities: capabilities(device.member("capabilities")),
        addresses,
    };
    (DeviceId(device.fixed("device_hex")), profile, endpoints)
}

/// A `routes` entry: `[source_endpoint_hex, source_channel, sink_endpoint_hex, sink_channel]`.
fn route(route: &Value) -> Route {
    let Some([source, source_channel, sink, sink_channel]) = route.as_array().map(Vec::as_slice)
    else {
        panic!("a route has 4 elements");
    };
    let channel = |endpoint: &Value, channel: &Value| ChannelRef {
        endpoint: EndpointId(
            hex::decode(endpoint.as_str().expect("hex"))
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .expect("16 bytes of hex"),
        ),
        channel: channel
            .as_u64()
            .and_then(|c| u16::try_from(c).ok())
            .expect("u16"),
    };
    Route {
        source: channel(source, source_channel),
        sink: channel(sink, sink_channel),
    }
}

fn allocator(allocator: &Value) -> Allocator {
    let flow_id = |id: u64| FlowId::new(u32::try_from(id).expect("u32")).expect("not 0");
    Allocator {
        next_flow_id: flow_id(allocator.int("next_flow_id")),
        reserved_flow_ids: allocator
            .list("reserved_flow_ids")
            .iter()
            .map(|id| flow_id(id.as_u64().expect("u32")))
            .collect(),
        reserved_groups: allocator
            .list("reserved_groups")
            .iter()
            .map(|group| {
                group
                    .as_str()
                    .and_then(|g| g.parse().ok())
                    .expect("a.b.c.d")
            })
            .collect(),
    }
}

fn build(inputs: &Value) -> Result<Value, &'static str> {
    let mut topology = Topology {
        master: DeviceId(inputs.fixed("master_hex")),
        devices: BTreeMap::new(),
        hosts: BTreeMap::new(),
    };
    let mut declarations = BTreeMap::new();
    for (id, profile, endpoints) in inputs.list("devices").iter().map(device) {
        topology.devices.insert(id, profile);
        for decl in endpoints {
            topology.hosts.insert(decl.id, id);
            declarations.insert(decl.id, decl);
        }
    }
    let routes: Vec<Route> = inputs.list("routes").iter().map(route).collect();
    let config_input = inputs.member("system_config");
    let (base, prefix) = subnet(config_input.member("multicast_range"));
    let config = SystemConfig {
        latency_hardware: config_input.int("latency_hardware"),
        latency_host: config_input.int("latency_host"),
        multicast_range: MulticastRange { base, prefix },
        ..SystemConfig::defaults(inputs.rate("rate"))
    };
    let code = |error: PlanError| match error {
        PlanError::Limit(_) | PlanError::NoGroup | PlanError::NoFlowId => "capacity",
        PlanError::Capability(_) => "capability",
        PlanError::UnknownEndpoint(_) => "unknown-endpoint",
        PlanError::BadReference => "bad-reference",
        PlanError::UnknownDevice(_) => panic!("no code for an unknown device"),
    };
    check_routes(routes.iter().copied(), &declarations).map_err(code)?;
    let route_set: RouteSet = routes.into_iter().collect();
    let allocator = allocator(inputs.member("allocator"));
    let tables = plan_tables(&route_set, &topology, &config, &allocator).map_err(code)?;
    let tables: Vec<Value> = tables
        .into_iter()
        .map(|(device, tables)| {
            json!({
                "device_hex": hex::encode(device.0),
                "tx_hex": hex::encode(cbor::encode(&tables.tx)),
                "rx_hex": hex::encode(cbor::encode(&tables.rx)),
            })
        })
        .collect();
    Ok(json!({ "tables": tables }))
}

#[test]
fn flow_building() {
    run("flow-building", |op, inputs| match op {
        "build" => outcome(build(inputs)),
        other => panic!("unknown op {other}"),
    });
}

// ------------------------------------------------------------------ ab-merge

#[test]
fn ab_merge_set() {
    run("ab-merge", |op, inputs| {
        assert_eq!(op, "merge");
        let payloads: Vec<(MediaPath, MediaTime, PtpTimestamp, Vec<u8>)> = inputs
            .list("arrivals")
            .iter()
            .map(|arrival| {
                let path = match arrival.text("path") {
                    "a" => MediaPath::A,
                    _ => MediaPath::B,
                };
                let at = PtpTimestamp::from_nanos(u128::from(arrival.int::<u64>("arrival_ns")))
                    .expect("a PTP time");
                (
                    path,
                    MediaTime(arrival.int("timestamp")),
                    at,
                    arrival.bytes("payload_hex"),
                )
            })
            .collect();
        let arrivals: Vec<MergeArrival<'_>> = payloads
            .iter()
            .map(|(path, timestamp, arrival, payload)| MergeArrival {
                path: *path,
                timestamp: *timestamp,
                arrival: *arrival,
                payload,
            })
            .collect();
        let merged = ab_merge(&MergeInput {
            rate: inputs.rate("rate"),
            packet_time: inputs.packet_time("packet_time"),
            channels: inputs.int("channels"),
            declared_latency: inputs.int("declared_latency"),
            start: MediaTime(inputs.int("start")),
            end: MediaTime(inputs.int("end")),
            arrivals: &arrivals,
        })
        .expect("merges");
        let counters = merged.counters;
        json!({
            "output_hex": hex::encode(merged.output),
            "counters": {
                "received": counters.received,
                "late": counters.late,
                "lost": counters.lost,
                "duplicate": counters.duplicate,
            },
        })
    });
}
