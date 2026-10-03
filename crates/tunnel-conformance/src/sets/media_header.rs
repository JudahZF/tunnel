//! Set `media-header` (vectors/README.md section 3.1): the media header
//! codec (01 section 2, [WIRE-07] to [WIRE-11], drop rule steps 1 to 4 of
//! [WIRE-28]).

use serde::{Serialize, Serializer};
use tunnel_core::media::{HeaderError, MediaHeader};
use tunnel_core::types::{FlowId, Generation, MediaTime, Path};

use crate::format::{self, Hex, Of, Operation, Outcome, Rendered, Vector, VectorFile};

const SET: &str = "media-header";

/// The header fields: the `encode` inputs and the `decode` output.
#[derive(Clone, Copy, Debug, Serialize)]
struct Fields {
    version: u8,
    #[serde(rename = "type")]
    kind: u8,
    #[serde(serialize_with = "format::path")]
    path: Path,
    generation: u16,
    flow_id: u32,
    timestamp: u64,
}

impl From<MediaHeader> for Fields {
    /// A v0 audio header: version 0 and type 0 ([WIRE-07]).
    fn from(header: MediaHeader) -> Self {
        Self {
            version: 0,
            kind: 0,
            path: header.path,
            generation: header.generation.0,
            flow_id: header.flow.get(),
            timestamp: header.timestamp.0,
        }
    }
}

/// `encode`: a header to its 16 bytes.
struct Encode(MediaHeader);

impl Serialize for Encode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Fields::from(self.0).serialize(serializer)
    }
}

impl Operation for Encode {
    const OP: &'static str = "encode";
    type Output = Bytes;

    fn run(&self) -> Bytes {
        Bytes {
            header_hex: Hex(self.0.encode().to_vec()),
        }
    }
}

/// The header bytes: the `encode` output and the `decode` input.
#[derive(Serialize)]
struct Bytes {
    header_hex: Hex,
}

impl Operation for Bytes {
    const OP: &'static str = "decode";
    type Output = Outcome<Fields>;

    fn run(&self) -> Outcome<Fields> {
        MediaHeader::decode(&self.header_hex.0)
            .map(Fields::from)
            .map_err(HeaderError::code)
            .into()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    Encode(Of<Encode>),
    Decode(Of<Bytes>),
}

fn header(path: Path, generation: u16, flow: u32, timestamp: u64) -> MediaHeader {
    MediaHeader {
        path,
        generation: Generation(generation),
        flow: FlowId::new(flow).expect("vector flow IDs are not 0"),
        timestamp: MediaTime(timestamp),
    }
}

/// The `media-header` file.
pub(crate) fn generate() -> Rendered {
    let headers = [
        (
            "max-generation",
            "Path A, generation 65535, flow 7, timestamp 96000.",
            header(Path::A, u16::MAX, 7, 96_000),
        ),
        (
            "smallest-fields",
            "Path A, generation 0, flow ID 1, timestamp 0: the smallest value of each field.",
            header(Path::A, 0, 1, 0),
        ),
        (
            "largest-fields",
            "Path B, generation 65535, flow ID 2^32 - 1, timestamp 2^64 - 1: the largest \
             value of each field.",
            header(Path::B, u16::MAX, u32::MAX, u64::MAX),
        ),
        (
            "worked-example",
            "The header of the worked example of 01 section 8: path A, generation 7, flow 42, \
             timestamp 171840000048000.",
            header(Path::A, 7, 42, 171_840_000_048_000),
        ),
        (
            "worked-example-path-b",
            "The path B copy of the 01 section 8 example. Only byte 1 (the path bit) differs.",
            header(Path::B, 7, 42, 171_840_000_048_000),
        ),
    ];

    let mut vectors: Vec<Case> = headers
        .iter()
        .map(|&(name, description, header)| {
            Case::Encode(Vector::new(
                format!("encode-{name}"),
                description,
                Encode(header),
            ))
        })
        .collect();
    vectors.extend(headers.iter().map(|&(name, description, header)| {
        Case::Decode(Vector::new(
            format!("decode-{name}"),
            description,
            Bytes {
                header_hex: Hex(header.encode().to_vec()),
            },
        ))
    }));

    // Changed bytes of the worked example header.
    let example = header(Path::A, 7, 42, 171_840_000_048_000).encode();
    let changed = |changes: &[(usize, u8)]| {
        let mut bytes = example;
        for &(at, value) in changes {
            bytes[at] = value;
        }
        Hex(bytes.to_vec())
    };
    let decodes = [
        (
            "decode-reserved-flags-path-a",
            "Flags 0xfe: every reserved flag bit set, path bit 0. A receiver ignores the \
             reserved bits (WIRE-08), so this is path A.",
            changed(&[(1, 0xfe)]),
        ),
        (
            "decode-reserved-flags-path-b",
            "Flags 0xff: every reserved flag bit set, path bit 1. This is path B (WIRE-08).",
            changed(&[(1, 0xff)]),
        ),
        (
            "decode-empty",
            "No bytes: shorter than the 16-byte header (WIRE-28 step 1).",
            Hex::default(),
        ),
        (
            "decode-short",
            "The first 15 bytes of a valid header (WIRE-28 step 1).",
            Hex(example[..15].to_vec()),
        ),
        (
            "decode-version-1",
            "Byte 0 is 0x10: version 1, type 0 (WIRE-28 step 2).",
            changed(&[(0, 0x10)]),
        ),
        (
            "decode-version-15",
            "Byte 0 is 0xf0: version 15, type 0 (WIRE-28 step 2).",
            changed(&[(0, 0xf0)]),
        ),
        (
            "decode-type-1",
            "Byte 0 is 0x01: version 0, type 1, a reserved type (WIRE-28 step 3).",
            changed(&[(0, 0x01)]),
        ),
        (
            "decode-type-15",
            "Byte 0 is 0x0f: version 0, type 15, a reserved type (WIRE-28 step 3).",
            changed(&[(0, 0x0f)]),
        ),
        (
            "decode-flow-id-zero",
            "Flow ID 0, which is reserved (WIRE-10, WIRE-28 step 4).",
            changed(&[(4, 0), (5, 0), (6, 0), (7, 0)]),
        ),
        (
            "decode-version-before-type",
            "Byte 0 is 0x11: version 1 and type 1. The version check comes first (WIRE-28).",
            changed(&[(0, 0x11)]),
        ),
        (
            "decode-version-before-flow-id",
            "Version 1 and flow ID 0. The version check comes first (WIRE-28).",
            changed(&[(0, 0x10), (4, 0), (5, 0), (6, 0), (7, 0)]),
        ),
        (
            "decode-short-before-version",
            "15 bytes with version 1. The length check comes first (WIRE-28).",
            {
                let mut bytes = example[..15].to_vec();
                bytes[0] = 0x10;
                Hex(bytes)
            },
        ),
    ];
    vectors.extend(decodes.into_iter().map(|(name, description, header_hex)| {
        Case::Decode(Vector::new(name, description, Bytes { header_hex }))
    }));

    VectorFile::new(SET, vectors).render()
}
