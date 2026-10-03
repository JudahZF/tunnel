//! 24-bit audio samples ([WIRE-12]).

/// One audio sample: a 24-bit two's complement integer. Implements the
/// sample format of [WIRE-12].
///
/// The range is −8 388 608 (`0x800000`) to 8 388 607 (`0x7FFFFF`). On the
/// wire a sample is 3 bytes, big-endian.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sample(i32);

impl Sample {
    /// Silence. Also the value of a missing sample ([TIME-48]).
    pub const ZERO: Self = Self(0);
    /// The lowest value, −8 388 608 (`0x800000`).
    pub const MIN: Self = Self(-0x80_0000);
    /// The highest value, 8 388 607 (`0x7FFFFF`).
    pub const MAX: Self = Self(0x7F_FFFF);

    /// Returns the sample with this value, or `None` outside the 24-bit
    /// range.
    pub const fn new(value: i32) -> Option<Self> {
        if value >= Self::MIN.0 && value <= Self::MAX.0 {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Returns the value of the sample.
    pub const fn get(self) -> i32 {
        self.0
    }

    /// Returns the sample whose 24-bit two's complement word is the low 24
    /// bits of `word`. Bits 24 to 31 are ignored.
    pub const fn from_bits(word: u32) -> Self {
        // Move bit 23 to bit 31, then shift back with sign extension.
        Self((word << 8).cast_signed() >> 8)
    }

    /// Returns the 3-byte big-endian wire form.
    pub const fn to_be_bytes(self) -> [u8; 3] {
        let [_, high, middle, low] = self.0.to_be_bytes();
        [high, middle, low]
    }

    /// Reads the 3-byte big-endian wire form.
    pub const fn from_be_bytes(bytes: [u8; 3]) -> Self {
        let [high, middle, low] = bytes;
        Self(i32::from_be_bytes([high, middle, low, 0]) >> 8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The extreme values and the sign boundary of [WIRE-12].
    #[test]
    fn wire_form_round_trips_at_the_limits() {
        let cases = [
            (Sample::MIN, [0x80, 0x00, 0x00]),
            (Sample::MAX, [0x7f, 0xff, 0xff]),
            (Sample::ZERO, [0x00, 0x00, 0x00]),
            (Sample(-1), [0xff, 0xff, 0xff]),
            (Sample(1), [0x00, 0x00, 0x01]),
        ];
        for (sample, bytes) in cases {
            assert_eq!(sample.to_be_bytes(), bytes);
            assert_eq!(Sample::from_be_bytes(bytes), sample);
            assert_eq!(
                Sample::from_bits(u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])),
                sample
            );
        }
        assert_eq!(Sample::new(0x80_0000), None);
        assert_eq!(Sample::new(-0x80_0001), None);
    }
}
