//! The 16-byte media header (01 section 2).

use tunnel_types::constants::{MEDIA_HEADER_LEN, MEDIA_VERSION};
use tunnel_types::{FlowId, Generation, MediaTime, Path};

/// Media type 0: audio. Types 1 to 15 are reserved ([WIRE-07]).
pub const MEDIA_TYPE_AUDIO: u8 = 0;

/// Mask of the path bit in the flags byte: 0 = A, 1 = B ([WIRE-08]).
pub const PATH_FLAG: u8 = 0x01;

/// The media header of a v0 audio packet (01 section 2).
///
/// Version and type are not fields: v0 has one value of each ([WIRE-07]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MediaHeader {
    /// The path that this copy is sent on ([WIRE-08]).
    pub path: Path,
    /// The generation of the TX layout that applies to the timestamp
    /// ([WIRE-09]).
    pub generation: Generation,
    /// The flow ID ([WIRE-10]). 0 is not representable.
    pub flow: FlowId,
    /// The media time of the first sample in the packet ([WIRE-11]).
    pub timestamp: MediaTime,
}

impl MediaHeader {
    /// Length of the header in bytes.
    pub const LEN: usize = MEDIA_HEADER_LEN;

    /// Returns the 16 header bytes. Implements [WIRE-07] to [WIRE-11]:
    /// byte 0 is `0x00`, the reserved flag bits are 0, and every field is
    /// big-endian.
    pub fn encode(&self) -> [u8; MEDIA_HEADER_LEN] {
        let mut bytes = [0; MEDIA_HEADER_LEN];
        bytes[0] = (MEDIA_VERSION << 4) | MEDIA_TYPE_AUDIO;
        bytes[1] = match self.path {
            Path::A => 0,
            Path::B => PATH_FLAG,
        };
        bytes[2..4].copy_from_slice(&self.generation.0.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.flow.get().to_be_bytes());
        bytes[8..16].copy_from_slice(&self.timestamp.0.to_be_bytes());
        bytes
    }

    /// Reads the header at the start of a UDP payload. Bytes after the
    /// header are not read.
    ///
    /// Implements steps 1 to 3 of the drop rules ([WIRE-28]) and the flow ID
    /// 0 part of step 4. The reserved flag bits are ignored ([WIRE-08]).
    ///
    /// # Errors
    ///
    /// The first failed check, in drop rule order: [`HeaderError::Short`],
    /// [`HeaderError::Version`], [`HeaderError::Type`],
    /// [`HeaderError::FlowIdZero`].
    pub fn decode(datagram: &[u8]) -> Result<Self, HeaderError> {
        let Some(
            &[
                b0,
                flags,
                g0,
                g1,
                f0,
                f1,
                f2,
                f3,
                t0,
                t1,
                t2,
                t3,
                t4,
                t5,
                t6,
                t7,
            ],
        ) = datagram.first_chunk::<MEDIA_HEADER_LEN>()
        else {
            return Err(HeaderError::Short(datagram.len()));
        };
        let version = b0 >> 4;
        if version != MEDIA_VERSION {
            return Err(HeaderError::Version(version));
        }
        let kind = b0 & 0x0f;
        if kind != MEDIA_TYPE_AUDIO {
            return Err(HeaderError::Type(kind));
        }
        let flow =
            FlowId::new(u32::from_be_bytes([f0, f1, f2, f3])).ok_or(HeaderError::FlowIdZero)?;
        Ok(Self {
            path: if flags & PATH_FLAG == 0 {
                Path::A
            } else {
                Path::B
            },
            generation: Generation(u16::from_be_bytes([g0, g1])),
            flow,
            timestamp: MediaTime(u64::from_be_bytes([t0, t1, t2, t3, t4, t5, t6, t7])),
        })
    }
}

/// Why a media header does not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HeaderError {
    /// The UDP payload is shorter than 16 bytes (drop rule step 1). Holds the
    /// length.
    #[error("{0} bytes is shorter than the 16-byte media header")]
    Short(usize),
    /// The version is not 0 (step 2). Holds the version.
    #[error("unsupported media version {0}")]
    Version(u8),
    /// The type is not 0 (step 3). Holds the type.
    #[error("unsupported media type {0}")]
    Type(u8),
    /// The flow ID is the reserved value 0 (step 4, [WIRE-10]).
    #[error("flow ID 0 is reserved")]
    FlowIdZero,
}

impl HeaderError {
    /// Returns the error code of the `media-header` vector set
    /// (vectors/README.md section 3.1).
    pub const fn code(self) -> &'static str {
        match self {
            Self::Short(_) => "short",
            Self::Version(_) => "version",
            Self::Type(_) => "type",
            Self::FlowIdZero => "flow-id",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(path: Path, generation: u16, flow: u32, timestamp: u64) -> MediaHeader {
        MediaHeader {
            path,
            generation: Generation(generation),
            flow: FlowId::new(flow).unwrap(),
            timestamp: MediaTime(timestamp),
        }
    }

    /// 01 section 8 header bytes, and the path B copy that differs only in
    /// byte 1.
    #[test]
    fn worked_example_header() {
        let a = header(Path::A, 7, 42, 171_840_000_048_000);
        let bytes = a.encode();
        assert_eq!(hex::encode(bytes), "000000070000002a00009c499e293b80");
        assert_eq!(MediaHeader::decode(&bytes), Ok(a));

        let b = MediaHeader { path: Path::B, ..a };
        let mut expected = bytes;
        expected[1] = 0x01;
        assert_eq!(b.encode(), expected);
        assert_eq!(MediaHeader::decode(&expected), Ok(b));
    }

    /// The example of vectors/README.md section 2.
    #[test]
    fn vector_format_example() {
        let h = header(Path::A, 65_535, 7, 96_000);
        assert_eq!(hex::encode(h.encode()), "0000ffff000000070000000000017700");
    }

    /// The `media-header` "must include" cases round-trip.
    #[test]
    fn field_limits_round_trip() {
        for path in [Path::A, Path::B] {
            for generation in [0, u16::MAX] {
                for flow in [1, u32::MAX] {
                    for timestamp in [0, u64::MAX] {
                        let h = header(path, generation, flow, timestamp);
                        assert_eq!(MediaHeader::decode(&h.encode()), Ok(h));
                    }
                }
            }
        }
        let max = header(Path::B, u16::MAX, u32::MAX, u64::MAX).encode();
        assert_eq!(hex::encode(max), "0001ffffffffffffffffffffffffffff");
    }

    /// Each decode error, in drop rule order, and the reserved flag bits.
    #[test]
    fn decode_errors_follow_drop_rule_order() {
        let good = header(Path::A, 1, 9, 24).encode();
        assert_eq!(
            MediaHeader::decode(&good[..15]),
            Err(HeaderError::Short(15))
        );
        assert_eq!(MediaHeader::decode(&[]), Err(HeaderError::Short(0)));

        let mut bad = good;
        bad[0] = 0x11;
        assert_eq!(MediaHeader::decode(&bad), Err(HeaderError::Version(1)));
        bad[0] = 0x01;
        assert_eq!(MediaHeader::decode(&bad), Err(HeaderError::Type(1)));

        let mut zero = good;
        zero[4..8].fill(0);
        assert_eq!(MediaHeader::decode(&zero), Err(HeaderError::FlowIdZero));
        zero[0] = 0x10;
        assert_eq!(MediaHeader::decode(&zero), Err(HeaderError::Version(1)));

        let mut reserved = good;
        reserved[1] = 0xfe;
        assert_eq!(MediaHeader::decode(&reserved).map(|h| h.path), Ok(Path::A));
        reserved[1] = 0xff;
        assert_eq!(MediaHeader::decode(&reserved).map(|h| h.path), Ok(Path::B));
    }
}
