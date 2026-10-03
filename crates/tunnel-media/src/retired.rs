//! Memory that the real-time path stops using ([PROF-36]).

use crate::rx::{HeldMap, PreparedRx, RxBuffers, RxFlow};
use crate::tx::{Segment, TxFlow};

/// Memory that a [`crate::Receiver`] or a [`TxFlow`] stopped using: a
/// replaced or released map or layout, a finished flow, or the unused part
/// of a prepared change.
///
/// The `_retiring` methods, [`crate::Receiver::install`] and
/// [`TxFlow::install`] give it to a callback instead of freeing it. A
/// real-time caller moves it to another thread through a lock-free ring
/// and drops it there, so its own thread never frees memory ([PROF-36]).
#[derive(Debug)]
pub struct Retired(
    // The tests read it; the library only moves it.
    #[allow(dead_code, reason = "held only to be dropped on another thread")] pub(crate) Kind,
);

/// What a [`Retired`] holds. Nothing reads the objects: they are only
/// moved and dropped.
#[derive(Debug)]
#[expect(dead_code, reason = "held only to be dropped on another thread")]
pub(crate) enum Kind {
    /// A held RX map.
    Map(HeldMap),
    /// The memory of a prepared RX half that went to a flow the receiver
    /// held already.
    RxBuffers(RxBuffers),
    /// A prepared RX half that the receiver had no room for.
    RxPrepared(PreparedRx),
    /// A removed RX flow, after its last sample was presented and counted.
    RxFlow(RxFlow),
    /// A TX layout.
    Layout(Segment),
    /// A TX flow: a finished flow, or the memory of a prepared change.
    TxFlow(TxFlow),
}
