//! Adoption (06-discovery-and-adoption.md section 6) and system creation
//! (section 4): the key exchange and key transport, and the master and
//! device state machines.

mod crypto;
mod device;
mod master;

pub use crypto::{
    ADOPT_AAD_LEN, ADOPT_INFO, AdoptAad, AdoptError, AdoptSecret, AdoptionKey, SharedSecret,
    X25519Public, X25519Secret,
};
pub use device::{ADOPTION_TIMEOUT, AdoptedSystem, DeviceAdoption, NewSystem, SystemSeed};
pub use master::{AdoptingSystem, Identified, MasterAdoption, MasterStep, OutboundRequest};

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use chacha20poly1305::aead::array::Array;
    use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, KeyInit, Nonce};
    use tunnel_types::{
        Capabilities, ClockRole, Epoch, ErrorCode, RequestId, SampleRate, SystemConfig, SystemId,
        cbor,
    };

    use super::*;
    use crate::body::{
        AdoptKey, AdoptOffer, AdoptRequest, AdoptionState, CreateSystem, IdentifyReply, Message,
    };
    use crate::cache::DuplicateCache;
    use crate::control::{AuthorityView, Control, InboundRequest, Local, Received, Role};
    use crate::envelope::{Header, Membership};
    use crate::registry::MessageType;
    use crate::test_util::{
        DEVICE, DEVICE_ADDR, MASTER, MASTER_ADDR, SYSTEM, SYSTEM_HEX, at_ms, capabilities, hex,
        info, system_key,
    };

    /// RFC 7748 section 6.1: Alice is the master, Bob the device.
    const MASTER_PRIVATE: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
    const MASTER_PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
    const DEVICE_PRIVATE: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
    const DEVICE_PUBLIC: &str = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";
    const SHARED: &str = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";
    /// HKDF-SHA256 and ChaCha20-Poly1305 outputs from an independent
    /// implementation (checked against RFC 8439 section 2.8.2).
    const DERIVED_KEY: &str = "0b4ddd20ef49e564cc3d81e2e5d7dc67f9e9f4fab758c5044493c8704b0828f6";
    const ADOPT_SECRET: &str = "a4 00 58 20 000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f \
                                01 1a 00017700 02 18 80 03 18 54";
    const ADOPT_KEY: &str = "0822c898d8669e6d5a3f4bce34b40a43bb1ca107f9afa3b29858e8a08e41fc7f\
                             7d68e2833688144bcbb3ed964419f8492acb6dede3df12bd939febfb625ed6a8";

    fn bytes32(text: &str) -> [u8; 32] {
        hex(text).try_into().unwrap()
    }

    fn secret(rate: SampleRate) -> AdoptSecret {
        AdoptSecret {
            system_key: system_key(),
            sample_rate: rate,
            priority2: 128,
            ptp_domain: 84,
        }
    }

    fn aad() -> AdoptAad {
        AdoptAad::new(
            &SYSTEM,
            MASTER,
            DEVICE,
            &X25519Public(bytes32(MASTER_PUBLIC)),
            &X25519Public(bytes32(DEVICE_PUBLIC)),
        )
    }

    /// 06 sections 6.4 and 6.5, byte for byte: the `adoption` vector op
    /// `exchange`.
    #[test]
    fn key_exchange_is_byte_exact() {
        let master = X25519Secret::from_bytes(bytes32(MASTER_PRIVATE));
        let device = X25519Secret::from_bytes(bytes32(DEVICE_PRIVATE));
        assert_eq!(master.public_key(), X25519Public(bytes32(MASTER_PUBLIC)));
        assert_eq!(device.public_key(), X25519Public(bytes32(DEVICE_PUBLIC)));
        let shared = master.agree(&device.public_key()).unwrap();
        assert_eq!(shared.as_bytes(), &bytes32(SHARED));
        assert_eq!(
            device.agree(&master.public_key()).unwrap().as_bytes(),
            &bytes32(SHARED)
        );

        let key = AdoptionKey::derive(&SYSTEM, &shared);
        assert_eq!(key.as_bytes(), &bytes32(DERIVED_KEY));
        assert_eq!(
            aad().0.as_slice(),
            hex(&[
                SYSTEM_HEX,
                "020000fffe000001",
                "020000fffe000002",
                MASTER_PUBLIC,
                DEVICE_PUBLIC
            ]
            .concat())
        );
        let plaintext = secret(SampleRate::Hz96000);
        assert_eq!(cbor::encode(&plaintext), hex(ADOPT_SECRET));
        let sealed = key.seal(&aad(), &plaintext);
        assert_eq!(sealed.sealed, hex(ADOPT_KEY));

        // `open-key`.
        let opened = AdoptionKey::from_bytes(bytes32(DERIVED_KEY))
            .open(&aad(), &sealed)
            .unwrap();
        assert_eq!(opened.system_key.as_bytes(), system_key().as_bytes());
        assert_eq!(
            (opened.sample_rate, opened.priority2, opened.ptp_domain),
            (SampleRate::Hz96000, 128, 84)
        );
    }

    /// [DISC-27], [DISC-28]: a changed ciphertext byte, tag byte or AAD
    /// fails; a plaintext that is not `adopt-secret` fails as `cbor`.
    #[test]
    fn open_key_errors() {
        let key = AdoptionKey::from_bytes(bytes32(DERIVED_KEY));
        let sealed = AdoptKey {
            sealed: hex(ADOPT_KEY),
        };
        for at in [0, sealed.sealed.len() - 1] {
            let mut changed = sealed.clone();
            changed.sealed[at] ^= 0x01;
            assert_eq!(
                key.open(&aad(), &changed).map(|_| ()),
                Err(AdoptError::Aead)
            );
        }
        let other = AdoptAad::new(
            &SYSTEM,
            MASTER,
            MASTER,
            &X25519Public([0; 32]),
            &X25519Public([0; 32]),
        );
        assert_eq!(key.open(&other, &sealed).map(|_| ()), Err(AdoptError::Aead));

        let mut plaintext = hex("a0");
        let tag = ChaCha20Poly1305::new(&Array(*key.as_bytes()))
            .encrypt_inout_detached(&Nonce::default(), &aad().0, plaintext.as_mut_slice().into())
            .unwrap();
        let not_a_secret = AdoptKey {
            sealed: [plaintext.as_slice(), &tag].concat(),
        };
        let error = key.open(&aad(), &not_a_secret).map(|_| ()).unwrap_err();
        assert!(matches!(error, AdoptError::Secret(_)));
        assert_eq!(error.vector_code(), "cbor");
    }

    /// [DISC-26]: an all-zero shared value is rejected.
    #[test]
    fn all_zero_shared_secret() {
        let master = X25519Secret::from_bytes(bytes32(MASTER_PRIVATE));
        assert_eq!(
            master.agree(&X25519Public([0; 32])).map(|_| ()),
            Err(AdoptError::NonContributory)
        );
    }

    fn adopting_system() -> AdoptingSystem {
        AdoptingSystem {
            system: SYSTEM,
            key: system_key(),
            sample_rate: SampleRate::Hz96000,
            ptp_domain: 84,
            master: MASTER,
        }
    }

    fn no_authority() -> AuthorityView {
        AuthorityView {
            accepted_epoch: Epoch(0),
            grandmaster: None,
            role: Role::Master,
        }
    }

    /// The unadopted device's answer to one adoption request.
    fn device_answer(
        control: &mut Control,
        adoption: &mut DeviceAdoption,
        adopted: &mut Option<AdoptedSystem>,
        inbound: &InboundRequest,
    ) -> crate::control::Transmit {
        let now = at_ms(0);
        let device = Local {
            id: DEVICE.into(),
            membership: Membership::Unadopted,
            epoch: Epoch(0),
        };
        let reply = match &inbound.message {
            Message::Identify => Message::IdentifyReply(IdentifyReply {
                info: info(),
                capabilities: capabilities(),
                state: adoption.state(),
                system: None,
            }),
            Message::AdoptOffer(offer) => adoption
                .on_offer(now, inbound, offer, bytes32(DEVICE_PRIVATE))
                .map_or_else(|code| Message::Error(code.into()), Message::AdoptAccept),
            Message::AdoptKey(sealed) => {
                match adoption.on_key(now, DEVICE, sealed, &capabilities().sample_rates) {
                    Ok(system) => {
                        // DISC-24: AdoptDone goes under the new system.
                        let new = Local {
                            membership: Membership::Member {
                                system: system.system,
                                key: &system.system_key,
                            },
                            ..device
                        };
                        let done = control.respond(now, &new, inbound, &Message::AdoptDone);
                        *adopted = Some(system.clone());
                        return done.unwrap();
                    }
                    Err(code) => Message::Error(code.into()),
                }
            }
            other => panic!("unexpected {other:?}"),
        };
        control.respond(now, &device, inbound, &reply).unwrap()
    }

    /// Runs the sequence of 06 section 6.1 between a master and an unadopted
    /// device through two [`Control`]s. `tamper` may change each request
    /// datagram before the device gets it.
    fn adopt(
        mut tamper: impl FnMut(MessageType, &mut Vec<u8>),
    ) -> (MasterStep, DeviceAdoption, Option<AdoptedSystem>) {
        let key = system_key();
        let master = Local {
            id: MASTER.into(),
            membership: Membership::Member {
                system: SYSTEM,
                key: &key,
            },
            epoch: Epoch(3),
        };
        let mut master_control = Control::new(RequestId(500), DuplicateCache::MASTER_ENTRIES);
        let mut device_control = Control::new(RequestId(7), DuplicateCache::DEVICE_ENTRIES);
        let mut adoption = DeviceAdoption::unadopted();
        let mut adopted: Option<AdoptedSystem> = None;
        let request = AdoptRequest {
            device: DEVICE,
            address: DEVICE_ADDR,
        };
        let mut step = MasterAdoption::start(&request, adopting_system(), bytes32(MASTER_PRIVATE));
        let now = at_ms(0);
        while let MasterStep::Continue(state, outbound) = step {
            assert_eq!(state.device(), DEVICE);
            let (_, mut sent) = master_control
                .requests
                .send(
                    now,
                    &master,
                    outbound.destination,
                    outbound.to,
                    &outbound.message,
                )
                .unwrap();
            let message_type = outbound.message.message_type();
            if message_type == MessageType::AdoptKey {
                // The AdoptKey of the RFC 7748 key pairs is the vector value.
                assert!(sent.datagram.ends_with(&hex(ADOPT_KEY)));
            }
            tamper(message_type, &mut sent.datagram);
            let device = Local {
                id: DEVICE.into(),
                membership: Membership::Unadopted,
                epoch: Epoch(0),
            };
            let Received::Request(inbound) =
                device_control.receive(now, &device, &no_authority(), MASTER_ADDR, &sent.datagram)
            else {
                panic!("device dropped {message_type:?}")
            };
            let reply = device_answer(&mut device_control, &mut adoption, &mut adopted, &inbound);
            let Received::Response(response) =
                master_control.receive(now, &master, &no_authority(), DEVICE_ADDR, &reply.datagram)
            else {
                panic!("master dropped the reply to {message_type:?}")
            };
            if response.message == Message::AdoptDone {
                // DISC-24: new system, epoch 0, to the master, tagged.
                assert_eq!(response.header.system, Some(SYSTEM));
                assert_eq!(response.header.epoch, Epoch(0));
                assert_eq!(response.header.to, Some(MASTER.into()));
            }
            step = (*state).on_response(&response);
        }
        (step, adoption, adopted)
    }

    /// The whole exchange of 06 section 6.1 ([DISC-18] to [DISC-27]),
    /// CT-DISC-03 and CT-DISC-05.
    #[test]
    fn adoption_end_to_end() {
        let (step, adoption, adopted) = adopt(|_, _| {});
        assert!(matches!(
            step,
            MasterStep::Adopted(Identified { device: DEVICE, .. })
        ));
        assert_eq!(adoption.state(), AdoptionState::Adopted);
        let adopted = adopted.unwrap();
        assert_eq!(adopted.system, SYSTEM);
        assert_eq!(adopted.system_key.as_bytes(), system_key().as_bytes());
        assert_eq!(adopted.sample_rate, SampleRate::Hz96000);
        assert_eq!((adopted.priority2, adopted.ptp_domain), (128, 84));
        assert_eq!(
            (adopted.master, adopted.master_address),
            (MASTER, MASTER_ADDR)
        );
    }

    /// CT-DISC-04: a bad AEAD tag, and a wrong system ID in `AdoptOffer`,
    /// fail with `ADOPT_FAILED` and leave the device unadopted.
    #[test]
    fn adoption_failures() {
        let failed = MasterStep::Failed(tunnel_types::ErrorBody {
            device: Some(DEVICE),
            ..ErrorCode::AdoptFailed.into()
        });
        let bad_tag = |ty: MessageType, datagram: &mut Vec<u8>| {
            if ty == MessageType::AdoptKey {
                *datagram.last_mut().unwrap() ^= 1;
            }
        };
        let wrong_system = |ty: MessageType, datagram: &mut Vec<u8>| {
            if ty == MessageType::AdoptOffer {
                let at = datagram.windows(16).position(|w| w == SYSTEM.0).unwrap();
                datagram[at] ^= 1;
            }
        };
        for tamper in [bad_tag as fn(MessageType, &mut Vec<u8>), wrong_system] {
            let (step, adoption, adopted) = adopt(tamper);
            assert_eq!(alloc::format!("{step:?}"), alloc::format!("{failed:?}"));
            assert_eq!(adoption.state(), AdoptionState::Unadopted);
            assert_eq!(adoption.next_deadline(), None);
            assert!(adopted.is_none());
        }
    }

    fn offer_request(request: u32) -> (InboundRequest, AdoptOffer) {
        let offer = AdoptOffer {
            system: SYSTEM,
            public: X25519Public(bytes32(MASTER_PUBLIC)),
        };
        let inbound = InboundRequest {
            source: MASTER_ADDR,
            header: Header {
                system: None,
                sender: MASTER.into(),
                to: Some(DEVICE.into()),
                epoch: Epoch(0),
                request: RequestId(request),
            },
            message: Message::AdoptOffer(offer),
        };
        (inbound, offer)
    }

    /// The table of [DISC-22].
    #[test]
    fn device_adoption_table() {
        let rates = [SampleRate::Hz96000];
        let mut adoption = DeviceAdoption::unadopted();
        let sealed = AdoptKey {
            sealed: hex(ADOPT_KEY),
        };
        assert_eq!(
            adoption
                .on_key(at_ms(0), DEVICE, &sealed, &rates)
                .map(|_| ()),
            Err(ErrorCode::BadState)
        );

        let (first, offer) = offer_request(1);
        let accept = adoption
            .on_offer(at_ms(0), &first, &offer, bytes32(DEVICE_PRIVATE))
            .unwrap();
        assert_eq!(accept.public, X25519Public(bytes32(DEVICE_PUBLIC)));
        assert_eq!(adoption.next_deadline(), Some(at_ms(10_000)));
        let (second, _) = offer_request(2);
        assert_eq!(
            adoption.on_offer(at_ms(1), &second, &offer, [7; 32]),
            Err(ErrorCode::Busy)
        );
        assert_eq!(
            adoption.on_offer(at_ms(2), &first, &offer, [7; 32]),
            Ok(accept)
        );
        let create = CreateSystem {
            sample_rate: SampleRate::Hz96000,
            ptp_domain: None,
        };
        let seed = SystemSeed {
            system_id: [0; 16],
            system_key: [0; 32],
        };
        assert_eq!(
            adoption
                .on_create_system(&create, &capabilities(), seed)
                .map(|_| ()),
            Err(ErrorCode::Busy)
        );

        // The adoption timer.
        adoption.on_timeout(at_ms(9_999));
        assert_eq!(adoption.next_deadline(), Some(at_ms(10_000)));
        adoption.on_timeout(at_ms(10_000));
        assert_eq!(adoption.next_deadline(), None);
        assert_eq!(
            adoption
                .on_key(at_ms(10_001), DEVICE, &sealed, &rates)
                .map(|_| ()),
            Err(ErrorCode::BadState)
        );

        // An unsupported rate gets CAPABILITY and wipes the offer.
        adoption
            .on_offer(at_ms(0), &first, &offer, bytes32(DEVICE_PRIVATE))
            .unwrap();
        let key = AdoptionKey::from_bytes(bytes32(DERIVED_KEY));
        let at_48k = key.seal(&aad(), &secret(SampleRate::Hz48000));
        assert_eq!(
            adoption
                .on_key(at_ms(1), DEVICE, &at_48k, &rates)
                .map(|_| ()),
            Err(ErrorCode::Capability)
        );
        assert_eq!(adoption.state(), AdoptionState::Unadopted);
        assert_eq!(adoption.next_deadline(), None);

        // Adopted: AdoptOffer, AdoptKey and CreateSystem get ADOPTED.
        adoption
            .on_offer(at_ms(0), &first, &offer, bytes32(DEVICE_PRIVATE))
            .unwrap();
        assert!(adoption.on_key(at_ms(1), DEVICE, &sealed, &rates).is_ok());
        assert_eq!(
            adoption.on_offer(at_ms(2), &second, &offer, [7; 32]),
            Err(ErrorCode::Adopted)
        );
        assert_eq!(
            adoption
                .on_key(at_ms(2), DEVICE, &sealed, &rates)
                .map(|_| ()),
            Err(ErrorCode::Adopted)
        );
        assert_eq!(
            adoption
                .on_create_system(&create, &capabilities(), seed)
                .map(|_| ()),
            Err(ErrorCode::Adopted)
        );
        adoption.release();
        assert_eq!(adoption.state(), AdoptionState::Unadopted);
    }

    /// [DISC-10]: the order of the checks, and the new system.
    #[test]
    fn system_creation() {
        let seed = SystemSeed {
            system_id: [0xff; 16],
            system_key: [0x5a; 32],
        };
        let create = CreateSystem {
            sample_rate: SampleRate::Hz96000,
            ptp_domain: None,
        };
        let not_capable = Capabilities {
            master_capable: false,
            ..capabilities()
        };
        let at_48k = CreateSystem {
            sample_rate: SampleRate::Hz48000,
            ..create
        };
        let mut adoption = DeviceAdoption::unadopted();
        assert_eq!(
            adoption
                .on_create_system(&create, &not_capable, seed)
                .map(|_| ()),
            Err(ErrorCode::Capability)
        );
        assert_eq!(
            adoption
                .on_create_system(&at_48k, &capabilities(), seed)
                .map(|_| ()),
            Err(ErrorCode::Capability)
        );
        let high = CreateSystem {
            ptp_domain: Some(128),
            ..create
        };
        assert_eq!(
            adoption
                .on_create_system(&high, &capabilities(), seed)
                .map(|_| ()),
            Err(ErrorCode::Malformed)
        );

        let new = adoption
            .on_create_system(&create, &capabilities(), seed)
            .unwrap();
        let mut expected_id = [0xff; 16];
        expected_id[6] = 0x4f;
        expected_id[8] = 0xbf;
        assert_eq!(new.system, SystemId(expected_id));
        assert_eq!(new.system_key.as_bytes(), &[0x5a; 32]);
        assert_eq!(new.ptp_domain, 84);
        assert_eq!(
            new.clock_role,
            ClockRole {
                priority1: 1,
                priority2: 128
            }
        );
        assert_eq!(
            new.system_config,
            SystemConfig::defaults(SampleRate::Hz96000)
        );
        assert_eq!(new.epoch, Epoch(1));
        assert_eq!(adoption.state(), AdoptionState::Adopted);
    }
}
