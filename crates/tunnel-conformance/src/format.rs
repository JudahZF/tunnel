//! The vector file format of vectors/README.md section 2.
//!
//! Key order comes from struct field order: serde writes struct fields in
//! declaration order. So each set declares its `inputs` and `expected`
//! types with fields in the README's order (VEC-02).
//!
//! A vector is made from its inputs only: [`Vector::new`] runs the
//! [`Operation`] of the inputs through Tunnel core to get `expected`. So no
//! expected value is written by hand.

use core::fmt::Write as _;
use core::net::Ipv4Addr;

use serde::{Serialize, Serializer};
use tunnel_core::types::{Interface, MulticastRange, PacketTime, Path, SampleRate};

/// `format`.
pub const FORMAT: &str = "tunnel-vectors";
/// `format_version`.
pub const FORMAT_VERSION: u32 = 0;
/// `spec_version`: the specification version the vectors follow.
pub const SPEC_VERSION: &str = "0.1";
/// `generator`: the generator name and version.
pub const GENERATOR: &str = concat!("tunnel-core ", env!("CARGO_PKG_VERSION"));

/// One vector file (vectors/README.md section 2).
#[derive(Clone, Debug, Serialize)]
pub struct VectorFile<V> {
    /// Always [`FORMAT`].
    pub format: &'static str,
    /// [`FORMAT_VERSION`].
    pub format_version: u32,
    /// The set name; the file name without `.json`.
    pub set: &'static str,
    /// [`SPEC_VERSION`].
    pub spec_version: &'static str,
    /// [`GENERATOR`].
    pub generator: &'static str,
    /// The vectors.
    pub vectors: Vec<V>,
}

impl<V: Serialize> VectorFile<V> {
    /// Returns the file of `set` with the format header of section 2.
    pub const fn new(set: &'static str, vectors: Vec<V>) -> Self {
        Self {
            format: FORMAT,
            format_version: FORMAT_VERSION,
            set,
            spec_version: SPEC_VERSION,
            generator: GENERATOR,
            vectors,
        }
    }

    /// Renders the file as UTF-8 JSON with LF line ends, two-space indents
    /// and a final LF (VEC-02).
    ///
    /// # Panics
    ///
    /// Never: every vector type serializes to JSON (string keys only).
    pub fn render(&self) -> Rendered {
        let mut json = serde_json::to_string_pretty(self).expect("vector types serialize to JSON");
        json.push('\n');
        Rendered {
            set: self.set,
            json,
        }
    }
}

/// One operation of a vector set: its inputs and how Tunnel core computes
/// the expected output from them. The inputs hold every value that the
/// operation needs (VEC-08).
pub trait Operation: Serialize {
    /// The `op` name.
    const OP: &'static str;
    /// The `expected` object.
    type Output: Serialize;

    /// Runs the operation through Tunnel core.
    fn run(&self) -> Self::Output;
}

/// One vector.
#[derive(Clone, Debug, Serialize)]
pub struct Vector<I, E> {
    /// Unique in the set; never reused for other inputs or outputs
    /// (VEC-10).
    pub name: String,
    /// One or two sentences.
    pub description: String,
    /// The operation.
    pub op: &'static str,
    /// Every input (VEC-08).
    pub inputs: I,
    /// The expected output, or `{"error": "<code>"}` (VEC-09).
    pub expected: E,
}

/// A vector of the operation `I`.
pub type Of<I> = Vector<I, <I as Operation>::Output>;

impl<I: Operation> Vector<I, I::Output> {
    /// Makes a vector: runs `inputs` through Tunnel core for `expected`.
    pub fn new(name: impl Into<String>, description: impl Into<String>, inputs: I) -> Self {
        let expected = inputs.run();
        Self {
            name: name.into(),
            description: description.into(),
            op: I::OP,
            inputs,
            expected,
        }
    }
}

/// An `expected` object: the output, or `{"error": "<code>"}` with a code
/// of the set's error list (VEC-09).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Outcome<T> {
    /// The operation succeeded.
    Ok(T),
    /// The operation rejected the input for this reason.
    Error {
        /// The error code.
        error: &'static str,
    },
}

impl<T> From<Result<T, &'static str>> for Outcome<T> {
    fn from(result: Result<T, &'static str>) -> Self {
        result.map_or_else(|error| Self::Error { error }, Self::Ok)
    }
}

/// A byte string, written as lower-case hex with no separators (VEC-03).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hex<T = Vec<u8>>(pub T);

impl<T: AsRef<[u8]>> Serialize for Hex<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(&self.0))
    }
}

impl From<&[u8]> for Hex {
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }
}

/// An IPv4 subnet or interface as `a.b.c.d/len` (VEC-05).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    /// The address.
    pub address: Ipv4Addr,
    /// The prefix length.
    pub prefix: u8,
}

impl Serialize for Subnet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{}/{}", self.address, self.prefix))
    }
}

impl From<Subnet> for Interface {
    fn from(subnet: Subnet) -> Self {
        Self {
            address: subnet.address,
            prefix: subnet.prefix,
        }
    }
}

impl From<MulticastRange> for Subnet {
    fn from(range: MulticastRange) -> Self {
        Self {
            address: range.base,
            prefix: range.prefix,
        }
    }
}

/// Writes a path as `"a"` or `"b"`.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature of serde `serialize_with`"
)]
pub(crate) fn path<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match path {
        Path::A => "a",
        Path::B => "b",
    })
}

/// Writes a sample rate as its rate in Hz: 48000 or 96000.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature of serde `serialize_with`"
)]
pub(crate) fn rate<S: Serializer>(rate: &SampleRate, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u32(rate.hz())
}

/// Writes a packet time as its sample count: 3, 6, 12 or 24.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature of serde `serialize_with`"
)]
pub(crate) fn packet_time<S: Serializer>(
    packet_time: &PacketTime,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(packet_time.samples())
}

/// A rendered file: the set name and the exact file text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The set name.
    pub set: &'static str,
    /// The JSON text, with LF line ends, two-space indents and a final LF.
    pub json: String,
}

/// Returns the CBOR diagnostic notation (RFC 8949 section 8) of one CBOR
/// data item, for the `_edn` keys (VEC-06). A head that is longer than
/// its preferred form gets an encoding indicator (`_0` to `_3`), so a
/// vector of non-deterministic CBOR shows its fault.
///
/// Returns `None` when `bytes` is not exactly one well-formed item, or when
/// the item holds a float, which no Tunnel message has.
pub fn diagnostic(bytes: &[u8]) -> Option<String> {
    let mut reader = Diagnostic {
        bytes,
        at: 0,
        out: String::new(),
    };
    reader.item()?;
    (reader.at == bytes.len()).then_some(reader.out)
}

/// The state of [`diagnostic`].
struct Diagnostic<'b> {
    bytes: &'b [u8],
    at: usize,
    out: String,
}

/// A CBOR head: the major type and the argument. `None` is the argument of
/// an indefinite length.
struct Head {
    major: u8,
    argument: Option<u64>,
    /// The encoding indicator of RFC 8949 section 8.1, when the head is
    /// longer than needed.
    indicator: Option<u8>,
}

impl Diagnostic<'_> {
    fn take(&mut self, len: usize) -> Option<&[u8]> {
        let end = self.at.checked_add(len)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn head(&mut self) -> Option<Head> {
        let initial = *self.take(1)?.first()?;
        let (major, info) = (initial >> 5, initial & 0x1f);
        let (argument, indicator) = match info {
            0..=23 => (Some(u64::from(info)), None),
            24..=27 => {
                let size = 1_usize << (info - 24);
                let argument = self
                    .take(size)?
                    .iter()
                    .fold(0_u64, |value, &byte| (value << 8) | u64::from(byte));
                let preferred = match argument {
                    0..=23 => 0,
                    24..=0xff => 1,
                    0x100..=0xffff => 2,
                    0x1_0000..=0xffff_ffff => 4,
                    _ => 8,
                };
                (Some(argument), (size != preferred).then_some(info - 24))
            }
            31 => (None, None),
            _ => return None,
        };
        Some(Head {
            major,
            argument,
            indicator,
        })
    }

    fn indicator(&mut self, head: &Head) {
        if let Some(indicator) = head.indicator {
            let _ = write!(self.out, "_{indicator}");
        }
    }

    /// Reads items until the break code of an indefinite-length container.
    fn until_break(&mut self, mut each: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        let mut first = true;
        while *self.bytes.get(self.at)? != 0xff {
            if !first {
                self.out.push_str(", ");
            }
            first = false;
            each(self)?;
        }
        self.at += 1;
        Some(())
    }

    fn item(&mut self) -> Option<()> {
        if *self.bytes.get(self.at)? >> 5 == 7 {
            return self.simple();
        }
        let head = self.head()?;
        match (head.major, head.argument) {
            (0, Some(value)) => {
                let _ = write!(self.out, "{value}");
                self.indicator(&head);
            }
            (1, Some(value)) => {
                let _ = write!(self.out, "{}", -1 - i128::from(value));
                self.indicator(&head);
            }
            (2, Some(len)) => {
                let bytes = self.take(usize::try_from(len).ok()?)?;
                let text = hex::encode(bytes);
                let _ = write!(self.out, "h'{text}'");
                self.indicator(&head);
            }
            (3, Some(len)) => {
                let bytes = self.take(usize::try_from(len).ok()?)?;
                let text = core::str::from_utf8(bytes).ok()?.to_owned();
                let _ = write!(self.out, "{text:?}");
                self.indicator(&head);
            }
            (4, length) => {
                self.out.push('[');
                if length.is_none() {
                    self.out.push_str("_ ");
                }
                self.indicator(&head);
                if head.indicator.is_some() {
                    self.out.push(' ');
                }
                self.elements(length, Self::item)?;
                self.out.push(']');
            }
            (5, length) => {
                self.out.push('{');
                if length.is_none() {
                    self.out.push_str("_ ");
                }
                self.indicator(&head);
                if head.indicator.is_some() {
                    self.out.push(' ');
                }
                self.elements(length, |this| {
                    this.item()?;
                    this.out.push_str(": ");
                    this.item()
                })?;
                self.out.push('}');
            }
            (6, Some(tag)) => {
                let _ = write!(self.out, "{tag}(");
                self.item()?;
                self.out.push(')');
            }
            _ => return None,
        }
        Some(())
    }

    /// Major type 7: a simple value. Floats and a stray break code give
    /// `None`.
    fn simple(&mut self) -> Option<()> {
        let info = *self.take(1)?.first()? & 0x1f;
        let value = match info {
            0..=23 => info,
            24 => *self.take(1)?.first()?,
            _ => return None,
        };
        match value {
            20 => self.out.push_str("false"),
            21 => self.out.push_str("true"),
            22 => self.out.push_str("null"),
            23 => self.out.push_str("undefined"),
            other => {
                let _ = write!(self.out, "simple({other})");
            }
        }
        Some(())
    }

    /// Writes `length` elements, or the elements up to a break code.
    fn elements(
        &mut self,
        length: Option<u64>,
        mut each: impl FnMut(&mut Self) -> Option<()>,
    ) -> Option<()> {
        let Some(length) = length else {
            return self.until_break(each);
        };
        for index in 0..length {
            if index > 0 {
                self.out.push_str(", ");
            }
            each(self)?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8949 appendix A examples and the encoding indicators of section
    /// 8.1, which the `_edn` keys use (VEC-06).
    #[test]
    fn diagnostic_notation() {
        let cases = [
            ("00", "0"),
            ("1b ffffffffffffffff", "18446744073709551615"),
            ("3b ffffffffffffffff", "-18446744073709551616"),
            ("43 010203", "h'010203'"),
            ("62 225c", r#""\"\\""#),
            ("83 01 82 02 03 82 04 05", "[1, [2, 3], [4, 5]]"),
            ("a2 01 02 03 04", "{1: 2, 3: 4}"),
            ("a1 61 61 f6", r#"{"a": null}"#),
            ("9f 01 ff", "[_ 1]"),
            ("c1 1a 514b67b0", "1(1363896240)"),
            ("f4", "false"),
            ("18 05", "5_0"),
            ("b8 01 00 f5", "{_0 0: true}"),
        ];
        for (bytes, text) in cases {
            let bytes = hex::decode(bytes.replace(' ', "")).unwrap();
            assert_eq!(diagnostic(&bytes).as_deref(), Some(text));
        }
        assert_eq!(diagnostic(&[0x01, 0x02]), None, "two items");
        assert_eq!(diagnostic(&[0x82, 0x01]), None, "truncated");
        assert_eq!(diagnostic(&[0xf9, 0x3c, 0x00]), None, "float");
    }
}
