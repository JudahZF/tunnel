//! Set `announce-tlv` (vectors/README.md section 3.4): the Tunnel Announce
//! TLV (02 section 6, [TIME-20] to [TIME-22]).

use core::net::{Ipv4Addr, SocketAddrV4};

use serde::{Serialize, Serializer};
use tunnel_core::ptp::{
    ANNOUNCE_LEN, Announce, AnnounceError, ClockDataSet, Correction, Flags, Header, MessageType,
    PortIdentity, TIME_SOURCE_INTERNAL_OSCILLATOR, TunnelTlv, VERSION_PTP, seal_announce,
    verify_announce,
};
use tunnel_core::types::{
    ClockRole, ControlAddresses, DeviceId, Epoch, LatencyClass, PtpTimestamp, SystemId, SystemKey,
};

use super::{DEVICE, MASTER, SYSTEM, system_key};
use crate::format::{Hex, Of, Operation, Outcome, Rendered, Vector, VectorFile};

const SET: &str = "announce-tlv";

/// `seal`: an Announce with its Tunnel TLV, sealed with the system key.
#[derive(Clone)]
struct Seal {
    key: SystemKey,
    header: Header,
    announce: Announce,
    tlv: TunnelTlv,
}

/// The `seal` inputs as the vector writes them: every header and body field
/// of the Announce with its IEEE 1588 name, then the TLV fields.
#[derive(Serialize)]
struct SealFields {
    system_key_hex: Hex<[u8; 32]>,
    version_ptp: u8,
    minor_version_ptp: u8,
    domain_number: u8,
    sdo_id: u16,
    flag_field: u16,
    correction_field: i64,
    message_type_specific: u32,
    source_port_identity: PortIdentityFields,
    sequence_id: u16,
    control_field: u8,
    log_message_interval: i8,
    origin_timestamp: TimestampFields,
    current_utc_offset: i16,
    grandmaster_priority1: u8,
    grandmaster_clock_quality: QualityFields,
    grandmaster_priority2: u8,
    grandmaster_identity_hex: Hex<[u8; 8]>,
    steps_removed: u16,
    time_source: u8,
    system_id_hex: Hex<[u8; 16]>,
    epoch: u32,
    established: bool,
    control_addrs: Vec<SocketAddrV4>,
}

#[derive(Serialize)]
struct PortIdentityFields {
    clock_identity_hex: Hex<[u8; 8]>,
    port_number: u16,
}

#[derive(Serialize)]
struct TimestampFields {
    seconds: u64,
    nanoseconds: u32,
}

#[derive(Serialize)]
struct QualityFields {
    clock_class: u8,
    clock_accuracy: u8,
    offset_scaled_log_variance: u16,
}

impl Serialize for Seal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Self {
            key,
            header,
            announce,
            tlv,
        } = self;
        let grandmaster = announce.grandmaster;
        SealFields {
            system_key_hex: Hex(*key.as_bytes()),
            version_ptp: VERSION_PTP,
            minor_version_ptp: header.minor_version,
            domain_number: header.domain,
            sdo_id: header.sdo_id,
            flag_field: header.flags.0,
            correction_field: header.correction.0,
            message_type_specific: header.message_type_specific,
            source_port_identity: PortIdentityFields {
                clock_identity_hex: Hex(header.source.clock.0),
                port_number: header.source.port,
            },
            sequence_id: header.sequence_id,
            control_field: header.control,
            log_message_interval: header.log_message_interval,
            origin_timestamp: TimestampFields {
                seconds: announce.origin_timestamp.seconds(),
                nanoseconds: announce.origin_timestamp.nanoseconds(),
            },
            current_utc_offset: announce.current_utc_offset,
            grandmaster_priority1: grandmaster.priority1,
            grandmaster_clock_quality: QualityFields {
                clock_class: grandmaster.quality.clock_class,
                clock_accuracy: grandmaster.quality.clock_accuracy,
                offset_scaled_log_variance: grandmaster.quality.offset_scaled_log_variance,
            },
            grandmaster_priority2: grandmaster.priority2,
            grandmaster_identity_hex: Hex(grandmaster.identity.0),
            steps_removed: announce.steps_removed,
            time_source: announce.time_source,
            system_id_hex: Hex(tlv.system_id.0),
            epoch: tlv.epoch.0,
            established: tlv.established,
            control_addrs: tlv.control.iter().collect(),
        }
        .serialize(serializer)
    }
}

/// The `seal` output.
#[derive(Serialize)]
struct Sealed {
    tlv_hex: Hex,
    hmac_hex: Hex<[u8; 16]>,
    announce_hex: Hex,
}

impl Seal {
    fn bytes(&self) -> Vec<u8> {
        seal_announce(&self.header, &self.announce, &self.tlv, &self.key).into_bytes()
    }
}

impl Operation for Seal {
    const OP: &'static str = "seal";
    type Output = Sealed;

    fn run(&self) -> Sealed {
        let sealed = seal_announce(&self.header, &self.announce, &self.tlv, &self.key);
        Sealed {
            tlv_hex: Hex::from(sealed.tlv()),
            hmac_hex: Hex(sealed.tag().0),
            announce_hex: Hex::from(sealed.bytes()),
        }
    }
}

/// `verify`: [TIME-22] checks 2 to 5 of an Announce, with versionPTP and
/// sdoId.
#[derive(Serialize)]
struct Verify {
    system_key_hex: Hex<[u8; 32]>,
    system_id_hex: Hex<[u8; 16]>,
    announce_hex: Hex,
}

/// The `verify` output: the TLV fields.
#[derive(Serialize)]
struct Verified {
    system_id_hex: Hex<[u8; 16]>,
    epoch: u32,
    established: bool,
    control_addrs: Vec<SocketAddrV4>,
}

impl Operation for Verify {
    const OP: &'static str = "verify";
    type Output = Outcome<Verified>;

    fn run(&self) -> Outcome<Verified> {
        let key = SystemKey::from_bytes(self.system_key_hex.0);
        verify_announce(&self.announce_hex.0, &key, SystemId(self.system_id_hex.0))
            .map(|verified| Verified {
                system_id_hex: Hex(verified.tlv.system_id.0),
                epoch: verified.tlv.epoch.0,
                established: verified.tlv.established,
                control_addrs: verified.tlv.control.iter().collect(),
            })
            .map_err(code)
            .into()
    }
}

/// The error code of the set (vectors/README.md section 3.4).
fn code(error: AnnounceError) -> &'static str {
    match error {
        AnnounceError::NoTlv => "no-tlv",
        AnnounceError::System => "system",
        AnnounceError::Hmac => "hmac",
        AnnounceError::Organization => "organization",
        AnnounceError::Length => "length",
        other => panic!("the announce-tlv set has no code for {other:?}"),
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Case {
    Seal(Of<Seal>),
    Verify(Of<Verify>),
}

/// The Announce of the 02 section 12 example: a hardware-class active
/// master with epoch 7 and one control address.
fn worked_example() -> Seal {
    let mut header = Header::new(
        MessageType::Announce,
        84,
        PortIdentity {
            clock: MASTER,
            port: 1,
        },
        0x0123,
    );
    header.flags = Flags::PTP_TIMESCALE | Flags::UTC_OFFSET_VALID;
    Seal {
        key: system_key(),
        header,
        announce: Announce {
            origin_timestamp: PtpTimestamp::new(1_790_000_000, 500_000_000)
                .expect("a valid PTP time"),
            current_utc_offset: 37,
            grandmaster: ClockDataSet::tunnel(
                MASTER,
                LatencyClass::Hardware,
                true,
                ClockRole {
                    priority1: ClockRole::PRIORITY1_MASTER,
                    priority2: ClockRole::PRIORITY2_DEFAULT,
                },
            ),
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        },
        tlv: TunnelTlv {
            system_id: SYSTEM,
            epoch: Epoch(7),
            established: true,
            control: ControlAddresses {
                a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5141),
                b: None,
            },
        },
    }
}

/// The worked example after `change`.
fn changed(change: impl FnOnce(&mut Seal)) -> Seal {
    let mut seal = worked_example();
    change(&mut seal);
    seal
}

/// Sets the device ID of the sender: sourcePortIdentity.clockIdentity and
/// grandmasterIdentity.
fn sent_by(seal: &mut Seal, device: DeviceId) {
    seal.header.source.clock = device;
    seal.announce.grandmaster.identity = device;
}

/// Replaces the hmac of a sealed Announce with the tag over its bytes, as
/// [TIME-20] computes it: correctionField and hmac set to zero.
fn reseal(bytes: &mut [u8]) {
    let hmac = bytes.len() - 16;
    let tag = system_key().tag(&[&bytes[..8], &[0; 8], &bytes[16..hmac], &[0; 16]]);
    bytes[hmac..].copy_from_slice(&tag.0);
}

/// Sets messageLength (header bytes 2 and 3) to the length of `bytes`.
fn set_message_length(bytes: &mut [u8]) {
    let length = u16::try_from(bytes.len()).expect("Announce messages are short");
    bytes[2..4].copy_from_slice(&length.to_be_bytes());
}

/// The `announce-tlv` file.
pub(crate) fn generate() -> Rendered {
    let seals = [
        (
            "worked-example",
            "The worked example of 02 section 12: a hardware-class active master \
             (priority1 1), epoch 7, established, one control address.",
            worked_example(),
        ),
        (
            "backup-two-addresses",
            "A hardware-class backup master (priority1 2) on path B (port 2) with two control \
             addresses (path A, then path B), epoch 1, established.",
            changed(|seal| {
                sent_by(seal, DEVICE);
                seal.header.source.port = 2;
                seal.header.sequence_id = 0x8000;
                seal.announce.grandmaster.priority1 = ClockRole::PRIORITY1_BACKUP;
                seal.tlv.epoch = Epoch(1);
                seal.tlv.control = ControlAddresses {
                    a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 5141),
                    b: Some(SocketAddrV4::new(Ipv4Addr::new(192, 168, 2, 20), 5141)),
                };
            }),
        ),
        (
            "claiming-largest-epoch",
            "A host-class master-capable device (priority1 128, priority2 200) in the claiming \
             state: epoch 2^32 - 1, not established, no UTC offset.",
            changed(|seal| {
                sent_by(seal, DEVICE);
                seal.header.flags = Flags::PTP_TIMESCALE;
                seal.header.sequence_id = u16::MAX;
                seal.announce.current_utc_offset = 0;
                seal.announce.grandmaster = ClockDataSet::tunnel(
                    DEVICE,
                    LatencyClass::Host,
                    true,
                    ClockRole {
                        priority1: ClockRole::PRIORITY1_MASTER_CAPABLE,
                        priority2: 200,
                    },
                );
                seal.tlv.epoch = Epoch(u32::MAX);
                seal.tlv.established = false;
            }),
        ),
        (
            "not-master-capable",
            "The data set of a device that is not master-capable: priority1 255, clockClass \
             255, clockAccuracy 0xfe (02 section 5). The TLV layout does not depend on the role.",
            changed(|seal| {
                sent_by(seal, DEVICE);
                seal.announce.grandmaster = ClockDataSet::tunnel(
                    DEVICE,
                    LatencyClass::Hardware,
                    false,
                    ClockRole {
                        priority1: ClockRole::PRIORITY1_NOT_MASTER_CAPABLE,
                        priority2: ClockRole::PRIORITY2_DEFAULT,
                    },
                );
                seal.tlv.epoch = Epoch(1);
            }),
        ),
        (
            "nonzero-correction",
            "The worked example with a non-zero correctionField. The hmac covers the message \
             with the correctionField set to zero (TIME-20), so it equals the hmac of the \
             worked example.",
            changed(|seal| seal.header.correction = Correction(0x0000_0000_0123_8000)),
        ),
    ];

    let mut vectors: Vec<Case> = seals
        .iter()
        .map(|(name, description, seal)| {
            Case::Seal(Vector::new(
                format!("seal-{name}"),
                *description,
                seal.clone(),
            ))
        })
        .collect();
    let verify = |announce: Vec<u8>| Verify {
        system_key_hex: Hex(*system_key().as_bytes()),
        system_id_hex: Hex(SYSTEM.0),
        announce_hex: Hex(announce),
    };
    vectors.extend(seals.iter().map(|(name, description, seal)| {
        Case::Verify(Vector::new(
            format!("verify-{name}"),
            *description,
            verify(seal.bytes()),
        ))
    }));

    let example = worked_example().bytes();
    let tlv = ANNOUNCE_LEN;
    let tampered = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = example.clone();
        change(&mut bytes);
        bytes
    };
    let verifies = [
        (
            "verify-correction-changed-in-transit",
            "The worked example after a transparent clock wrote the correctionField. The hmac \
             still verifies (TIME-20).",
            verify(tampered(&|bytes| {
                bytes[8..16].copy_from_slice(&0x0000_0000_0012_3456_i64.to_be_bytes());
            })),
        ),
        (
            "verify-bytes-after-message-length",
            "The worked example with 4 more UDP payload bytes after messageLength. They are not \
             part of the message (TIME-20).",
            verify(tampered(&|bytes| {
                bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            })),
        ),
        (
            "verify-tlv-reserved-flags",
            "TLV flags 0xff: established, and every reserved bit set, with a valid hmac. \
             Receivers ignore the reserved bits (02 section 6.1).",
            verify(tampered(&|bytes| {
                bytes[tlv + 30] = 0xff;
                reseal(bytes);
            })),
        ),
        (
            "verify-other-tlv-first",
            "Another TLV (tlvType 0x0003, 2 bytes) before the Tunnel TLV, with a valid hmac. \
             The Tunnel TLV is still the last TLV (TIME-22 check 2).",
            verify(tampered(&|bytes| {
                let other = [0x00, 0x03, 0x00, 0x02, 0xaa, 0xbb];
                bytes.splice(tlv..tlv, other);
                set_message_length(bytes);
                reseal(bytes);
            })),
        ),
        (
            "verify-no-tlv",
            "An Announce with no TLV: messageLength 64.",
            verify(tampered(&|bytes| {
                bytes.truncate(tlv);
                set_message_length(bytes);
            })),
        ),
        (
            "verify-other-tlv-type",
            "The Tunnel TLV with tlvType 0x8001: no TLV of type 0x8000.",
            verify(tampered(&|bytes| bytes[tlv + 1] = 0x01)),
        ),
        (
            "verify-other-organization",
            "organizationId 00 54 4e instead of 0a 54 4e.",
            verify(tampered(&|bytes| bytes[tlv + 4] = 0x00)),
        ),
        (
            "verify-other-subtype",
            "organizationSubType 00 00 02 instead of 00 00 01.",
            verify(tampered(&|bytes| bytes[tlv + 9] = 0x02)),
        ),
        (
            "verify-other-system",
            "The worked example, verified by a device of another system ID.",
            Verify {
                system_id_hex: Hex([0x11; 16]),
                ..verify(example.clone())
            },
        ),
        (
            "verify-body-changed",
            "currentUtcOffset changed from 37 to 36 after sealing.",
            verify(tampered(&|bytes| bytes[45] = 36)),
        ),
        (
            "verify-hmac-changed",
            "The last hmac byte changed.",
            verify(tampered(&|bytes| {
                if let Some(last) = bytes.last_mut() {
                    *last ^= 0x01;
                }
            })),
        ),
        (
            "verify-other-key",
            "The worked example, verified with another system key (bytes 01 to 20).",
            Verify {
                system_key_hex: Hex(core::array::from_fn(|i| {
                    u8::try_from(i + 1).expect("32 bytes")
                })),
                ..verify(example.clone())
            },
        ),
        (
            "verify-address-count-0",
            "addressCount 0 (TIME-22 check 3).",
            verify(tampered(&|bytes| bytes[tlv + 31] = 0)),
        ),
        (
            "verify-address-count-3",
            "addressCount 3 (TIME-22 check 3).",
            verify(tampered(&|bytes| bytes[tlv + 31] = 3)),
        ),
        (
            "verify-address-count-mismatch",
            "addressCount 2 with lengthField 50, which fits one address (TIME-22 check 3).",
            verify(tampered(&|bytes| bytes[tlv + 31] = 2)),
        ),
        (
            "verify-tlv-past-message-end",
            "lengthField 56: the TLV would end 6 bytes after messageLength.",
            verify(tampered(&|bytes| bytes[tlv + 3] = 56)),
        ),
    ];
    vectors.extend(
        verifies.into_iter().map(|(name, description, verify)| {
            Case::Verify(Vector::new(name, description, verify))
        }),
    );

    VectorFile::new(SET, vectors).render()
}
