//! CBOR helpers: encode to bytes, decode with a typed error, and check the
//! deterministic encoding of RFC 8949 section 4.2.1.
//!
//! Every type of this crate encodes deterministically: maps use small
//! unsigned integer keys in ascending order, optional keys are left out when
//! absent, integers and lengths use their shortest form, and every length is
//! definite. Decoders ignore unknown map keys (README, "Conventions") and
//! reject values that break a CDDL constraint (size, range or non-empty
//! array).

use alloc::string::String;
use alloc::vec::Vec;

use minicbor::decode::{self, Decoder};
use minicbor::{Decode, Encode};

/// Errors of CBOR decoding and of the deterministic encoding check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CborError {
    /// The bytes are not well-formed CBOR, or do not match the CDDL rule.
    /// Control maps this to `MALFORMED`.
    #[error("CBOR does not match the schema")]
    Malformed,
    /// An enum value is unknown (README, "Conventions"). Control maps this to
    /// `UNKNOWN_VALUE`.
    #[error("unknown enum value")]
    UnknownValue,
    /// Bytes follow the data item.
    #[error("bytes follow the CBOR data item")]
    TrailingBytes,
    /// The data item is well-formed but not in deterministic encoding.
    #[error("CBOR is not deterministically encoded")]
    NotDeterministic,
}

impl From<decode::Error> for CborError {
    fn from(error: decode::Error) -> Self {
        if error.is_unknown_variant() {
            Self::UnknownValue
        } else {
            Self::Malformed
        }
    }
}

/// Encodes `value` to deterministic CBOR.
///
/// # Panics
///
/// Only if the `Encode` impl of `T` reports an error. Encoding to a vector
/// cannot fail for the types of this crate or for derived impls.
pub fn encode<T: Encode<()>>(value: &T) -> Vec<u8> {
    minicbor::to_vec(value).expect("encoding to a Vec does not fail")
}

/// Decodes one `T` that fills all of `bytes`.
///
/// This does not check for deterministic encoding; use
/// [`check_deterministic`] for that.
///
/// # Errors
///
/// [`CborError::UnknownValue`] for an unknown enum value,
/// [`CborError::TrailingBytes`] when bytes follow the value, and
/// [`CborError::Malformed`] for all other failures.
pub fn decode<'b, T: Decode<'b, ()>>(bytes: &'b [u8]) -> Result<T, CborError> {
    match decode_first(bytes)? {
        (value, []) => Ok(value),
        _ => Err(CborError::TrailingBytes),
    }
}

/// Decodes the first data item of `bytes` as `T`. Returns it and the bytes
/// after it, for formats where other bytes follow the item, such as the tag
/// after a control envelope ([CTL-07]).
///
/// # Errors
///
/// [`CborError::UnknownValue`] for an unknown enum value, and
/// [`CborError::Malformed`] for all other failures.
pub fn decode_first<'b, T: Decode<'b, ()>>(bytes: &'b [u8]) -> Result<(T, &'b [u8]), CborError> {
    let mut decoder = Decoder::new(bytes);
    let value = decoder.decode()?;
    let rest = bytes
        .get(decoder.position()..)
        .ok_or(CborError::Malformed)?;
    Ok((value, rest))
}

/// The deepest nesting of arrays, maps and tags that
/// [`check_deterministic`] accepts. Tunnel values nest less than 10 deep.
pub const MAX_DEPTH: usize = 32;

/// Checks that `bytes` is exactly one well-formed CBOR data item in the
/// deterministic encoding of RFC 8949 section 4.2.1: shortest form for every
/// integer, length and simple value; definite lengths only; map keys unique
/// and sorted by the bytewise order of their encodings. Supports the check of
/// [CTL-20] step 10.
///
/// No v0 CDDL rule has a floating-point value, but a later version can add
/// one under a new map key, which a v0 receiver ignores ([CTL-21]). So the
/// check accepts a float in its shortest exact form, and a NaN only as
/// `f97e00` (RFC 8949 sections 4.2.1 and 4.2.2). It rejects text that is
/// not UTF-8, and nesting deeper than [`MAX_DEPTH`].
///
/// # Errors
///
/// [`CborError::NotDeterministic`] when the item is well-formed but not
/// deterministic, [`CborError::TrailingBytes`] when bytes follow the item,
/// and [`CborError::Malformed`] otherwise.
pub fn check_deterministic(bytes: &[u8]) -> Result<(), CborError> {
    let mut reader = ItemReader { bytes, position: 0 };
    reader.item(0)?;
    if reader.position == bytes.len() {
        Ok(())
    } else {
        Err(CborError::TrailingBytes)
    }
}

/// Walks raw CBOR for [`check_deterministic`].
struct ItemReader<'b> {
    bytes: &'b [u8],
    position: usize,
}

impl<'b> ItemReader<'b> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], CborError> {
        let bytes = self.slice(N)?;
        bytes.try_into().map_err(|_| CborError::Malformed)
    }

    fn slice(&mut self, len: usize) -> Result<&'b [u8], CborError> {
        let end = self.position.checked_add(len).ok_or(CborError::Malformed)?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or(CborError::Malformed)?;
        self.position = end;
        Ok(slice)
    }

    fn item(&mut self, depth: usize) -> Result<(), CborError> {
        if depth > MAX_DEPTH {
            return Err(CborError::Malformed);
        }
        let [initial] = self.take()?;
        let major = initial >> 5;
        let info = initial & 0x1f;
        if major == 7 {
            return self.simple(info);
        }
        if info == 31 {
            // Indefinite lengths are well-formed only for strings, arrays and
            // maps, and are never deterministic.
            return Err(if (2..=5).contains(&major) {
                CborError::NotDeterministic
            } else {
                CborError::Malformed
            });
        }
        let argument = self.argument(info)?;
        let length = || usize::try_from(argument).map_err(|_| CborError::Malformed);
        match major {
            0 | 1 => Ok(()),
            2 => self.slice(length()?).map(drop),
            3 => core::str::from_utf8(self.slice(length()?)?)
                .map(drop)
                .map_err(|_| CborError::Malformed),
            4 => (0..argument).try_for_each(|_| self.item(depth + 1)),
            5 => self.map_entries(argument, depth),
            _ => self.item(depth + 1),
        }
    }

    /// Reads the argument of a head with additional information `info` < 31,
    /// and checks that it has the shortest form.
    fn argument(&mut self, info: u8) -> Result<u64, CborError> {
        let (argument, minimum) = match info {
            0..=23 => return Ok(u64::from(info)),
            24 => (u64::from(u8::from_be_bytes(self.take()?)), 24),
            25 => (u64::from(u16::from_be_bytes(self.take()?)), 1 << 8),
            26 => (u64::from(u32::from_be_bytes(self.take()?)), 1 << 16),
            27 => (u64::from_be_bytes(self.take()?), 1 << 32),
            _ => return Err(CborError::Malformed),
        };
        if argument < minimum {
            Err(CborError::NotDeterministic)
        } else {
            Ok(argument)
        }
    }

    /// Checks major type 7 with additional information `info`.
    fn simple(&mut self, info: u8) -> Result<(), CborError> {
        match info {
            0..=23 => Ok(()),
            24 => match self.take()? {
                [0..=23] => Err(CborError::NotDeterministic),
                [24..=31] => Err(CborError::Malformed),
                _ => Ok(()),
            },
            25 => match u16::from_be_bytes(self.take()?) {
                HALF_NAN => Ok(()),
                bits if bits & 0x7c00 == 0x7c00 && bits & 0x03ff != 0 => {
                    Err(CborError::NotDeterministic)
                }
                _ => Ok(()),
            },
            26 => Float::SINGLE.check(u64::from(u32::from_be_bytes(self.take()?)), &Float::HALF),
            27 => Float::DOUBLE.check(u64::from_be_bytes(self.take()?), &Float::SINGLE),
            // Reserved values (28 to 30) and a break outside an
            // indefinite-length item (31).
            _ => Err(CborError::Malformed),
        }
    }

    fn map_entries(&mut self, count: u64, depth: usize) -> Result<(), CborError> {
        let mut previous: Option<&[u8]> = None;
        for _ in 0..count {
            let start = self.position;
            self.item(depth + 1)?;
            let key = self
                .bytes
                .get(start..self.position)
                .ok_or(CborError::Malformed)?;
            if previous.is_some_and(|previous| key <= previous) {
                return Err(CborError::NotDeterministic);
            }
            previous = Some(key);
            self.item(depth + 1)?;
        }
        Ok(())
    }
}

/// The deterministic NaN: half precision `f97e00` (RFC 8949 section 4.2.2).
const HALF_NAN: u16 = 0x7e00;

/// An IEEE 754 binary format, for the shortest-form check of floats.
struct Float {
    exponent_bits: u32,
    fraction_bits: u32,
}

impl Float {
    const HALF: Self = Self {
        exponent_bits: 5,
        fraction_bits: 10,
    };
    const SINGLE: Self = Self {
        exponent_bits: 8,
        fraction_bits: 23,
    };
    const DOUBLE: Self = Self {
        exponent_bits: 11,
        fraction_bits: 52,
    };

    /// The exponent bias, which is also the largest unbiased exponent.
    const fn bias(&self) -> i32 {
        (1 << (self.exponent_bits - 1)) - 1
    }

    /// Checks a float of this format with raw `bits`: `NotDeterministic`
    /// for a NaN, and for a value that the `narrow` format holds exactly.
    fn check(&self, bits: u64, narrow: &Self) -> Result<(), CborError> {
        let all_ones = (1 << self.exponent_bits) - 1;
        let biased = (bits >> self.fraction_bits) & all_ones;
        let fraction = bits & ((1 << self.fraction_bits) - 1);
        let shorter = match biased {
            // Zero fits; a subnormal is far below the shorter range.
            0 => fraction == 0,
            // Infinity fits; a NaN is only deterministic as `f97e00`.
            b if b == all_ones => true,
            _ => {
                // The exponent field has at most 11 bits.
                let exponent = i32::try_from(biased).unwrap_or(i32::MAX) - self.bias();
                let min_normal = 1 - narrow.bias();
                let lowest = min_normal - i32::try_from(narrow.fraction_bits).unwrap_or(0);
                // The significand with its leading 1: the shorter format
                // keeps `narrow.fraction_bits` of the fraction bits, fewer
                // when the value is subnormal there.
                let significand = fraction | (1 << self.fraction_bits);
                let dropped = i64::from(self.fraction_bits - narrow.fraction_bits)
                    + i64::from((min_normal - exponent).max(0));
                (lowest..=narrow.bias()).contains(&exponent)
                    && i64::from(significand.trailing_zeros()) >= dropped
            }
        };
        if shorter {
            Err(CborError::NotDeterministic)
        } else {
            Ok(())
        }
    }
}

// ------------------------------------------------------------------ decode_with helpers
//
// The minicbor derive cannot express CDDL size, range and non-empty
// constraints. A field names one of these helpers in its `decode_with`
// attribute. A broken constraint decodes as `CborError::Malformed`.

/// Decodes a CDDL `[+ T]`: an array with at least one element.
///
/// # Errors
///
/// The decoder error, or an error when the array is empty.
pub fn non_empty<'b, C, T: Decode<'b, C>>(
    d: &mut Decoder<'b>,
    ctx: &mut C,
) -> Result<Vec<T>, decode::Error> {
    let position = d.position();
    let items: Vec<T> = Decode::decode(d, ctx)?;
    if items.is_empty() {
        Err(decode::Error::message("array must have at least one element").at(position))
    } else {
        Ok(items)
    }
}

/// Decodes an optional map value of type `[+ T]` (see [`non_empty`]).
///
/// # Errors
///
/// As [`non_empty`].
pub fn some_non_empty<'b, C, T: Decode<'b, C>>(
    d: &mut Decoder<'b>,
    ctx: &mut C,
) -> Result<Option<Vec<T>>, decode::Error> {
    non_empty(d, ctx).map(Some)
}

/// Decodes a CDDL `bstr .size (MIN..MAX)`. Only definite lengths decode.
///
/// # Errors
///
/// The decoder error, or an error when the size is out of range.
pub fn bytes<const MIN: usize, const MAX: usize>(
    d: &mut Decoder<'_>,
    _: &mut impl Sized,
) -> Result<Vec<u8>, decode::Error> {
    let position = d.position();
    let bytes = d.bytes()?;
    if (MIN..=MAX).contains(&bytes.len()) {
        Ok(bytes.to_vec())
    } else {
        Err(decode::Error::message("byte string size is out of range").at(position))
    }
}

/// Decodes an optional map value of type `tstr .size (0..MAX)`. The size
/// is in UTF-8 bytes.
///
/// # Errors
///
/// The decoder error, or an error when the text is longer than `MAX`.
pub fn some_text<const MAX: usize>(
    d: &mut Decoder<'_>,
    ctx: &mut impl Sized,
) -> Result<Option<String>, decode::Error> {
    text::<0, MAX>(d, ctx).map(Some)
}

/// Decodes a CDDL `tstr .size (MIN..MAX)`: the size is in UTF-8 bytes.
pub(crate) fn text<const MIN: usize, const MAX: usize>(
    d: &mut Decoder<'_>,
    _: &mut impl Sized,
) -> Result<String, decode::Error> {
    let position = d.position();
    let text = d.str()?;
    if (MIN..=MAX).contains(&text.len()) {
        Ok(text.into())
    } else {
        Err(decode::Error::message("text size is out of range").at(position))
    }
}

/// Decodes a CDDL `MIN..MAX` integer range that fits in a `u8`.
pub(crate) fn range_u8<const MIN: u8, const MAX: u8>(
    d: &mut Decoder<'_>,
    _: &mut impl Sized,
) -> Result<u8, decode::Error> {
    let position = d.position();
    let value = d.u8()?;
    if (MIN..=MAX).contains(&value) {
        Ok(value)
    } else {
        Err(decode::Error::message("integer is out of range").at(position))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(hex: &str) -> Result<(), CborError> {
        check_deterministic(&hex::decode(hex.replace(' ', "")).unwrap())
    }

    #[test]
    fn deterministic_check() {
        // {0: 23, 1: h'01', 24: [true, null]}
        assert_eq!(check("a300170141011818 82f5f6"), Ok(()));
        // Integer 23 in two bytes, and length 1 in two bytes.
        assert_eq!(check("1817"), Err(CborError::NotDeterministic));
        assert_eq!(check("580101"), Err(CborError::NotDeterministic));
        // Keys out of order, and a duplicate key.
        assert_eq!(check("a201000000"), Err(CborError::NotDeterministic));
        assert_eq!(check("a200000000"), Err(CborError::NotDeterministic));
        // Indefinite-length array.
        assert_eq!(check("9f00ff"), Err(CborError::NotDeterministic));
        // Truncated item, bytes after the item, a reserved simple value.
        assert_eq!(check("82 00"), Err(CborError::Malformed));
        assert_eq!(check("0000"), Err(CborError::TrailingBytes));
        assert_eq!(check("fc"), Err(CborError::Malformed));
    }

    /// [CTL-21]: a float under a key that a later version adds passes, in
    /// its shortest exact form only (RFC 8949 sections 4.2.1, 4.2.2).
    #[test]
    fn floats_in_shortest_form() {
        // {0: 1, 9: 1.0}
        assert_eq!(check("a2 00 01 09 f93c00"), Ok(()));
        // 100000.0 and 2^-25 need single; 1.1 needs double.
        assert_eq!(check("fa47c35000"), Ok(()));
        assert_eq!(check("fa33000000"), Ok(()));
        assert_eq!(check("fb3ff199999999999a"), Ok(()));
        // 1.0, 2^-24 (a half subnormal), 0.0 and infinity fit in half;
        // 1.0 in double fits in single.
        for longer in ["fa3f800000", "fa33800000", "fa00000000", "fa7f800000"] {
            assert_eq!(check(longer), Err(CborError::NotDeterministic), "{longer}");
        }
        assert_eq!(
            check("fb3ff0000000000000"),
            Err(CborError::NotDeterministic)
        );
        // NaN only as f97e00.
        assert_eq!(check("f97e00"), Ok(()));
        assert_eq!(check("f97e01"), Err(CborError::NotDeterministic));
        assert_eq!(check("fa7fc00000"), Err(CborError::NotDeterministic));
    }

    #[test]
    fn deep_nesting_is_rejected() {
        let mut bytes = alloc::vec![0x81; MAX_DEPTH + 1];
        bytes.push(0x00);
        assert_eq!(check_deterministic(&bytes), Err(CborError::Malformed));
        assert_eq!(check_deterministic(&bytes[1..]), Ok(()));
    }
}
