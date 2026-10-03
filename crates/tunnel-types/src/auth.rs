//! System key and HMAC tags: HMAC-SHA256 truncated to the first 16 bytes.
//!
//! Control datagrams ([CTL-13], [CTL-14]), product datagrams and the Tunnel
//! Announce TLV ([TIME-20]) all use this tag.

use core::fmt;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::constants::{SYSTEM_KEY_LEN, TAG_LEN};

/// SHA-256 block size, the HMAC key size of the infallible constructor.
const SHA256_BLOCK_LEN: usize = 64;

/// The secret 32-byte system key, made by the master at system creation.
///
/// `Debug` does not show the key. Each copy is overwritten with zeros when
/// it is dropped, best effort, so the key does not stay in freed memory
/// after release ([PROF-27]).
#[derive(Clone)]
pub struct SystemKey([u8; SYSTEM_KEY_LEN]);

impl SystemKey {
    /// Makes a system key from its bytes.
    pub const fn from_bytes(bytes: [u8; SYSTEM_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Returns the key bytes, for storage and for `adopt-secret`.
    pub const fn as_bytes(&self) -> &[u8; SYSTEM_KEY_LEN] {
        &self.0
    }

    /// Returns the first 16 bytes of HMAC-SHA256(system key, M), where M is
    /// the concatenation of `parts`.
    ///
    /// Parts let a caller replace fields with zeros without a copy, as
    /// [TIME-20] needs for the correction field and the hmac field.
    pub fn tag(&self, parts: &[&[u8]]) -> Tag {
        // HMAC pads a key shorter than the block with zeros (RFC 2104,
        // section 2). So the key followed by zeros to the block size gives
        // the same MAC, and that form has an infallible constructor.
        let mut key = [0; SHA256_BLOCK_LEN];
        key[..SYSTEM_KEY_LEN].copy_from_slice(&self.0);
        let mut mac = Hmac::<Sha256>::new(&key.into());
        wipe(&mut key);
        for part in parts {
            mac.update(part);
        }
        let full = mac.finalize().into_bytes();
        let mut tag = [0; TAG_LEN];
        tag.copy_from_slice(&full[..TAG_LEN]);
        Tag(tag)
    }

    /// Checks `tag` against the tag of `parts`, in constant time. A `tag` of
    /// the wrong length does not match.
    ///
    /// # Errors
    ///
    /// [`TagMismatch`] when the tags differ.
    pub fn verify(&self, parts: &[&[u8]], tag: &[u8]) -> Result<(), TagMismatch> {
        if bool::from(self.tag(parts).0.as_slice().ct_eq(tag)) {
            Ok(())
        } else {
            Err(TagMismatch)
        }
    }
}

impl Drop for SystemKey {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Overwrites `bytes` with zeros, best effort: `black_box` keeps the
/// compiler from removing the store to memory that is not read again.
pub fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    core::hint::black_box(bytes);
}

impl fmt::Debug for SystemKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemKey").finish_non_exhaustive()
    }
}

/// A 16-byte authentication tag. `==` compares in constant time.
#[derive(Clone, Copy)]
pub struct Tag(pub [u8; TAG_LEN]);

impl PartialEq for Tag {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for Tag {}

impl fmt::Debug for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tag(")?;
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))?;
        f.write_str(")")
    }
}

/// The tag of a datagram or TLV does not match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("HMAC tag does not match")]
pub struct TagMismatch;

#[cfg(test)]
mod tests {
    use super::*;

    /// The Announce of the worked example in 02 section 12: 118 bytes, with
    /// the correction field (bytes 8 to 15, already zero) and the hmac field
    /// (bytes 102 to 117) set to zero.
    const ANNOUNCE: &str = "0b1200765400000c0000000000000000\
                            00000000020000fffe00000100010123\
                            05fe00006ab13b801dcd650000250001\
                            f822ffff80020000fffe0000010000a0\
                            800000320a544e0000013b1f6c2e8d4a\
                            4f5b9c7e0a1b2c3d4e5f000000070101\
                            c0a8010a1415";
    const HMAC: &str = "781ea8a8f5cdd5e777676eb5b90c954d";

    fn key() -> SystemKey {
        SystemKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()))
    }

    #[test]
    fn announce_tlv_worked_example() {
        let message = hex::decode(ANNOUNCE).unwrap();
        assert_eq!(message.len(), 102);
        let expected: [u8; TAG_LEN] = hex::decode(HMAC).unwrap().try_into().unwrap();

        let tag = key().tag(&[&message, &[0; TAG_LEN]]);
        assert_eq!(tag, Tag(expected));
        assert_eq!(key().verify(&[&message, &[0; TAG_LEN]], &expected), Ok(()));

        let mut wrong = expected;
        wrong[15] ^= 1;
        assert_eq!(
            key().verify(&[&message, &[0; TAG_LEN]], &wrong),
            Err(TagMismatch)
        );
        assert_eq!(
            key().verify(&[&message, &[0; TAG_LEN]], &expected[..15]),
            Err(TagMismatch)
        );
    }
}
