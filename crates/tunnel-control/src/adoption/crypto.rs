//! Adoption key exchange and key transport (06-discovery-and-adoption.md
//! sections 6.4 and 6.5).
//!
//! ```text
//! shared = X25519(own private key, peer public key)
//! K      = HKDF-SHA256(salt = system ID, IKM = shared, info = "tunnel adopt v0", L = 32)
//! AAD    = system ID || master device ID || device ID || pub_M || pub_D
//! AdoptKey key 0 = ChaCha20-Poly1305(K, nonce = 12 zero bytes, AAD, adopt-secret) || tag
//! ```

use alloc::vec::Vec;
use core::fmt;

use chacha20poly1305::aead::array::Array;
use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, KeyInit, Nonce};
use hkdf::Hkdf;
use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};
use sha2::Sha256;
use tunnel_types::cbor::{self, CborError};
use tunnel_types::constants::SYSTEM_KEY_LEN;
use tunnel_types::{DeviceId, SampleRate, SystemId, SystemKey, wipe};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::body::AdoptKey;

/// The HKDF info string of 06 section 6.4: 15 ASCII bytes, no terminator.
pub const ADOPT_INFO: &[u8; 15] = b"tunnel adopt v0";

/// The length of the AAD of 06 section 6.5.
pub const ADOPT_AAD_LEN: usize = 96;

/// The length of the Poly1305 tag after the ciphertext.
const AEAD_TAG_LEN: usize = 16;

/// Errors of the adoption crypto. Each one is `ADOPT_FAILED` on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AdoptError {
    /// The X25519 shared value is all zero ([DISC-26]).
    #[error("X25519 shared secret is all zero")]
    NonContributory,
    /// The AEAD tag does not match ([DISC-27]).
    #[error("AEAD tag does not match")]
    Aead,
    /// The plaintext does not decode as `adopt-secret` ([DISC-28]).
    #[error("adopt-secret does not match the schema: {0}")]
    Secret(CborError),
}

impl AdoptError {
    /// The error name of the `adoption` vector set (vectors/README.md
    /// section 3.6). The all-zero check has no name in the set.
    pub const fn vector_code(self) -> &'static str {
        match self {
            Self::NonContributory => "contributory",
            Self::Aead => "aead",
            Self::Secret(_) => "cbor",
        }
    }
}

/// An X25519 public key. CDDL `x25519-public`: a 32-byte bstr.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct X25519Public(pub [u8; 32]);

impl<C> Encode<C> for X25519Public {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.bytes(&self.0)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for X25519Public {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        d.bytes()?
            .try_into()
            .map(Self)
            .map_err(|_| decode::Error::message("x25519-public is not 32 bytes").at(position))
    }
}

/// An ephemeral X25519 private key: `priv_M` or `priv_D`. It is made from 32
/// random bytes that the caller supplies ([DISC-11]), used for one adoption
/// ([DISC-26]), and wiped on drop. `Debug` does not show it.
pub struct X25519Secret(StaticSecret);

impl X25519Secret {
    /// Makes the private key from 32 random bytes. X25519 clamps them.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(StaticSecret::from(bytes))
    }

    /// The public key: X25519(private key, 9) (RFC 7748).
    pub fn public_key(&self) -> X25519Public {
        X25519Public(PublicKey::from(&self.0).to_bytes())
    }

    /// The shared secret with `peer` (06 section 6.4).
    ///
    /// # Errors
    ///
    /// [`AdoptError::NonContributory`] when the shared value is all zero
    /// ([DISC-26], RFC 7748 section 6.1).
    pub fn agree(&self, peer: &X25519Public) -> Result<SharedSecret, AdoptError> {
        let shared = self.0.diffie_hellman(&PublicKey::from(peer.0));
        if shared.was_contributory() {
            Ok(SharedSecret(shared))
        } else {
            Err(AdoptError::NonContributory)
        }
    }
}

impl fmt::Debug for X25519Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X25519Secret").finish_non_exhaustive()
    }
}

/// The X25519 shared secret. Wiped on drop. `Debug` does not show it.
pub struct SharedSecret(x25519_dalek::SharedSecret);

impl SharedSecret {
    /// The 32 bytes, for the `adoption` vectors.
    pub fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }
}

impl fmt::Debug for SharedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedSecret").finish_non_exhaustive()
    }
}

/// Room for an encoded `adopt-secret` (under 64 bytes) and the AEAD tag.
const SEALED_CAPACITY: usize = 128;

/// The adoption key K: 32 bytes from HKDF-SHA256 (06 section 6.4).
///
/// Drop overwrites it with zeros, best effort ([`wipe`]).
/// `Debug` does not show it.
pub struct AdoptionKey([u8; 32]);

impl AdoptionKey {
    /// Derives K = HKDF-SHA256(salt = system ID, IKM = shared, info =
    /// [`ADOPT_INFO`], L = 32). Implements 06 section 6.4.
    ///
    /// # Panics
    ///
    /// Never: 32 bytes is a valid HKDF-SHA256 output length.
    pub fn derive(system: &SystemId, shared: &SharedSecret) -> Self {
        let mut key = [0; 32];
        Hkdf::<Sha256>::new(Some(&system.0), shared.as_bytes())
            .expand(ADOPT_INFO, &mut key)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        Self(key)
    }

    /// Makes K from its bytes, for the `adoption` vector op `open-key`.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The 32 bytes, for the `adoption` vectors.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn cipher(&self) -> ChaCha20Poly1305 {
        ChaCha20Poly1305::new(&Array(self.0))
    }

    /// Encrypts `secret` for `AdoptKey` (06 section 6.5): the deterministic
    /// CBOR of `adopt-secret`, sealed with K, the all-zero nonce and `aad`.
    /// The result is the ciphertext then the 16-byte tag. Implements
    /// [DISC-27] on the master.
    ///
    /// # Panics
    ///
    /// Never: the plaintext is far below the ChaCha20-Poly1305 limit.
    pub fn seal(&self, aad: &AdoptAad, secret: &AdoptSecret) -> AdoptKey {
        // The plaintext is encrypted in place. A buffer that never grows
        // leaves no copy of the system key behind ([PROF-27]).
        let mut sealed = Vec::with_capacity(SEALED_CAPACITY);
        minicbor::encode(secret, &mut sealed).expect("encoding to a Vec does not fail");
        let tag = self
            .cipher()
            .encrypt_inout_detached(&Nonce::default(), &aad.0, sealed.as_mut_slice().into())
            .expect("adopt-secret is far below the AEAD length limit");
        sealed.extend_from_slice(&tag);
        AdoptKey { sealed }
    }

    /// Decrypts an `AdoptKey` body and decodes `adopt-secret` (06 section
    /// 6.5). Implements [DISC-27] and [DISC-28] on the device.
    ///
    /// # Errors
    ///
    /// [`AdoptError::Aead`] when the tag does not match, and
    /// [`AdoptError::Secret`] when the plaintext is not an `adopt-secret`.
    pub fn open(&self, aad: &AdoptAad, body: &AdoptKey) -> Result<AdoptSecret, AdoptError> {
        let split = body
            .sealed
            .len()
            .checked_sub(AEAD_TAG_LEN)
            .ok_or(AdoptError::Aead)?;
        let (ciphertext, tag) = body.sealed.split_at(split);
        let tag = Array::try_from(tag).map_err(|_| AdoptError::Aead)?;
        let mut plaintext: Vec<u8> = ciphertext.to_vec();
        self.cipher()
            .decrypt_inout_detached(
                &Nonce::default(),
                &aad.0,
                plaintext.as_mut_slice().into(),
                &tag,
            )
            .map_err(|_| AdoptError::Aead)?;
        let secret = cbor::decode(&plaintext).map_err(AdoptError::Secret);
        wipe(&mut plaintext);
        secret
    }
}

impl Drop for AdoptionKey {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl fmt::Debug for AdoptionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdoptionKey").finish_non_exhaustive()
    }
}

/// The AEAD associated data of 06 section 6.5: system ID (16) || master
/// device ID (8) || device ID (8) || `pub_M` (32) || `pub_D` (32).
///
/// The master device ID is the `AdoptOffer` envelope sender, and the device
/// ID is the `AdoptAccept` envelope sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AdoptAad(pub [u8; ADOPT_AAD_LEN]);

impl AdoptAad {
    /// Concatenates the five fields.
    pub fn new(
        system: &SystemId,
        master: DeviceId,
        device: DeviceId,
        master_public: &X25519Public,
        device_public: &X25519Public,
    ) -> Self {
        let mut aad = [0; ADOPT_AAD_LEN];
        let parts: [&[u8]; 5] = [
            &system.0,
            &master.0,
            &device.0,
            &master_public.0,
            &device_public.0,
        ];
        let mut at = 0;
        for part in parts {
            aad[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        Self(aad)
    }
}

/// The AEAD plaintext of `AdoptKey`. CDDL `adopt-secret`.
#[derive(Clone, Debug)]
pub struct AdoptSecret {
    /// Key 0: the system key.
    pub system_key: SystemKey,
    /// Key 1: the system sample rate.
    pub sample_rate: SampleRate,
    /// Key 2: the assigned priority2, 128 ([DISC-19]).
    pub priority2: u8,
    /// Key 3: the system's PTP domainNumber, 0 to 127.
    pub ptp_domain: u8,
}

/// `adopt-secret` with the key as bytes, for the derived codec.
#[derive(Encode, Decode)]
#[cbor(map)]
struct AdoptSecretWire {
    #[cbor(n(0), with = "minicbor::bytes")]
    system_key: [u8; SYSTEM_KEY_LEN],
    #[n(1)]
    sample_rate: SampleRate,
    #[n(2)]
    priority2: u8,
    #[cbor(n(3), decode_with = "crate::cbor_util::ptp_domain")]
    ptp_domain: u8,
}

impl<C> Encode<C> for AdoptSecret {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        let mut wire = AdoptSecretWire {
            system_key: *self.system_key.as_bytes(),
            sample_rate: self.sample_rate,
            priority2: self.priority2,
            ptp_domain: self.ptp_domain,
        };
        let result = wire.encode(e, ctx);
        wipe(&mut wire.system_key);
        result
    }
}

impl<'b, C> Decode<'b, C> for AdoptSecret {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let mut wire = AdoptSecretWire::decode(d, ctx)?;
        let secret = Self {
            system_key: SystemKey::from_bytes(wire.system_key),
            sample_rate: wire.sample_rate,
            priority2: wire.priority2,
            ptp_domain: wire.ptp_domain,
        };
        wipe(&mut wire.system_key);
        Ok(secret)
    }
}
