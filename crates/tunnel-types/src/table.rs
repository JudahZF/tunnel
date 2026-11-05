//! The device table, the staged changes of a transaction and the Stage
//! chunks that carry them (05-authority-and-routing.md sections 7 and 9;
//! 04-control-protocol.md section 9; `cddl/control.cddl`).

use alloc::vec::Vec;

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::common::{FlowRx, FlowTx};
use crate::config::SystemConfig;
use crate::constants::MAX_CHUNK_DATA;
use crate::id::{EndpointId, Epoch, FlowId, TxnId};
use crate::policy::RoutePolicy;
use crate::protect::ProtectGroups;

/// The (epoch, txn) of the last commit applied to a device table. CDDL
/// `table-version`: `[epoch, txn]`.
///
/// `Ord` compares the epoch, then the transaction (ROUTE-26, ROUTE-28). The
/// default `[0, 0]` means that no master has written the table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
pub struct TableVersion {
    /// The epoch of the master that committed.
    #[n(0)]
    pub epoch: Epoch,
    /// The transaction.
    #[n(1)]
    pub txn: TxnId,
}

/// PTP priorities of a device. CDDL `clock-role`: `[priority1, priority2]`.
///
/// Decoding accepts any `u8`. Stage validation rejects priority1 values that
/// do not fit the device ([TIME-17], ROUTE-52).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
pub struct ClockRole {
    /// PTP priority1: the role (02 section 5).
    #[n(0)]
    pub priority1: u8,
    /// PTP priority2: the stored fallback priority.
    #[n(1)]
    pub priority2: u8,
}

impl ClockRole {
    /// priority1 of the active master.
    pub const PRIORITY1_MASTER: u8 = 1;
    /// priority1 of the backup master.
    pub const PRIORITY1_BACKUP: u8 = 2;
    /// priority1 of another master-capable device.
    pub const PRIORITY1_MASTER_CAPABLE: u8 = 128;
    /// priority1 of a device that is not master-capable.
    pub const PRIORITY1_NOT_MASTER_CAPABLE: u8 = 255;
    /// Default priority2 ([TIME-17], DISC-19).
    pub const PRIORITY2_DEFAULT: u8 = 128;
}

/// The committed table of one device. CDDL `device-table`, the encoded
/// value of `ReadTable`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct DeviceTable {
    /// Key 0: the version of the last commit applied.
    #[n(0)]
    pub version: TableVersion,
    /// Key 1: TX halves.
    #[n(1)]
    pub tx: Vec<FlowTx>,
    /// Key 2: RX halves.
    #[n(2)]
    pub rx: Vec<FlowRx>,
    /// Key 3: endpoints active on this device.
    #[n(3)]
    pub active_endpoints: Vec<EndpointId>,
    /// Key 4: PTP priorities.
    #[n(4)]
    pub clock_role: ClockRole,
    /// Key 5: per-system settings.
    #[n(5)]
    pub system_config: SystemConfig,
    /// Key 6: the route policy. Absent for [`RoutePolicy::Open`]
    /// ([ROUTE-81]).
    #[cbor(n(6), default, skip_if = "RoutePolicy::is_open")]
    pub route_policy: RoutePolicy,
    /// Key 7: the protected groups. Absent when there is none
    /// ([ROUTE-85]).
    #[cbor(
        n(7),
        default,
        skip_if = "ProtectGroups::is_empty",
        decode_with = "crate::protect::some_groups"
    )]
    pub protection: ProtectGroups,
}

/// One staged change. CDDL `change`: an array whose first element is the
/// change kind.
///
/// `change` is a type choice of arrays, not an `&( )` enum, so a kind with
/// no choice breaks the schema: [`StageChanges`] decodes it as `MALFORMED`
/// (README, Conventions). Only enums inside a change give `UNKNOWN_VALUE`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(flat)]
pub enum Change {
    /// `[0, flow-tx]`: put a TX half (add, or replace by flow ID).
    #[n(0)]
    PutTx(#[n(0)] FlowTx),
    /// `[1, flow-id]`: remove a TX half.
    #[n(1)]
    RemoveTx(#[n(0)] FlowId),
    /// `[2, flow-rx]`: put an RX half (add, or replace by flow ID).
    #[n(2)]
    PutRx(#[n(0)] FlowRx),
    /// `[3, flow-id]`: remove an RX half.
    #[n(3)]
    RemoveRx(#[n(0)] FlowId),
    /// `[4, endpoint-id, bool]`: set an endpoint active (true) or standby
    /// (false).
    #[n(4)]
    SetActive(#[n(0)] EndpointId, #[n(1)] bool),
    /// `[5, clock-role]`: set PTP priorities.
    #[n(5)]
    SetClockRole(#[n(0)] ClockRole),
    /// `[6, system-config]`: replace the system configuration.
    #[n(6)]
    SetSystemConfig(#[n(0)] SystemConfig),
    /// `[7, route-policy / null]`: replace the route policy ([ROUTE-81]).
    #[n(7)]
    SetRoutePolicy(#[n(0)] RoutePolicy),
    /// `[8, [* protect-group]]`: replace the protected groups; `[]` means
    /// none ([ROUTE-85]).
    #[n(8)]
    SetProtection(#[n(0)] ProtectGroups),
}

impl Change {
    /// The change kinds of the CDDL `change` choices.
    const KINDS: core::ops::RangeInclusive<u64> = 0..=8;
}

/// One element of `stage-changes`: a [`Change`] whose kind is checked
/// before the change decodes.
struct KnownChange(Change);

impl<'b, C> Decode<'b, C> for KnownChange {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let mut probe = d.probe();
        let position = probe.position();
        probe.array()?;
        if !Change::KINDS.contains(&probe.u64()?) {
            return Err(decode::Error::message("unknown change kind").at(position));
        }
        Change::decode(d, ctx).map(Self)
    }
}

/// The encoded value that Stage chunks carry: the changes of one transaction
/// for one device, applied in list order. CDDL `stage-changes`:
/// `[+ change]`.
///
/// [ROUTE-47] gives the order: endpoint active changes, removes, puts, clock
/// role, system config, route policy, protected groups. Decoding rejects an empty list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageChanges(pub Vec<Change>);

impl<C> Encode<C> for StageChanges {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        self.0.encode(e, ctx)
    }
}

impl<'b, C> Decode<'b, C> for StageChanges {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let changes: Vec<KnownChange> = crate::cbor::non_empty(d, ctx)?;
        Ok(Self(changes.into_iter().map(|change| change.0).collect()))
    }
}

// The chunk size limit below is a literal in a derive attribute.
const _: () = assert!(MAX_CHUNK_DATA == 1024);

/// The body of Stage: one chunk of an encoded [`StageChanges`]. CDDL
/// `stage` ([CTL-45] to [CTL-47]).
///
/// The control layer encodes and decodes it. The device routing state
/// machine takes it as it arrives and puts the chunks together.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct Stage {
    /// Key 0: the transaction.
    #[n(0)]
    pub txn: TxnId,
    /// Key 1: the total length of the encoded `stage-changes`.
    #[n(1)]
    pub total: u32,
    /// Key 2: the offset of `data`.
    #[n(2)]
    pub offset: u32,
    /// Key 3: 1 to 1024 data bytes ([CTL-39]).
    #[cbor(
        n(3),
        encode_with = "minicbor::bytes::encode",
        decode_with = "crate::cbor::bytes::<1, 1024>"
    )]
    pub data: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::cbor::{self, CborError};
    use crate::id::{DeviceId, Generation};
    use crate::time::{PacketTime, SampleRate};

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    /// The flat change arrays of `stage-changes`, in the [ROUTE-47] order.
    #[test]
    fn stage_changes_bytes() {
        let changes = StageChanges(vec![
            Change::SetActive(EndpointId([0xaa; 16]), true),
            Change::RemoveRx(FlowId::new(300).unwrap()),
            Change::SetClockRole(ClockRole {
                priority1: 2,
                priority2: 128,
            }),
        ]);
        let expected = bytes(
            "83 \
             83 04 50 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa f5 \
             82 03 19 012c \
             82 05 82 02 18 80",
        );
        assert_eq!(cbor::encode(&changes), expected);
        assert_eq!(cbor::decode(&expected), Ok(changes));
        // Change kind 8 has no `change` choice: it breaks the schema. A
        // known kind with an unknown packet time inside is an unknown enum
        // value. An empty list breaks `[+ change]`.
        assert_eq!(
            cbor::decode::<StageChanges>(&bytes("81 82 08 00")),
            Err(CborError::Malformed)
        );
        let mut rx = cbor::encode(&StageChanges(vec![Change::PutRx(FlowRx {
            id: FlowId::new(1).unwrap(),
            generation: Generation(0),
            packet_time: PacketTime::N12,
            channel_count: 1,
            map: vec![],
            declared_latency: 144,
            sender: DeviceId([1; 8]),
            group_a: None,
            group_b: None,
            protect: None,
        })]));
        // `flow-rx` key 2 (packet time) = 12 becomes 13.
        let key = rx.windows(2).position(|pair| pair == [0x02, 0x0c]).unwrap();
        rx[key + 1] = 0x0d;
        assert_eq!(
            cbor::decode::<StageChanges>(&rx),
            Err(CborError::UnknownValue)
        );
        assert_eq!(
            cbor::decode::<StageChanges>(&bytes("80")),
            Err(CborError::Malformed)
        );
    }

    #[test]
    fn empty_table_bytes() {
        let table = DeviceTable {
            version: TableVersion::default(),
            tx: vec![],
            rx: vec![],
            active_endpoints: vec![],
            clock_role: ClockRole {
                priority1: 128,
                priority2: 128,
            },
            system_config: SystemConfig::defaults(SampleRate::Hz48000),
            route_policy: RoutePolicy::Open,
            protection: ProtectGroups::none(),
        };
        let expected = bytes(
            "a6 00 82 00 00 01 80 02 80 03 80 04 82 18 80 18 80 \
             05 a7 0008 011848 0282 44ef540000 10 03182e 041822 0500 0601",
        );
        assert_eq!(cbor::encode(&table), expected);
        assert_eq!(cbor::decode(&expected), Ok(table.clone()));

        // ROUTE-81: a policy is key 6, and `[7, null]` removes it.
        let with_policy = DeviceTable {
            route_policy: RoutePolicy::Rules(crate::PolicyRules::new()),
            ..table
        };
        let mut encoded = expected.clone();
        encoded[0] = 0xa7;
        encoded.extend([0x06, 0x80]);
        assert_eq!(cbor::encode(&with_policy), encoded);
        assert_eq!(cbor::decode(&encoded), Ok(with_policy));
        let clear = StageChanges(vec![Change::SetRoutePolicy(RoutePolicy::Open)]);
        assert_eq!(cbor::encode(&clear), bytes("81 82 07 f6"));
    }
}
