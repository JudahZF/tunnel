//! Set `adoption` (vectors/README.md section 3.6): the adoption key
//! exchange and key transport (06 sections 6.4 and 6.5, [DISC-26] to
//! [DISC-28]).

use serde::Serialize;
use tunnel_core::control::{
    AdoptAad, AdoptError, AdoptKey, AdoptSecret, AdoptionKey, X25519Public, X25519Secret,
};
use tunnel_core::types::{DeviceId, SampleRate, SystemId, SystemKey, cbor};

use super::{DEVICE, MASTER, SYSTEM, Seeded, system_key};
use crate::format::{self, Hex, Of, Operation, Outcome, Rendered, Vector, VectorFile};

const SET: &str = "adoption";

/// RFC 7748 section 6.1: Alice's private key (the master) and Bob's (the
/// device), and their public keys.
const ALICE_PRIVATE: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const ALICE_PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const BOB_PRIVATE: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const BOB_PUBLIC: &str = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";

/// The fields of `adopt-secret` (cddl/control.cddl).
#[derive(Clone, Serialize)]
struct Secret {
    system_key_hex: Hex<[u8; 32]>,
    #[serde(serialize_with = "format::rate")]
    sample_rate: SampleRate,
    priority2: u8,
    domain: u8,
}

impl From<&Secret> for AdoptSecret {
    fn from(secret: &Secret) -> Self {
        Self {
            system_key: SystemKey::from_bytes(secret.system_key_hex.0),
            sample_rate: secret.sample_rate,
            priority2: secret.priority2,
            ptp_domain: secret.domain,
        }
    }
}

impl From<AdoptSecret> for Secret {
    fn from(secret: AdoptSecret) -> Self {
        Self {
            system_key_hex: Hex(*secret.system_key.as_bytes()),
            sample_rate: secret.sample_rate,
            priority2: secret.priority2,
            domain: secret.ptp_domain,
        }
    }
}

/// `exchange`: the whole key exchange and key transport of one adoption.
#[derive(Clone, Serialize)]
struct Exchange {
    master_private_hex: Hex<[u8; 32]>,
    device_private_hex: Hex<[u8; 32]>,
    system_id_hex: Hex<[u8; 16]>,
    master_id_hex: Hex<[u8; 8]>,
    device_id_hex: Hex<[u8; 8]>,
    secret: Secret,
}

/// The `exchange` output.
#[derive(Serialize)]
struct Exchanged {
    master_public_hex: Hex<[u8; 32]>,
    device_public_hex: Hex<[u8; 32]>,
    shared_secret_hex: Hex<[u8; 32]>,
    derived_key_hex: Hex<[u8; 32]>,
    aad_hex: Hex<[u8; 96]>,
    adopt_secret_hex: Hex,
    adopt_key_hex: Hex,
}

impl Operation for Exchange {
    const OP: &'static str = "exchange";
    type Output = Exchanged;

    fn run(&self) -> Exchanged {
        let master = X25519Secret::from_bytes(self.master_private_hex.0);
        let device = X25519Secret::from_bytes(self.device_private_hex.0);
        let (master_public, device_public) = (master.public_key(), device.public_key());
        let shared = master
            .agree(&device_public)
            .expect("vector key pairs are contributory");
        let system = SystemId(self.system_id_hex.0);
        let key = AdoptionKey::derive(&system, &shared);
        let aad = AdoptAad::new(
            &system,
            DeviceId(self.master_id_hex.0),
            DeviceId(self.device_id_hex.0),
            &master_public,
            &device_public,
        );
        let secret = AdoptSecret::from(&self.secret);
        Exchanged {
            master_public_hex: Hex(master_public.0),
            device_public_hex: Hex(device_public.0),
            shared_secret_hex: Hex(*shared.as_bytes()),
            derived_key_hex: Hex(*key.as_bytes()),
            aad_hex: Hex(aad.0),
            adopt_secret_hex: Hex(cbor::encode(&secret)),
            adopt_key_hex: Hex(key.seal(&aad, &secret).sealed),
        }
    }
}

/// `agree`: one X25519 shared secret.
#[derive(Serialize)]
struct Agree {
    private_hex: Hex<[u8; 32]>,
    public_hex: Hex<[u8; 32]>,
}

/// The `agree` output.
#[derive(Serialize)]
struct Agreed {
    shared_secret_hex: Hex<[u8; 32]>,
}

impl Operation for Agree {
    const OP: &'static str = "agree";
    type Output = Outcome<Agreed>;

    fn run(&self) -> Outcome<Agreed> {
        X25519Secret::from_bytes(self.private_hex.0)
            .agree(&X25519Public(self.public_hex.0))
            .map(|shared| Agreed {
                shared_secret_hex: Hex(*shared.as_bytes()),
            })
            .map_err(AdoptError::vector_code)
            .into()
    }
}

/// `open-key`: decrypt an `AdoptKey` body and decode `adopt-secret`.
#[derive(Serialize)]
struct OpenKey {
    derived_key_hex: Hex<[u8; 32]>,
    aad_hex: Hex<[u8; 96]>,
    adopt_key_hex: Hex,
}

/// The `open-key` output.
#[derive(Serialize)]
struct Opened {
    secret: Secret,
}

impl Operation for OpenKey {
    const OP: &'static str = "open-key";
    type Output = Outcome<Opened>;

    fn run(&self) -> Outcome<Opened> {
        AdoptionKey::from_bytes(self.derived_key_hex.0)
            .open(
                &AdoptAad(self.aad_hex.0),
                &AdoptKey {
                    sealed: self.adopt_key_hex.0.clone(),
                },
            )
            .map(|secret| Opened {
                secret: secret.into(),
            })
            .map_err(AdoptError::vector_code)
            .into()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    Exchange(Of<Exchange>),
    Agree(Of<Agree>),
    OpenKey(Of<OpenKey>),
}

fn bytes<const N: usize>(text: &str) -> [u8; N] {
    hex::decode(text)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .expect("a hex literal of the right length")
}

/// The `adoption` file.
pub(crate) fn generate() -> Rendered {
    let mut random = Seeded::new(0x6164_6f70_7469_6f6e);
    let rfc7748 = Exchange {
        master_private_hex: Hex(bytes(ALICE_PRIVATE)),
        device_private_hex: Hex(bytes(BOB_PRIVATE)),
        system_id_hex: Hex(SYSTEM.0),
        master_id_hex: Hex(MASTER.0),
        device_id_hex: Hex(DEVICE.0),
        secret: Secret {
            system_key_hex: Hex(*system_key().as_bytes()),
            sample_rate: SampleRate::Hz96000,
            priority2: 128,
            domain: 84,
        },
    };
    let mut seeded = |sample_rate, priority2, domain| Exchange {
        master_private_hex: Hex(random.array()),
        device_private_hex: Hex(random.array()),
        system_id_hex: Hex(SystemId::from_random(random.array()).0),
        master_id_hex: Hex(DeviceId::from_random(random.array()).0),
        device_id_hex: Hex(DeviceId::from_random(random.array()).0),
        secret: Secret {
            system_key_hex: Hex(random.array()),
            sample_rate,
            priority2,
            domain,
        },
    };
    let cases = [
        (
            "rfc7748-96k",
            "The RFC 7748 section 6.1 key pairs (Alice is the master, Bob the device), the \
             example system and devices 1 and 2, at 96 kHz with priority2 128 and domain 84.",
            rfc7748.clone(),
        ),
        (
            "seeded-48k",
            "Seeded key pairs, system ID and device IDs at 48 kHz, with priority2 200 and \
             domain 0.",
            seeded(SampleRate::Hz48000, 200, 0),
        ),
        (
            "seeded-largest-values",
            "Seeded key pairs at 96 kHz with priority2 255 and domain 127, the largest values.",
            seeded(SampleRate::Hz96000, 255, 127),
        ),
    ];

    let mut vectors: Vec<Case> = cases
        .iter()
        .map(|(name, description, exchange)| {
            Case::Exchange(Vector::new(
                format!("exchange-{name}"),
                *description,
                exchange.clone(),
            ))
        })
        .collect();

    let agrees = [
        (
            "agree-rfc7748-master",
            "The master side of RFC 7748 section 6.1: Alice's private key and Bob's public key.",
            bytes(ALICE_PRIVATE),
            bytes(BOB_PUBLIC),
        ),
        (
            "agree-rfc7748-device",
            "The device side of RFC 7748 section 6.1: Bob's private key and Alice's public key \
             give the same shared secret.",
            bytes(BOB_PRIVATE),
            bytes(ALICE_PUBLIC),
        ),
        (
            "agree-zero-public-key",
            "The all-zero public key, a point of low order: the shared secret is all zero \
             (DISC-26, RFC 7748 section 6.1).",
            bytes(ALICE_PRIVATE),
            [0; 32],
        ),
        (
            "agree-order-8-public-key",
            "A public key of order 8: the shared secret is all zero (DISC-26).",
            bytes(ALICE_PRIVATE),
            bytes("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
        ),
    ];
    vectors.extend(
        agrees
            .into_iter()
            .map(|(name, description, private, public)| {
                Case::Agree(Vector::new(
                    name,
                    description,
                    Agree {
                        private_hex: Hex(private),
                        public_hex: Hex(public),
                    },
                ))
            }),
    );

    let open_key = |exchange: &Exchange| {
        let exchanged = exchange.run();
        OpenKey {
            derived_key_hex: exchanged.derived_key_hex,
            aad_hex: exchanged.aad_hex,
            adopt_key_hex: exchanged.adopt_key_hex,
        }
    };
    vectors.extend(cases.iter().map(|(name, description, exchange)| {
        Case::OpenKey(Vector::new(
            format!("open-key-{name}"),
            *description,
            open_key(exchange),
        ))
    }));

    let flipped = |mut bytes: Vec<u8>, at: usize| {
        bytes[at] ^= 0x01;
        bytes
    };
    let base = open_key(&rfc7748);
    let last = base.adopt_key_hex.0.len() - 1;
    let not_a_secret = {
        let exchanged = rfc7748.run();
        let secret = AdoptSecret {
            ptp_domain: 128,
            ..AdoptSecret::from(&rfc7748.secret)
        };
        AdoptionKey::from_bytes(exchanged.derived_key_hex.0)
            .seal(&AdoptAad(exchanged.aad_hex.0), &secret)
            .sealed
    };
    let errors = [
        (
            "open-key-ciphertext-changed",
            "The first ciphertext byte changed (DISC-27).",
            OpenKey {
                adopt_key_hex: Hex(flipped(base.adopt_key_hex.0.clone(), 0)),
                ..open_key(&rfc7748)
            },
        ),
        (
            "open-key-tag-changed",
            "The last byte of the Poly1305 tag changed (DISC-27).",
            OpenKey {
                adopt_key_hex: Hex(flipped(base.adopt_key_hex.0.clone(), last)),
                ..open_key(&rfc7748)
            },
        ),
        (
            "open-key-aad-changed",
            "The AAD with one byte of the master device ID changed: the device decrypts with \
             another master ID than the master used (DISC-27).",
            OpenKey {
                aad_hex: Hex({
                    let mut aad = base.aad_hex.0;
                    aad[23] ^= 0x01;
                    aad
                }),
                ..open_key(&rfc7748)
            },
        ),
        (
            "open-key-other-key",
            "The AdoptKey of the RFC 7748 exchange opened with the key K of another exchange \
             (DISC-27).",
            OpenKey {
                derived_key_hex: open_key(&cases[1].2).derived_key_hex,
                ..open_key(&rfc7748)
            },
        ),
        (
            "open-key-not-adopt-secret",
            "A valid ciphertext of an adopt-secret with domain 128, outside 0..127: the \
             plaintext does not match the schema (DISC-28).",
            OpenKey {
                adopt_key_hex: Hex(not_a_secret),
                ..open_key(&rfc7748)
            },
        ),
    ];
    vectors.extend(
        errors
            .into_iter()
            .map(|(name, description, open)| Case::OpenKey(Vector::new(name, description, open))),
    );

    VectorFile::new(SET, vectors).render()
}
