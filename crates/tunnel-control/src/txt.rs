//! The DNS-SD TXT record of a device (06-discovery-and-adoption.md section
//! 1). Pure encode and decode; the caller runs mDNS.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use tunnel_types::{DeviceId, LatencyClass, SystemId};

/// The adoption part of the TXT record: keys `st`, `sys` and `m`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TxtAdoption {
    /// `st=u`. No `sys` and no `m`.
    Unadopted,
    /// `st=a`, with `sys` and `m`.
    Adopted {
        /// `sys`: the system ID.
        system: SystemId,
        /// `m`: true when the device is the master now.
        master: bool,
    },
}

/// The TXT record of a device's `_tunnel._udp` service instance
/// ([DISC-03]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TxtRecord {
    /// `id`: the device ID, 16 hex digits.
    pub device: DeviceId,
    /// `st`, `sys` and `m`.
    pub adoption: TxtAdoption,
    /// `cls`: `hw` or `host`.
    pub class: LatencyClass,
    /// `mc`: `1` when master-capable.
    pub master_capable: bool,
    /// `model`: as in `device-info` key 1.
    pub model: String,
}

/// Why a TXT record does not decode or encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TxtError {
    /// `txtvers` is not `0`.
    #[error("unsupported txtvers")]
    Version,
    /// A required key is absent.
    #[error("TXT key `{0}` is missing")]
    Missing(&'static str),
    /// A key has a value that [DISC-03] does not allow.
    #[error("TXT key `{0}` has an invalid value")]
    Invalid(&'static str),
    /// The RDATA is not a sequence of length-prefixed strings (RFC 6763
    /// section 6.1).
    #[error("TXT RDATA is malformed")]
    Rdata,
    /// One `key=value` string is longer than 255 bytes.
    #[error("TXT string is longer than 255 bytes")]
    TooLong,
}

/// Parses `N` bytes from `2 * N` hex digits of either case.
fn parse_hex<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    fn nibble(digit: u8) -> Option<u8> {
        char::from(digit)
            .to_digit(16)
            .and_then(|value| u8::try_from(value).ok())
    }
    if text.len() != 2 * N {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(text.chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

fn flag(value: &[u8], key: &'static str) -> Result<bool, TxtError> {
    match value {
        b"1" => Ok(true),
        b"0" => Ok(false),
        _ => Err(TxtError::Invalid(key)),
    }
}

impl TxtRecord {
    /// The `key=value` pairs in [DISC-03] order, `txtvers` first. Values are
    /// ASCII; hex is lowercase with no separators.
    pub fn entries(&self) -> Vec<(&'static str, String)> {
        let bit = |b: bool| String::from(if b { "1" } else { "0" });
        let mut entries = Vec::with_capacity(8);
        entries.push(("txtvers", String::from("0")));
        entries.push(("id", format!("{:x}", self.device)));
        match self.adoption {
            TxtAdoption::Unadopted => entries.push(("st", String::from("u"))),
            TxtAdoption::Adopted { system, .. } => {
                entries.push(("st", String::from("a")));
                entries.push(("sys", format!("{system:x}")));
            }
        }
        let class = match self.class {
            LatencyClass::Hardware => "hw",
            LatencyClass::Host => "host",
        };
        entries.push(("cls", String::from(class)));
        entries.push(("mc", bit(self.master_capable)));
        if let TxtAdoption::Adopted { master, .. } = self.adoption {
            entries.push(("m", bit(master)));
        }
        entries.push(("model", self.model.clone()));
        entries
    }

    /// Encodes the TXT RDATA: each entry as a length byte then `key=value`
    /// (RFC 6763 section 6.1).
    ///
    /// # Errors
    ///
    /// [`TxtError::TooLong`] when one entry is longer than 255 bytes.
    pub fn to_rdata(&self) -> Result<Vec<u8>, TxtError> {
        let mut rdata = Vec::new();
        for (key, value) in self.entries() {
            let len = u8::try_from(key.len() + 1 + value.len()).map_err(|_| TxtError::TooLong)?;
            rdata.push(len);
            rdata.extend_from_slice(key.as_bytes());
            rdata.push(b'=');
            rdata.extend_from_slice(value.as_bytes());
        }
        Ok(rdata)
    }

    /// Decodes the TXT RDATA (RFC 6763 section 6). See
    /// [`Self::from_entries`].
    ///
    /// # Errors
    ///
    /// [`TxtError::Rdata`] when a length byte runs past the end, else the
    /// errors of [`Self::from_entries`].
    pub fn from_rdata(rdata: &[u8]) -> Result<Self, TxtError> {
        let mut entries = Vec::new();
        let mut rest = rdata;
        while let Some((&len, tail)) = rest.split_first() {
            let (entry, tail) = tail.split_at_checked(len.into()).ok_or(TxtError::Rdata)?;
            rest = tail;
            // RFC 6763 section 6.4: a string with no '=' is a key with no
            // value. No Tunnel key is valid without one.
            let (key, value) = match entry.iter().position(|&b| b == b'=') {
                Some(at) => (&entry[..at], &entry[at + 1..]),
                None => (entry, &entry[entry.len()..]),
            };
            entries.push((key, value));
        }
        Self::from_entries(entries)
    }

    /// Decodes the TXT keys. Keys compare case-insensitively, the first
    /// copy of a key wins (RFC 6763 section 6.4), and unknown keys are
    /// ignored ([DISC-04]). Hex digits of either case decode.
    ///
    /// `sys` and `m` are read only with `st=a`.
    ///
    /// # Errors
    ///
    /// [`TxtError::Version`] when `txtvers` is not `0`,
    /// [`TxtError::Missing`] for an absent key, and [`TxtError::Invalid`]
    /// for a value that [DISC-03] does not allow.
    pub fn from_entries<'a>(
        entries: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<Self, TxtError> {
        const KEYS: [&str; 8] = ["txtvers", "id", "st", "sys", "cls", "mc", "m", "model"];
        let mut values: [Option<&[u8]>; 8] = [None; 8];
        for (key, value) in entries {
            if let Some(i) = KEYS
                .iter()
                .position(|k| k.as_bytes().eq_ignore_ascii_case(key))
            {
                values[i].get_or_insert(value);
            }
        }
        let [txtvers, id, st, sys, cls, mc, m, model] = values;
        let required = |value: Option<&'a [u8]>, key| value.ok_or(TxtError::Missing(key));

        if required(txtvers, "txtvers")? != b"0" {
            return Err(TxtError::Version);
        }
        let device = parse_hex(required(id, "id")?).ok_or(TxtError::Invalid("id"))?;
        let adoption = match required(st, "st")? {
            b"u" => TxtAdoption::Unadopted,
            b"a" => TxtAdoption::Adopted {
                system: SystemId(parse_hex(required(sys, "sys")?).ok_or(TxtError::Invalid("sys"))?),
                master: flag(required(m, "m")?, "m")?,
            },
            _ => return Err(TxtError::Invalid("st")),
        };
        let class = match required(cls, "cls")? {
            b"hw" => LatencyClass::Hardware,
            b"host" => LatencyClass::Host,
            _ => return Err(TxtError::Invalid("cls")),
        };
        let model = core::str::from_utf8(required(model, "model")?)
            .map_err(|_| TxtError::Invalid("model"))?;
        Ok(Self {
            device: DeviceId(device),
            adoption,
            class,
            master_capable: flag(required(mc, "mc")?, "mc")?,
            model: model.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn record(adoption: TxtAdoption) -> TxtRecord {
        TxtRecord {
            device: DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]),
            adoption,
            class: LatencyClass::Hardware,
            master_capable: true,
            model: "Qubit 2".into(),
        }
    }

    const SYSTEM: SystemId = SystemId([
        0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d, 0x4e,
        0x5f,
    ]);

    /// [DISC-03]: exact RDATA of an adopted master, and the key set of an
    /// unadopted device.
    #[test]
    fn rdata_bytes() {
        let adopted = record(TxtAdoption::Adopted {
            system: SYSTEM,
            master: true,
        });
        let mut expected = Vec::new();
        for entry in [
            "txtvers=0",
            "id=020000fffe000001",
            "st=a",
            "sys=3b1f6c2e8d4a4f5b9c7e0a1b2c3d4e5f",
            "cls=hw",
            "mc=1",
            "m=1",
            "model=Qubit 2",
        ] {
            expected.push(u8::try_from(entry.len()).unwrap());
            expected.extend_from_slice(entry.as_bytes());
        }
        let rdata = adopted.to_rdata().unwrap();
        assert_eq!(rdata, expected);
        assert_eq!(TxtRecord::from_rdata(&rdata), Ok(adopted));

        let unadopted = record(TxtAdoption::Unadopted);
        let keys: Vec<_> = unadopted.entries().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["txtvers", "id", "st", "cls", "mc", "model"]);
        assert_eq!(
            TxtRecord::from_rdata(&unadopted.to_rdata().unwrap()),
            Ok(unadopted)
        );
    }

    /// [DISC-04] and RFC 6763 section 6.4: unknown keys are ignored, keys
    /// are case-insensitive and the first copy wins.
    #[test]
    fn lenient_keys() {
        let entries: Vec<(&[u8], &[u8])> = vec![
            (b"TXTVERS", b"0"),
            (b"future", b"x"),
            (b"Id", b"020000FFFE000001"),
            (b"id", b"ffffffffffffffff"),
            (b"st", b"u"),
            (b"m", b"bogus"),
            (b"cls", b"hw"),
            (b"mc", b"1"),
            (b"model", b"Qubit 2"),
        ];
        assert_eq!(
            TxtRecord::from_entries(entries),
            Ok(record(TxtAdoption::Unadopted))
        );
    }

    #[test]
    fn errors() {
        let decode = |entries: &[(&'static str, &'static str)]| {
            TxtRecord::from_entries(entries.iter().map(|(k, v)| (k.as_bytes(), v.as_bytes())))
        };
        let base = [
            ("txtvers", "0"),
            ("id", "020000fffe000001"),
            ("st", "u"),
            ("cls", "hw"),
            ("mc", "1"),
            ("model", "Qubit 2"),
        ];
        assert_eq!(decode(&base), Ok(record(TxtAdoption::Unadopted)));
        let mut wrong = base;
        wrong[2].1 = "a";
        assert_eq!(decode(&wrong), Err(TxtError::Missing("sys")));
        let mut wrong = base;
        wrong[0].1 = "1";
        assert_eq!(decode(&wrong), Err(TxtError::Version));
        let mut wrong = base;
        wrong[1].1 = "020000fffe00000";
        assert_eq!(decode(&wrong), Err(TxtError::Invalid("id")));
        let mut wrong = base;
        wrong[3].1 = "fpga";
        assert_eq!(decode(&wrong), Err(TxtError::Invalid("cls")));
        assert_eq!(TxtRecord::from_rdata(&[5, b'a']), Err(TxtError::Rdata));
    }
}
