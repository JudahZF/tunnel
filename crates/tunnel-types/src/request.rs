//! Content of client requests that the master's state machines process,
//! and the replies that the master gives (05-authority-and-routing.md
//! sections 5, 8 and 12; `cddl/control.cddl`).
//!
//! The request bodies that wrap these records stay in `tunnel-control`.

use alloc::vec::Vec;
use core::net::SocketAddrV4;
use core::num::NonZeroU16;

use minicbor::data::Type;
use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::id::{DeviceId, EndpointId, TxnId};
use crate::time::MediaTime;

/// Add or remove. CDDL `route-op-kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum RouteOpKind {
    /// Route each sink channel of the range to its source channel.
    #[n(0)]
    Add,
    /// Delete each route of the range.
    #[n(1)]
    Remove,
}

/// `count` consecutive channels: source `source_first + i` to sink
/// `sink_first + i`. CDDL `route-range`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
pub struct RouteRange {
    /// The source endpoint.
    #[n(0)]
    pub source: EndpointId,
    /// The first source channel.
    #[n(1)]
    pub source_first: u16,
    /// The sink endpoint.
    #[n(2)]
    pub sink: EndpointId,
    /// The first sink channel.
    #[n(3)]
    pub sink_first: u16,
    /// The number of channels, 1 to 65 535.
    #[n(4)]
    pub count: NonZeroU16,
}

/// One operation of a `RouteRequest`, applied in list order ([ROUTE-35]).
/// CDDL `route-op`: `[op, range]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
pub struct RouteOp {
    /// Add or remove.
    #[n(0)]
    pub kind: RouteOpKind,
    /// The channels.
    #[n(1)]
    pub range: RouteRange,
}

/// A change of the backup master. The value of `set-roles` key 1:
/// `device-id / null`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackupChange {
    /// `null`: the system has no backup.
    Clear,
    /// Name this device as the backup.
    Name(DeviceId),
}

impl<C> Encode<C> for BackupChange {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        match self {
            Self::Clear => e.null()?.ok(),
            Self::Name(device) => device.encode(e, ctx),
        }
    }
}

impl<'b, C> Decode<'b, C> for BackupChange {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        if d.datatype()? == Type::Null {
            d.null()?;
            Ok(Self::Clear)
        } else {
            DeviceId::decode(d, ctx).map(Self::Name)
        }
    }
}

/// Decodes `set-roles` key 1. The derived decoder of an `Option` field
/// reads null as absent, so this keeps null as [`BackupChange::Clear`].
fn some_backup<C>(d: &mut Decoder<'_>, ctx: &mut C) -> Result<Option<BackupChange>, decode::Error> {
    BackupChange::decode(d, ctx).map(Some)
}

/// Role changes that a client asks for. CDDL `set-roles`, the body of
/// `SetRoles` (ROUTE-17 to ROUTE-20). Every key is optional.
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct RoleChanges {
    /// Key 0: hand the master role to this device (handover, [ROUTE-18]).
    #[n(0)]
    pub master: Option<DeviceId>,
    /// Key 1: name or clear the backup master ([ROUTE-17]). `None`: no
    /// change.
    #[cbor(n(1), decode_with = "some_backup")]
    pub backup: Option<BackupChange>,
    /// Key 2: priority2 per device. At least one entry when present.
    #[cbor(n(2), decode_with = "crate::cbor::some_non_empty")]
    pub priority2: Option<Vec<(DeviceId, u8)>>,
}

/// The body of `TxnReply`: the master's answer to `RouteRequest`,
/// `SetActive`, `SetRoles` and `SetSystemConfig`. CDDL `txn-reply`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct TxnReply {
    /// Key 0: the transaction, 0 when the request needed no change.
    #[n(0)]
    pub txn: TxnId,
    /// Key 1: the commit time T, 0 when the request needed no change.
    #[n(1)]
    pub at: MediaTime,
    /// Key 2: the largest hardware-class latency budget B in samples, when
    /// it is above `system-config` key 0 ([NET-21]).
    #[n(2)]
    pub budget: Option<u32>,
}

impl TxnReply {
    /// `{0: 0, 1: 0}`: the request needed no change ([ROUTE-35]).
    pub const NO_CHANGE: Self = Self {
        txn: TxnId::NONE,
        at: MediaTime(0),
        budget: None,
    };
}

/// The body of `ResolveReply`: the active host of an endpoint and its
/// product channel addresses. CDDL `resolve-reply` ([ROUTE-68]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ResolveReply {
    /// Key 0: the endpoint.
    #[n(0)]
    pub endpoint: EndpointId,
    /// Key 1: its active host.
    #[n(1)]
    pub host: DeviceId,
    /// Key 2: the host's product channel address on path A.
    #[n(2)]
    pub a: SocketAddrV4,
    /// Key 3: the host's product channel address on path B, if it has one.
    #[n(3)]
    pub b: Option<SocketAddrV4>,
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::cbor::{self, CborError};

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    /// Key 1 has three states: absent, null and a device ID.
    #[test]
    fn role_changes_bytes() {
        let device = DeviceId([1, 2, 3, 4, 5, 6, 7, 8]);
        let cases = [
            (RoleChanges::default(), "a0"),
            (
                RoleChanges {
                    backup: Some(BackupChange::Clear),
                    ..RoleChanges::default()
                },
                "a1 01 f6",
            ),
            (
                RoleChanges {
                    master: Some(device),
                    backup: Some(BackupChange::Name(device)),
                    priority2: Some(vec![(device, 200)]),
                },
                "a3 00 48 0102030405060708 01 48 0102030405060708 02 81 82 48 0102030405060708 18 c8",
            ),
        ];
        for (value, hex) in cases {
            assert_eq!(cbor::encode(&value), bytes(hex));
            assert_eq!(cbor::decode(&bytes(hex)), Ok(value));
        }
        assert_eq!(
            cbor::decode::<RoleChanges>(&bytes("a1 02 80")),
            Err(CborError::Malformed)
        );
    }

    #[test]
    fn route_op_bytes() {
        let op = RouteOp {
            kind: RouteOpKind::Add,
            range: RouteRange {
                source: EndpointId([0x11; 16]),
                source_first: 0,
                sink: EndpointId([0x22; 16]),
                sink_first: 4,
                count: NonZeroU16::new(2).unwrap(),
            },
        };
        let expected = bytes(
            "82 00 85 50 11111111111111111111111111111111 00 50 22222222222222222222222222222222 04 02",
        );
        assert_eq!(cbor::encode(&op), expected);
        assert_eq!(cbor::decode(&expected), Ok(op));
    }
}
