//! Identifiers (README, "Identifiers"; `cddl/common.cddl`, identifiers).

use core::fmt;
use core::num::NonZeroU32;

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

/// Writes `bytes` as lower-case hex digits with no separators.
fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

/// Writes 16 bytes in the RFC 9562 text form `8-4-4-4-12`.
fn write_uuid(f: &mut fmt::Formatter<'_>, bytes: &[u8; 16]) -> fmt::Result {
    let groups: [&[u8]; 5] = [
        &bytes[..4],
        &bytes[4..6],
        &bytes[6..8],
        &bytes[8..10],
        &bytes[10..],
    ];
    for (index, group) in groups.into_iter().enumerate() {
        if index > 0 {
            f.write_str("-")?;
        }
        write_hex(f, group)?;
    }
    Ok(())
}

/// Sets the locally administered bit (bit 1) and clears the group bit (bit 0)
/// of the first byte.
const fn local_unicast(mut bytes: [u8; 8]) -> [u8; 8] {
    bytes[0] = (bytes[0] | 0b10) & !0b01;
    bytes
}

/// Defines a fixed-size byte-string identifier. CBOR: `bstr .size $len`.
macro_rules! byte_id {
    ($(#[$doc:meta])* $name:ident, $len:literal, $display:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub [u8; $len]);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                $display(f, &self.0)
            }
        }

        /// Lower-case hex digits with no separators (the mDNS TXT form, DISC-03).
        impl fmt::LowerHex for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(f, &self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl TryFrom<&[u8]> for $name {
            type Error = core::array::TryFromSliceError;

            fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
                bytes.try_into().map(Self)
            }
        }

        impl<C> Encode<C> for $name {
            fn encode<W: Write>(
                &self,
                e: &mut Encoder<W>,
                _: &mut C,
            ) -> Result<(), encode::Error<W::Error>> {
                e.bytes(&self.0)?.ok()
            }
        }

        impl<'b, C> Decode<'b, C> for $name {
            fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
                let position = d.position();
                Self::try_from(d.bytes()?).map_err(|_| {
                    decode::Error::message(concat!(stringify!($name), " has the wrong length"))
                        .at(position)
                })
            }
        }
    };
}

byte_id!(
    /// System ID: 16 random bytes formatted as a `UUIDv4`, made by the master at
    /// system creation. CDDL `system-id`.
    ///
    /// `Display` gives the UUID text form. `LowerHex` gives 32 hex digits.
    SystemId,
    16,
    write_uuid
);

byte_id!(
    /// Device ID: an EUI-64 that is also the device's PTP `clockIdentity`.
    /// CDDL `device-id`.
    ///
    /// `Display` and `LowerHex` give 16 hex digits. `Ord` is the unsigned
    /// byte order that the master uses for device order (ROUTE-36).
    DeviceId,
    8,
    write_hex
);

byte_id!(
    /// Client ID: 8 random bytes with the locally administered bit set and the
    /// group bit clear (CTL-12). CDDL `client-id`.
    ClientId,
    8,
    write_hex
);

byte_id!(
    /// The sender or receiver of a control datagram: a device ID or a client
    /// ID. CDDL `sender-id`.
    ///
    /// The two forms have the same encoding, so only the context tells which
    /// one a received value is. Read it as a device with
    /// [`DeviceId::from`].
    SenderId,
    8,
    write_hex
);

byte_id!(
    /// Endpoint ID: a `UUIDv7`, stable across reboots and across active and
    /// standby devices. CDDL `endpoint-id`.
    ///
    /// `Display` gives the UUID text form. `Ord` is the unsigned byte order of
    /// ROUTE-36.
    EndpointId,
    16,
    write_uuid
);

impl SystemId {
    /// Makes a system ID from 16 random bytes. Implements step 1 of
    /// [DISC-10]: the bytes become a version 4 UUID (RFC 9562 section 5.4),
    /// with version 4 in the high nibble of byte 6 and variant `10` in the
    /// high bits of byte 8.
    pub const fn from_random(mut bytes: [u8; 16]) -> Self {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(bytes)
    }
}

impl DeviceId {
    /// Makes a device ID from 8 random bytes for a host instance that cannot
    /// derive one from a MAC address (README, "Identifiers").
    ///
    /// Sets the locally administered bit. Also clears the group bit, because a
    /// `clockIdentity` names one clock.
    pub const fn from_random(bytes: [u8; 8]) -> Self {
        Self(local_unicast(bytes))
    }
}

impl ClientId {
    /// Makes a client ID from 8 random bytes. Implements [CTL-12]: sets bit 1
    /// (locally administered) and clears bit 0 (group) of the first byte.
    pub const fn from_random(bytes: [u8; 8]) -> Self {
        Self(local_unicast(bytes))
    }
}

impl From<DeviceId> for SenderId {
    fn from(id: DeviceId) -> Self {
        Self(id.0)
    }
}

impl From<ClientId> for SenderId {
    fn from(id: ClientId) -> Self {
        Self(id.0)
    }
}

/// Reads a sender as a device. The caller knows from the context that the
/// sender is a device, for example the master of an adoption ([DISC-18]).
impl From<SenderId> for DeviceId {
    fn from(id: SenderId) -> Self {
        Self(id.0)
    }
}

/// Implements `Display` as the decimal value of a one-field numeric newtype.
macro_rules! display_number {
    ($($name:ident),*) => {
        $(impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        })*
    };
}

/// Flow ID, unique in the system. 0 is reserved, so this type cannot hold it.
/// CDDL `flow-id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(transparent)]
pub struct FlowId(#[n(0)] NonZeroU32);

impl FlowId {
    /// The lowest flow ID, 1.
    pub const MIN: Self = Self(NonZeroU32::MIN);

    /// Returns the flow ID with this value, or `None` for the reserved value 0.
    pub const fn new(id: u32) -> Option<Self> {
        match NonZeroU32::new(id) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Returns the value of the flow ID.
    pub const fn get(self) -> u32 {
        self.0.get()
    }

    /// Returns the next flow ID. Implements the wrap of [ROUTE-44]: after
    /// 2^32 − 1 comes 1, because 0 is reserved.
    #[must_use]
    pub const fn wrapping_next(self) -> Self {
        match NonZeroU32::new(self.0.get().wrapping_add(1)) {
            Some(id) => Self(id),
            None => Self::MIN,
        }
    }
}

/// Epoch: a 32-bit number that names one master's term. The higher epoch
/// wins. CDDL `epoch`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(transparent)]
pub struct Epoch(#[n(0)] pub u32);

impl Epoch {
    /// Returns the epoch one higher, as a new master term takes it (02
    /// section 7.4 rows 15, 18 and 19; ROUTE-12). `None` at `u32::MAX`.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(epoch) => Some(Self(epoch)),
            None => None,
        }
    }
}

/// Transaction ID, unique within an epoch. The master allocates them from 1
/// (ROUTE-13). 0 means "no transaction" in `txn-reply` and in
/// `table-version`. CDDL `txn-id`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(transparent)]
pub struct TxnId(#[n(0)] pub u32);

impl TxnId {
    /// "No transaction": the value of `txn-reply` key 0 when nothing changed,
    /// and of a table that no master has written.
    pub const NONE: Self = Self(0);

    /// Returns the next transaction ID of the epoch ([ROUTE-13]). `None` at
    /// `u32::MAX`.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(txn) => Some(Self(txn)),
            None => None,
        }
    }
}

/// Request ID, unique per sender for at least 60 s. CDDL `request-id`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(transparent)]
pub struct RequestId(#[n(0)] pub u32);

impl RequestId {
    /// Returns the ID of the next new request. Implements the modulo 2^32
    /// step of [CTL-22].
    #[must_use]
    pub const fn wrapping_next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Flow layout generation. Receivers compare generations for equality only.
/// CDDL `generation`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(transparent)]
pub struct Generation(#[n(0)] pub u16);

impl Generation {
    /// Returns the next generation. Implements the modulo 2^16 arithmetic of
    /// [WIRE-09]: after 65 535 comes 0.
    #[must_use]
    pub const fn wrapping_next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

display_number!(Epoch, TxnId, RequestId, Generation);

impl fmt::Display for FlowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;

    use super::*;

    #[test]
    fn display_forms() {
        let system = SystemId([
            0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d,
            0x4e, 0x5f,
        ]);
        assert_eq!(format!("{system}"), "3b1f6c2e-8d4a-4f5b-9c7e-0a1b2c3d4e5f");
        assert_eq!(format!("{system:x}"), "3b1f6c2e8d4a4f5b9c7e0a1b2c3d4e5f");

        let device = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x01]);
        assert_eq!(format!("{device}"), "020000fffe000001");
        assert_eq!(format!("{device:?}"), "DeviceId(020000fffe000001)");
    }

    #[test]
    fn random_ids_are_local_unicast() {
        assert_eq!(ClientId::from_random([0xff; 8]).0[0], 0xfe);
        assert_eq!(ClientId::from_random([0x00; 8]).0[0], 0x02);
        assert_eq!(DeviceId::from_random([0x01; 8]).0[0], 0x02);
    }

    /// [DISC-10] step 1: any 16 bytes give a version 4, variant `10` UUID.
    #[test]
    fn random_system_id_is_uuid_v4() {
        assert_eq!(
            format!("{}", SystemId::from_random([0x00; 16])),
            "00000000-0000-4000-8000-000000000000"
        );
        assert_eq!(
            format!("{}", SystemId::from_random([0xff; 16])),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
    }

    #[test]
    fn counters_wrap_as_the_spec_says() {
        let last = FlowId::new(u32::MAX).unwrap();
        assert_eq!(last.wrapping_next(), FlowId::MIN);
        assert_eq!(FlowId::new(0), None);
        assert_eq!(Generation(u16::MAX).wrapping_next(), Generation(0));
        assert_eq!(RequestId(u32::MAX).wrapping_next(), RequestId(0));
        assert_eq!(Epoch(u32::MAX).checked_next(), None);
    }
}
