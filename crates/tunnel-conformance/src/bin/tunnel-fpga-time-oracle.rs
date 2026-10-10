//! Exact full-range TIME-01/TIME-02 fixtures using the real public Rust APIs.
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};
use tunnel_types::{MediaTime, PtpTimestamp, SampleRate};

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

fn convert(op: bool, rate: SampleRate, seconds: u64, nanos: u32, media: u64) -> Value {
    if op {
        MediaTime(media).instant(rate).map_or_else(
            |_| json!({"error":"overflow"}),
            |ptp| json!({"seconds":ptp.seconds(), "nanoseconds":ptp.nanoseconds()}),
        )
    } else {
        PtpTimestamp::new(seconds, nanos)
            .map_err(|_| "range")
            .and_then(|ptp| ptp.to_media_time(rate).map_err(|_| "overflow"))
            .map_or_else(
                |error| json!({"error":error}),
                |m| json!({"media_time":m.0}),
            )
    }
}

#[allow(clippy::too_many_arguments)] // Flat hardware command and its independent Rust expectation.
fn record(
    script: &mut String,
    id: &str,
    op: bool,
    rate: SampleRate,
    seconds: u64,
    nanos: u32,
    media: u64,
    result: &Value,
) {
    let error = match result["error"].as_str() {
        None => 0,
        Some("range") => 1,
        Some("overflow") => 2,
        other => panic!("unexpected error {other:?}"),
    };
    let output_media = if error != 0 {
        0
    } else if op {
        media
    } else {
        result["media_time"].as_u64().unwrap()
    };
    writeln!(
        script,
        "CONVERT {id} {} {} {seconds} {nanos} {media} {error} {output_media} {} {}",
        u8::from(op),
        rate.hz(),
        result["seconds"].as_u64().unwrap_or(0),
        result["nanoseconds"].as_u64().unwrap_or(0)
    )
    .unwrap();
}

#[allow(clippy::too_many_lines)] // Official vectors followed by deterministic full-range supplemental cases.
fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("usage: tunnel-fpga-time-oracle OUTPUT")?,
    );
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors/media-time.json");
    let file: VectorFile = serde_json::from_slice(&fs::read(path)?)?;
    let mut script = String::from("FORMAT TIME 1\n");
    let mut official_ids = Vec::new();
    for vector in file.vectors {
        let rate =
            SampleRate::from_hz(u32::try_from(vector.inputs["rate"].as_u64().unwrap())?).unwrap();
        let seconds = vector.inputs["seconds"].as_u64().unwrap_or(0);
        let nanos = u32::try_from(vector.inputs["nanoseconds"].as_u64().unwrap_or(0))?;
        let media = vector.inputs["media_time"].as_u64().unwrap_or(0);
        let op = match vector.op.as_str() {
            "from-ptp" => false,
            "to-ptp" => true,
            _ => panic!("unsupported time operation"),
        };
        let result = convert(op, rate, seconds, nanos, media);
        assert_eq!(result, vector.expected, "{}", vector.name);
        record(
            &mut script,
            &vector.name,
            op,
            rate,
            seconds,
            nanos,
            media,
            &result,
        );
        official_ids.push(vector.name);
    }
    // Deterministic full-width operands exercise divider carries and rounding
    // outside the official examples; expectations still come only from APIs.
    let mut random = 0xd932_b2ed_c198_4107_u64;
    let mut supplemental_ids = Vec::new();
    for case in 0..512 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let media = random;
        let seconds = if case % 17 == 0 {
            random
        } else {
            random & ((1_u64 << 48) - 1)
        };
        let nanos = u32::try_from(random >> 32)?
            % if case % 19 == 0 {
                1_100_000_000
            } else {
                1_000_000_000
            };
        let rate = if case % 2 == 0 {
            SampleRate::Hz48000
        } else {
            SampleRate::Hz96000
        };
        let op = case % 4 < 2;
        let id = format!("full-range-{case:03}");
        let result = convert(op, rate, seconds, nanos, media);
        record(&mut script, &id, op, rate, seconds, nanos, media, &result);
        supplemental_ids.push(id);
    }
    // Explicit nanosecond and seconds field range, at both rates.
    for rate in SampleRate::ALL {
        for (index, (seconds, nanos)) in [
            (1_u64 << 48, 0),
            (u64::MAX, u32::MAX),
            (0, 1_000_000_000),
            (0, u32::MAX),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("field-range-{}-{index}", rate.hz());
            record(
                &mut script,
                &id,
                false,
                rate,
                seconds,
                nanos,
                0,
                &convert(false, rate, seconds, nanos, 0),
            );
            supplemental_ids.push(id);
        }
    }
    writeln!(script, "END").unwrap();
    fs::create_dir_all(&output)?;
    fs::write(output.join("trace.txt"), script)?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_string_pretty(&json!({
            "format_version":1,
            "verified_vector_ids":{"media-time":official_ids},
            "replayed_vector_ids":{"media-time":official_ids},
            "supplemental_ids":supplemental_ids,
            "compared":{"conversions":official_ids.len()+supplemental_ids.len()},
            "arithmetic":"full seconds48/ns32 validity, floor PTP-to-media, ceil media-to-PTP; 64-bit input seconds catches range errors",
        }))? + "\n",
    )?;
    println!(
        "oracle time: {} official + {} supplemental conversions checked through Rust APIs",
        official_ids.len(),
        supplemental_ids.len()
    );
    Ok(())
}
