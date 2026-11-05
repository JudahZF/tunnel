//! Status and telemetry (05-authority-and-routing.md section 11;
//! `cddl/control.cddl`).

use alloc::vec::Vec;

use minicbor::data::Type;
use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::common::ClockState;
use crate::config::Dscp;
use crate::id::FlowId;
use crate::protect::ProtectState;
use crate::table::TableVersion;

/// The liveness and telemetry report that a device sends every 1 s. CDDL
/// `status`, the body of the Status message ([ROUTE-61], [ROUTE-62]).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct Status {
    /// Key 0: config version (DISC-31).
    #[n(0)]
    pub config_version: u32,
    /// Key 1: table version.
    #[n(1)]
    pub table_version: TableVersion,
    /// Key 2: clock state ([TIME-30]).
    #[n(2)]
    pub clock_state: ClockState,
    /// Key 3: offset from the master in ns, local minus master, saturated.
    /// 0 in the claiming and master states ([TIME-30]).
    #[n(3)]
    pub offset_ns: i32,
    /// Key 4: RX statistics, in flow ID order ([ROUTE-63]).
    #[n(4)]
    pub rx_stats: Vec<RxStats>,
    /// Key 5: link state per path (AB-15).
    #[n(5)]
    pub links: LinkState,
    /// Key 6: device counters ([WIRE-29], AB-11).
    #[n(6)]
    pub counters: Option<DeviceCounters>,
    /// Key 7: each protected group that has RX halves on this device, in
    /// group order ([AB-34]). Absent when there is none.
    #[cbor(
        n(7),
        default,
        skip_if = "Vec::is_empty",
        decode_with = "crate::cbor::non_empty"
    )]
    pub protection: Vec<ProtectState>,
}

/// Link up, per path. CDDL `[a: bool, ? b: bool]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
pub struct LinkState {
    /// Path A link is up.
    #[n(0)]
    pub a: bool,
    /// Path B link is up. Absent on a device without path B.
    #[n(1)]
    pub b: Option<bool>,
}

/// Device counters, cumulative since boot. CDDL `device-counters`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Encode, Decode)]
pub struct DeviceCounters {
    /// Datagrams dropped as invalid (01 section 7.2).
    #[n(0)]
    pub invalid: u64,
    /// Datagrams dropped for an unknown flow.
    #[n(1)]
    pub unknown_flow: u64,
    /// Datagrams dropped for a wrong generation.
    #[n(2)]
    pub wrong_generation: u64,
    /// Packets whose path bit does not match their interface (AB-11). 0 on a
    /// device without A/B.
    #[n(3)]
    pub path_mismatch: u64,
}

/// Statistics of one RX flow. CDDL `rx-stats`:
/// `[flow, received, late, lost, duplicate, margin, ? more]`.
///
/// Counters are cumulative since the RX half was created ([ROUTE-62]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RxStats {
    /// The flow.
    pub flow: FlowId,
    /// Slots accepted.
    pub received: u64,
    /// Copies that arrived after their deadline ([TIME-46]).
    pub late: u64,
    /// Slots with no copy by L samples after the presentation time
    /// ([TIME-47]).
    pub lost: u64,
    /// Copies in time for a slot already accepted.
    pub duplicate: u64,
    /// Minimum arrival margin in µs since the previous report of this flow
    /// ([TIME-44]). `None` (CBOR null) if no copy arrived.
    pub margin_us: Option<i32>,
    /// Optional per-flow values.
    pub more: Option<RxMore>,
}

impl<C> Encode<C> for RxStats {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(if self.more.is_some() { 7 } else { 6 })?
            .encode_with(self.flow, ctx)?
            .u64(self.received)?
            .u64(self.late)?
            .u64(self.lost)?
            .u64(self.duplicate)?;
        match self.margin_us {
            Some(margin) => e.i32(margin)?,
            None => e.null()?,
        };
        if let Some(more) = &self.more {
            e.encode_with(more, ctx)?;
        }
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for RxStats {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let has_more = match d.array()? {
            Some(6) => false,
            Some(7) => true,
            _ => return Err(decode::Error::message("rx-stats needs 6 or 7 elements").at(position)),
        };
        let flow = FlowId::decode(d, ctx)?;
        let (received, late, lost, duplicate) = (d.u64()?, d.u64()?, d.u64()?, d.u64()?);
        let margin_us = if d.datatype()? == Type::Null {
            d.null()?;
            None
        } else {
            Some(d.i32()?)
        };
        let more = if has_more {
            Some(RxMore::decode(d, ctx)?)
        } else {
            None
        };
        Ok(Self {
            flow,
            received,
            late,
            lost,
            duplicate,
            margin_us,
            more,
        })
    }
}

/// Optional per-flow values of [ROUTE-62]. CDDL `rx-more`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct RxMore {
    /// Key 0: copies on path A that passed drop rule steps 1 to 8 (AB-11).
    #[n(0)]
    pub copies_a: Option<u64>,
    /// Key 1: copies on path B that passed drop rule steps 1 to 8 (AB-11).
    #[n(1)]
    pub copies_b: Option<u64>,
    /// Key 2: DSCP of the last accepted packet (08 PF-6).
    #[n(2)]
    pub dscp: Option<Dscp>,
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::cbor::{self, CborError};
    use crate::id::{Epoch, TxnId};

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    fn stats(margin_us: Option<i32>, more: Option<RxMore>) -> RxStats {
        RxStats {
            flow: FlowId::new(5).unwrap(),
            received: 1000,
            late: 2,
            lost: 1,
            duplicate: 0,
            margin_us,
            more,
        }
    }

    /// The margin is always present, as null when no copy arrived; `more`
    /// is left out when absent.
    #[test]
    fn rx_stats_bytes() {
        let cases = [
            (stats(None, None), "86 05 1903e8 02 01 00 f6"),
            (stats(Some(-25), None), "86 05 1903e8 02 01 00 38 18"),
            (
                stats(
                    Some(40),
                    Some(RxMore {
                        copies_a: Some(7),
                        copies_b: None,
                        dscp: Some(Dscp::AF41),
                    }),
                ),
                "87 05 1903e8 02 01 00 18 28 a2 00 07 02 18 22",
            ),
        ];
        for (value, hex) in cases {
            assert_eq!(cbor::encode(&value), bytes(hex));
            assert_eq!(cbor::decode(&bytes(hex)), Ok(value));
        }
        // Five elements: the margin is missing.
        assert_eq!(
            cbor::decode::<RxStats>(&bytes("85 05 1903e8 02 01 00")),
            Err(CborError::Malformed)
        );
    }

    #[test]
    fn status_bytes() {
        let status = Status {
            config_version: 9,
            table_version: TableVersion {
                epoch: Epoch(7),
                txn: TxnId(3),
            },
            clock_state: ClockState::Locked,
            offset_ns: -120,
            rx_stats: vec![stats(None, None)],
            links: LinkState { a: true, b: None },
            counters: None,
            protection: Vec::new(),
        };
        let expected = bytes(
            "a6 00 09 01 82 07 03 02 02 03 3877 \
             04 81 86 05 1903e8 02 01 00 f6 \
             05 81 f5",
        );
        assert_eq!(cbor::encode(&status), expected);
        assert_eq!(cbor::decode(&expected), Ok(status));
    }
}
