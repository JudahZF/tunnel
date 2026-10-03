//! Set `payload-packing` (vectors/README.md section 3.2): payload packing
//! and the test pattern (01 sections 3 and 4, [WIRE-12] to [WIRE-15]; 10
//! section 2.4).

use serde::Serialize;
use tunnel_core::media::{PayloadError, PayloadShape, Sample, pack, pack_test_pattern, unpack};
use tunnel_core::types::{MediaTime, PacketTime};

use super::Seeded;
use crate::format::{self, Hex, Of, Operation, Outcome, Rendered, Vector, VectorFile};

const SET: &str = "payload-packing";

/// `pack`: N rows of C samples to a payload.
#[derive(Clone, Serialize)]
struct Pack {
    #[serde(serialize_with = "format::packet_time")]
    packet_time: PacketTime,
    channels: u16,
    samples: Vec<Vec<i32>>,
}

impl Pack {
    fn shape(&self) -> PayloadShape {
        PayloadShape::new(self.packet_time, self.channels)
            .expect("vector shapes keep the frame rule")
    }
}

impl Operation for Pack {
    const OP: &'static str = "pack";
    type Output = Payload;

    fn run(&self) -> Payload {
        let samples: Vec<Sample> = self
            .samples
            .iter()
            .flatten()
            .map(|&value| Sample::new(value).expect("vector samples are 24-bit"))
            .collect();
        let mut payload = vec![0; self.packet_time.payload_len(self.channels)];
        pack(self.shape(), &samples, &mut payload).expect("the samples fill the shape");
        Payload {
            payload_hex: Hex(payload),
        }
    }
}

/// The payload: the `pack` and `pattern` output.
#[derive(Serialize)]
struct Payload {
    payload_hex: Hex,
}

/// `unpack`: a payload to N rows of C samples.
#[derive(Serialize)]
struct Unpack {
    #[serde(serialize_with = "format::packet_time")]
    packet_time: PacketTime,
    channels: u16,
    payload_hex: Hex,
}

/// The `unpack` output.
#[derive(Serialize)]
struct Samples {
    samples: Vec<Vec<i32>>,
}

impl Operation for Unpack {
    const OP: &'static str = "unpack";
    type Output = Outcome<Samples>;

    fn run(&self) -> Outcome<Samples> {
        let shape = PayloadShape::new(self.packet_time, self.channels)
            .expect("vector shapes keep the frame rule");
        let mut samples = vec![Sample::ZERO; shape.samples()];
        unpack(shape, &self.payload_hex.0, &mut samples)
            .map(|()| Samples {
                samples: samples
                    .chunks(usize::from(self.channels))
                    .map(|row| row.iter().map(|sample| sample.get()).collect())
                    .collect(),
            })
            .map_err(PayloadError::code)
            .into()
    }
}

/// `pattern`: a payload of the test pattern v(c, t) of 10 section 2.4.
#[derive(Serialize)]
struct Pattern {
    source_channels: Vec<u16>,
    timestamp: u64,
    #[serde(serialize_with = "format::packet_time")]
    packet_time: PacketTime,
}

impl Operation for Pattern {
    const OP: &'static str = "pattern";
    type Output = Payload;

    fn run(&self) -> Payload {
        let channels = u16::try_from(self.source_channels.len()).expect("at most 161 channels");
        let mut payload = vec![0; self.packet_time.payload_len(channels)];
        pack_test_pattern(
            self.packet_time,
            &self.source_channels,
            MediaTime(self.timestamp),
            &mut payload,
        )
        .expect("vector patterns keep the frame rule");
        Payload {
            payload_hex: Hex(payload),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    Pack(Of<Pack>),
    Unpack(Of<Unpack>),
    Pattern(Of<Pattern>),
}

/// N rows of C seeded 24-bit samples.
fn seeded(random: &mut Seeded, packet_time: PacketTime, channels: u16) -> Pack {
    let row = |random: &mut Seeded| {
        (0..channels)
            .map(|_| {
                let [a, b, c, ..] = random.next_u64().to_le_bytes();
                Sample::from_be_bytes([a, b, c]).get()
            })
            .collect()
    };
    Pack {
        packet_time,
        channels,
        samples: (0..packet_time.samples()).map(|_| row(random)).collect(),
    }
}

/// The `payload-packing` file.
pub(crate) fn generate() -> Rendered {
    let mut random = Seeded::new(0x7061_796c_6f61_6401);
    let (min, max) = (Sample::MIN.get(), Sample::MAX.get());
    let packs = [
        (
            "worked-example",
            "The payload of the worked example of 01 section 8: N = 3, C = 2.".to_owned(),
            Pack {
                packet_time: PacketTime::N3,
                channels: 2,
                samples: vec![vec![1_193_046, -1_193_046], vec![1, -1], vec![max, min]],
            },
        ),
        (
            "extreme-values",
            "N = 6, C = 4: the largest and smallest 24-bit values, 0, 1, -1, and values next \
             to the byte boundaries."
                .to_owned(),
            Pack {
                packet_time: PacketTime::N6,
                channels: 4,
                samples: vec![
                    vec![min, max, 0, -1],
                    vec![1, min + 1, max - 1, -2],
                    vec![0xff, 0x100, -0x100, -0x101],
                    vec![0xffff, 0x1_0000, -0x1_0000, -0x1_0001],
                    vec![max, max, min, min],
                    vec![0x55_5555, -0x55_5556, 0x2a_aaaa, -0x2a_aaab],
                ],
            },
        ),
        (
            "n3-one-channel",
            "N = 3 with 1 channel, seeded values.".to_owned(),
            seeded(&mut random, PacketTime::N3, 1),
        ),
        (
            "n24-one-channel",
            "N = 24 with 1 channel, seeded values.".to_owned(),
            seeded(&mut random, PacketTime::N24, 1),
        ),
    ]
    .into_iter()
    .chain(PacketTime::ALL.into_iter().map(|packet_time| {
        let (n, c) = (packet_time.samples(), packet_time.max_channels());
        (
            match packet_time {
                PacketTime::N3 => "n3-frame-rule-limit",
                PacketTime::N6 => "n6-frame-rule-limit",
                PacketTime::N12 => "n12-frame-rule-limit",
                PacketTime::N24 => "n24-frame-rule-limit",
            },
            format!(
                "N = {n} with {c} channels, the frame rule limit (WIRE-15): a {}-byte payload. \
                 Seeded values.",
                packet_time.payload_len(c)
            ),
            seeded(&mut random, packet_time, c),
        )
    }))
    .collect::<Vec<_>>();

    let mut vectors: Vec<Case> = packs
        .iter()
        .map(|(name, description, pack)| {
            Case::Pack(Vector::new(
                format!("pack-{name}"),
                description.clone(),
                pack.clone(),
            ))
        })
        .collect();
    vectors.extend(packs.iter().map(|(name, description, pack)| {
        Case::Unpack(Vector::new(
            format!("unpack-{name}"),
            description.clone(),
            Unpack {
                packet_time: pack.packet_time,
                channels: pack.channels,
                payload_hex: pack.run().payload_hex,
            },
        ))
    }));

    let example = packs[0].2.run().payload_hex.0;
    let length_errors = [
        (
            "unpack-one-byte-short",
            "The worked example payload without its last byte: not 3 x N x C bytes (WIRE-14).",
            example[..example.len() - 1].to_vec(),
        ),
        (
            "unpack-one-byte-long",
            "The worked example payload with one more byte: not 3 x N x C bytes (WIRE-14).",
            [example.as_slice(), &[0]].concat(),
        ),
        (
            "unpack-empty",
            "No bytes for N = 3, C = 2 (WIRE-14).",
            Vec::new(),
        ),
    ];
    vectors.extend(
        length_errors
            .into_iter()
            .map(|(name, description, payload)| {
                Case::Unpack(Vector::new(
                    name,
                    description,
                    Unpack {
                        packet_time: PacketTime::N3,
                        channels: 2,
                        payload_hex: Hex(payload),
                    },
                ))
            }),
    );

    let patterns = [
        (
            "pattern-two-channels",
            "Source channels 0 and 1 at timestamp 96000, N = 3.",
            Pattern {
                source_channels: vec![0, 1],
                timestamp: 96_000,
                packet_time: PacketTime::N3,
            },
        ),
        (
            "pattern-wrap-low-16-bits",
            "Timestamp 65532 with N = 6: t mod 65536 goes from 65535 to 0 inside the packet.",
            Pattern {
                source_channels: vec![0, 1, 2],
                timestamp: 65_532,
                packet_time: PacketTime::N6,
            },
        ),
        (
            "pattern-channels-above-255",
            "Source channel indices above 255 use c mod 256: 256 and 512 give the same high \
             byte as 0.",
            Pattern {
                source_channels: vec![255, 256, 257, 511, 512, 65_535],
                timestamp: 1_200,
                packet_time: PacketTime::N12,
            },
        ),
        (
            "pattern-negative-samples",
            "Channels 128 and 255: c mod 256 of 128 or more sets the sign bit of the 24-bit \
             word.",
            Pattern {
                source_channels: vec![127, 128, 255],
                timestamp: 0,
                packet_time: PacketTime::N3,
            },
        ),
        (
            "pattern-frame-rule-limit",
            "161 source channels 0 to 160 with N = 3 at the media time of the 01 section 8 \
             example.",
            Pattern {
                source_channels: (0..161).collect(),
                timestamp: 171_840_000_048_000,
                packet_time: PacketTime::N3,
            },
        ),
        (
            "pattern-large-timestamp",
            "N = 24 at timestamp 2^64 - 40, so the low 16 bits are 65496 to 65519.",
            Pattern {
                source_channels: (1_000..1_020).collect(),
                timestamp: u64::MAX - 39,
                packet_time: PacketTime::N24,
            },
        ),
    ];
    vectors.extend(patterns.into_iter().map(|(name, description, pattern)| {
        Case::Pattern(Vector::new(name, description, pattern))
    }));

    VectorFile::new(SET, vectors).render()
}
