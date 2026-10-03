//! The media payload (01 sections 3 and 4) and the test pattern
//! (10-conformance.md section 2.4).

use tunnel_types::constants::{BYTES_PER_SAMPLE, MEDIA_HEADER_LEN};
use tunnel_types::{MediaTime, PacketTime};

use crate::layout::{FlowError, check_frame_rule};
use crate::sample::Sample;

/// One sample on the wire.
type Word = [u8; BYTES_PER_SAMPLE];

/// The shape of a payload: packet time N and channel count C, with C inside
/// the frame rule ([WIRE-15]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PayloadShape {
    packet_time: PacketTime,
    channels: u16,
}

impl PayloadShape {
    /// Returns the shape of N = `packet_time` and C = `channels`.
    ///
    /// # Errors
    ///
    /// [`FlowError::ChannelCount`] when C is outside 1 to ⌊1456 / (3 × N)⌋
    /// ([WIRE-15]).
    pub fn new(packet_time: PacketTime, channels: u16) -> Result<Self, FlowError> {
        check_frame_rule(packet_time, usize::from(channels))?;
        Ok(Self {
            packet_time,
            channels,
        })
    }

    /// Returns N.
    pub const fn packet_time(self) -> PacketTime {
        self.packet_time
    }

    /// Returns C.
    pub const fn channels(self) -> u16 {
        self.channels
    }

    /// Returns N × C, the number of samples in the payload.
    pub fn samples(self) -> usize {
        usize::from(self.packet_time.samples()) * usize::from(self.channels)
    }

    /// Returns the UDP payload length 16 + 3 × N × C ([WIRE-14]).
    pub fn datagram_len(self) -> usize {
        MEDIA_HEADER_LEN + BYTES_PER_SAMPLE * self.samples()
    }

    /// Returns the payload as N × C words, or the length error.
    fn words_mut(self, payload: &mut [u8]) -> Result<&mut [Word], PayloadError> {
        let actual = payload.len();
        match payload.as_chunks_mut() {
            (words, []) if words.len() == self.samples() => Ok(words),
            _ => Err(PayloadError::Length {
                expected: BYTES_PER_SAMPLE * self.samples(),
                actual,
            }),
        }
    }
}

/// Why a payload does not pack or unpack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PayloadError {
    /// The payload is not 3 × N × C bytes ([WIRE-14]).
    #[error("payload of {actual} bytes, expected {expected}")]
    Length {
        /// 3 × N × C.
        expected: usize,
        /// The length given.
        actual: usize,
    },
    /// The sample slice does not hold N × C samples.
    #[error("{actual} samples given, expected {expected}")]
    SampleCount {
        /// N × C.
        expected: usize,
        /// The number given.
        actual: usize,
    },
    /// The shape breaks the frame rule ([WIRE-15]).
    #[error(transparent)]
    Shape(#[from] FlowError),
}

impl PayloadError {
    /// Returns the error code of the `payload-packing` vector set
    /// (vectors/README.md section 3.2). The set defines only `length`; a
    /// shape outside the frame rule gives `channels`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Length { .. } | Self::SampleCount { .. } => "length",
            Self::Shape(_) => "channels",
        }
    }
}

/// Checks that a sample slice holds N × C samples.
const fn check_samples(expected: usize, actual: usize) -> Result<(), PayloadError> {
    if expected == actual {
        Ok(())
    } else {
        Err(PayloadError::SampleCount { expected, actual })
    }
}

/// Writes N × C samples as a payload: 24-bit big-endian, sample-major.
/// Implements [WIRE-12].
///
/// `samples[s × C + c]` is sample `s` of flow position `c`. `payload` is
/// the part after the 16-byte header.
///
/// # Errors
///
/// [`PayloadError::SampleCount`] or [`PayloadError::Length`] when a slice
/// does not fit the shape.
pub fn pack(
    shape: PayloadShape,
    samples: &[Sample],
    payload: &mut [u8],
) -> Result<(), PayloadError> {
    check_samples(shape.samples(), samples.len())?;
    for (word, sample) in shape.words_mut(payload)?.iter_mut().zip(samples) {
        *word = sample.to_be_bytes();
    }
    Ok(())
}

/// Reads a payload into N × C samples, in the order of [`pack`].
/// Implements the receive side of [WIRE-12] and the length check of
/// [WIRE-14].
///
/// # Errors
///
/// [`PayloadError::Length`] when `payload` is not 3 × N × C bytes, and
/// [`PayloadError::SampleCount`] when `samples` does not hold N × C.
pub fn unpack(
    shape: PayloadShape,
    payload: &[u8],
    samples: &mut [Sample],
) -> Result<(), PayloadError> {
    let words = match payload.as_chunks::<BYTES_PER_SAMPLE>() {
        (words, []) if words.len() == shape.samples() => words,
        _ => {
            return Err(PayloadError::Length {
                expected: BYTES_PER_SAMPLE * shape.samples(),
                actual: payload.len(),
            });
        }
    };
    check_samples(shape.samples(), samples.len())?;
    for (sample, word) in samples.iter_mut().zip(words) {
        *sample = Sample::from_be_bytes(*word);
    }
    Ok(())
}

/// Returns the test pattern value v(c, t) = (c mod 256) × 65 536 +
/// (t mod 65 536) as a 24-bit word (10-conformance.md section 2.4).
///
/// The high byte names the source channel and the low 16 bits name the
/// time. A channel index of 128 or more (mod 256) gives a negative sample.
pub const fn test_pattern(channel: u16, time: MediaTime) -> Sample {
    let [_, channel_low] = channel.to_be_bytes();
    let [.., time_high, time_low] = time.0.to_be_bytes();
    Sample::from_be_bytes([channel_low, time_high, time_low])
}

/// Writes a payload filled with the test pattern: flow position `p` of
/// sample `s` holds v(`source_channels[p]`, `timestamp` + s). This is the
/// `pattern` operation of the `payload-packing` vector set.
///
/// The time wraps mod 2^64, which keeps t mod 65 536 exact.
///
/// # Errors
///
/// [`PayloadError::Shape`] when the channel count breaks the frame rule,
/// and [`PayloadError::Length`] when `payload` is not 3 × N × C bytes.
pub fn pack_test_pattern(
    packet_time: PacketTime,
    source_channels: &[u16],
    timestamp: MediaTime,
    payload: &mut [u8],
) -> Result<(), PayloadError> {
    let channels = u16::try_from(source_channels.len()).unwrap_or(u16::MAX);
    let words = PayloadShape::new(packet_time, channels)?.words_mut(payload)?;
    let times = (0..).map(|s| MediaTime(timestamp.0.wrapping_add(s)));
    for (row, time) in words.chunks_exact_mut(source_channels.len()).zip(times) {
        for (word, &channel) in row.iter_mut().zip(source_channels) {
            *word = test_pattern(channel, time).to_be_bytes();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn samples(values: &[i32]) -> Vec<Sample> {
        values.iter().map(|&v| Sample::new(v).unwrap()).collect()
    }

    /// The payload of the 01 section 8 worked example.
    #[test]
    fn worked_example_payload() {
        let shape = PayloadShape::new(PacketTime::N3, 2).unwrap();
        let input = samples(&[1_193_046, -1_193_046, 1, -1, 8_388_607, -8_388_608]);
        let mut payload = [0; 18];
        pack(shape, &input, &mut payload).unwrap();
        assert_eq!(hex::encode(payload), "123456edcbaa000001ffffff7fffff800000");
        assert_eq!(shape.datagram_len(), 34);

        let mut output = [Sample::ZERO; 6];
        unpack(shape, &payload, &mut output).unwrap();
        assert_eq!(output.as_slice(), input.as_slice());
    }

    /// Each packet time at the frame rule limit, with sample-major order:
    /// sample s of position c sits at 3 × (s × C + c) ([WIRE-12]).
    #[test]
    fn frame_rule_limit_layout() {
        for packet_time in PacketTime::ALL {
            let shape = PayloadShape::new(packet_time, packet_time.max_channels()).unwrap();
            let c = usize::from(shape.channels());
            let input: Vec<Sample> = (0..shape.samples())
                .map(|i| Sample::from_bits(u32::try_from(i).unwrap()))
                .collect();
            let mut payload = vec![0; shape.datagram_len() - MEDIA_HEADER_LEN];
            assert!(payload.len() <= 1456);
            pack(shape, &input, &mut payload).unwrap();
            let (s, position) = (usize::from(packet_time.samples()) - 1, c - 1);
            let at = 3 * (s * c + position);
            assert_eq!(
                Sample::from_be_bytes(payload[at..at + 3].try_into().unwrap()),
                input[s * c + position]
            );
        }
    }

    /// The `unpack` errors: a payload one byte short and one byte long.
    #[test]
    fn unpack_rejects_wrong_lengths() {
        let shape = PayloadShape::new(PacketTime::N12, 1).unwrap();
        let mut out = [Sample::ZERO; 12];
        for len in [35, 37] {
            let err = unpack(shape, &vec![0; len], &mut out).unwrap_err();
            assert_eq!(
                err,
                PayloadError::Length {
                    expected: 36,
                    actual: len
                }
            );
            assert_eq!(err.code(), "length");
        }
        assert!(pack(shape, &[Sample::ZERO; 11], &mut [0; 36]).is_err());
        assert!(pack(shape, &[Sample::ZERO; 12], &mut [0; 35]).is_err());
    }

    /// The test pattern names the channel in the high byte and the time in
    /// the low 16 bits, so channel 256 aliases channel 0 and t wraps at
    /// 65 536.
    #[test]
    fn test_pattern_values() {
        assert_eq!(test_pattern(1, MediaTime(2)).get(), 0x01_0002);
        assert_eq!(
            test_pattern(256, MediaTime(65_536 + 5)),
            test_pattern(0, MediaTime(5))
        );
        assert_eq!(
            test_pattern(0x1ff, MediaTime(0xffff)),
            Sample::from_bits(0xff_ffff)
        );
        assert_eq!(test_pattern(128, MediaTime(0)), Sample::MIN);
    }

    /// The `pattern` operation across the 16-bit wrap, with a channel index
    /// above 255.
    #[test]
    fn test_pattern_payload_wraps() {
        let mut payload = [0; 3 * 3 * 2];
        pack_test_pattern(PacketTime::N3, &[300, 7], MediaTime(65_535), &mut payload).unwrap();
        // 300 mod 256 = 0x2c; t = 65 535, 65 536, 65 537.
        assert_eq!(hex::encode(payload), "2cffff07ffff2c00000700002c0001070001");
    }
}
