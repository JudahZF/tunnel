//! What crosses between the control thread ([`MediaHandle`]) and the
//! network thread ([`super::MediaDriver`]): wait-free single-producer,
//! single-consumer rings of the objects below ([PROF-36]).
//!
//! Everything that allocates is built on the control thread and moves to
//! the network thread whole. Everything that the network thread stops
//! using moves back whole and is dropped on the control thread.
//!
//! [`MediaHandle`]: crate::media::handle::MediaHandle

use std::time::Duration;

use tunnel_media::{InternalTime, PreparedRx, PreparedTx, Receiver, Retired, TxFlow};
use tunnel_routing::table::required_rx_buffer;
use tunnel_types::constants::DSCP_MEDIA_DEFAULT;
use tunnel_types::{Dscp, FlowId, GroupId, MediaTime, PacketTime, ProtectState, SampleRate, Side};

use crate::media::packet::RxBackend;
use crate::media::types::MediaStats;

/// Room in the command ring. The network thread empties it every cycle.
pub(crate) const COMMANDS: usize = 64;

/// Telemetry buffers that circulate between the two threads.
pub(crate) const REPORTS: usize = 4;

/// The cycle size with no committed flow (09 section 4.6).
pub(crate) const DEFAULT_CYCLE: PacketTime = PacketTime::N12;

/// The most flows of each direction, from the capabilities.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Capacity {
    pub(crate) rx: usize,
    pub(crate) tx: usize,
}

impl Capacity {
    /// Room for flows: twice the most flows of a table, because removed
    /// flows hold their place until their last sample is out.
    pub(crate) const fn rx_flows(self) -> usize {
        2 * self.rx
    }

    /// See [`Self::rx_flows`].
    pub(crate) const fn tx_flows(self) -> usize {
        2 * self.tx
    }

    /// Room for multicast groups on one path: one per RX flow that the
    /// receiver can hold.
    pub(crate) const fn groups(self) -> usize {
        self.rx_flows()
    }

    /// Room for objects in flight back to the control thread: a full table
    /// of changes and removals, with their retired maps and layouts.
    pub(crate) const fn garbage(self) -> usize {
        4 * (self.rx_flows() + self.tx_flows()) + COMMANDS
    }
}

/// The media state of one adoption at one rate. The control thread builds
/// it with all its memory; the network thread runs it.
#[derive(Debug)]
pub(crate) struct Media {
    pub(crate) rate: SampleRate,
    pub(crate) receiver: Receiver,
    /// TX flows in flow ID order, with room for [`Capacity::tx_flows`].
    pub(crate) tx: Vec<TxFlow>,
    /// The cycle size B.
    pub(crate) cycle: PacketTime,
    /// A new B and the T of its commit: B changes at the first cycle start
    /// at or after T that is a multiple of it.
    pub(crate) next_cycle_size: Option<(PacketTime, MediaTime)>,
    /// The media DSCP in use ([WIRE-04]).
    pub(crate) dscp: Dscp,
    /// A committed media DSCP and its commit time ([NET-04]).
    pub(crate) dscp_change: Option<(Dscp, MediaTime)>,
    /// The next cycle start c; `None` until the cycle grid is set from the
    /// PTP clock.
    pub(crate) next: Option<MediaTime>,
    /// The PTP clock's step count that the buffers belong to ([TIME-36]).
    pub(crate) steps: u32,
    /// The largest cycle lateness since the last report ([PROF-39]).
    pub(crate) max_lateness: Duration,
    /// The owner of each table's RX flows.
    pub(crate) owners: Owners,
    /// The owner that presents: the current table's, or the CPU while
    /// the packet backend reports a fault.
    pub(crate) owner: RxBackend,
    /// The packet backend reported [`crate::media::packet::Health::Fault`]
    /// at the end of the last cycle.
    pub(crate) fault: bool,
}

impl Media {
    /// No flows at `rate`. Allocates the receiver's flow table and the
    /// room for TX flows.
    pub(crate) fn new(rate: SampleRate, capacity: Capacity) -> Self {
        Self {
            rate,
            receiver: Receiver::with_capacity(
                rate,
                InternalTime::Host {
                    cycle: DEFAULT_CYCLE,
                },
                required_rx_buffer(rate),
                capacity.rx_flows(),
            ),
            tx: Vec::with_capacity(capacity.tx_flows()),
            cycle: DEFAULT_CYCLE,
            next_cycle_size: None,
            dscp: DSCP_MEDIA_DEFAULT,
            dscp_change: None,
            next: None,
            steps: 0,
            max_lateness: Duration::ZERO,
            owners: Owners::default(),
            owner: RxBackend::Cpu,
            fault: false,
        }
    }
}

/// The owner of the RX flows of one table, from its commit time.
#[derive(Debug, Default)]
pub(crate) struct Segment {
    /// T of the table.
    pub(crate) from: MediaTime,
    pub(crate) backend: RxBackend,
    /// The table's RX flow IDs, in order.
    pub(crate) flows: Vec<FlowId>,
    /// 2 L + N of the table's largest RX flow, in samples: how long after
    /// the next table's T datagrams of this table still come, late or for
    /// their lost decisions ([TIME-47]).
    pub(crate) retain: u64,
}

impl Segment {
    fn owns(&self, flow: FlowId) -> bool {
        self.backend == RxBackend::Packet && self.flows.binary_search(&flow).is_ok()
    }
}

/// The owners of the retained previous table, the current table and the
/// committed next table. A datagram takes the owner of the table that
/// applies to its timestamp ([WIRE-26]): the next table from its T, the
/// previous one before the current T.
#[derive(Debug, Default)]
pub(crate) struct Owners {
    pub(crate) previous: Option<Segment>,
    pub(crate) current: Segment,
    pub(crate) next: Option<Segment>,
}

impl Owners {
    /// True when the packet backend owns datagrams of `flow` with
    /// timestamp `time`.
    pub(crate) fn packet_owns(&self, flow: FlowId, time: MediaTime) -> bool {
        let table = match (&self.next, &self.previous) {
            (Some(next), _) if time >= next.from => next,
            (_, Some(previous)) if time < self.current.from => previous,
            _ => &self.current,
        };
        table.owns(flow)
    }

    /// True when the packet backend owns `flow` in the current table.
    pub(crate) fn owns_now(&self, flow: FlowId) -> bool {
        self.current.owns(flow)
    }

    /// The next table becomes current at the first cycle `c` at or after
    /// its T; the previous one goes once its datagrams can no longer come.
    pub(crate) fn advance(&mut self, c: MediaTime, retire: &mut impl FnMut(Segment)) {
        if self.next.as_ref().is_some_and(|next| c >= next.from)
            && let Some(next) = self.next.take()
        {
            let previous = std::mem::replace(&mut self.current, next);
            if let Some(older) = self.previous.replace(previous) {
                retire(older);
            }
        }
        let end = |previous: &Segment| self.current.from.0.saturating_add(previous.retain);
        if self
            .previous
            .as_ref()
            .is_some_and(|previous| c.0 >= end(previous))
            && let Some(previous) = self.previous.take()
        {
            retire(previous);
        }
    }

    /// A committed table: the next table from its T.
    pub(crate) fn commit(&mut self, table: Segment, retire: &mut impl FnMut(Segment)) {
        if let Some(replaced) = self.next.replace(table) {
            retire(replaced);
        }
    }

    /// Gives the table with commit time `at` another owner.
    pub(crate) fn set_backend(&mut self, at: MediaTime, backend: RxBackend) {
        for table in [
            self.previous.as_mut(),
            Some(&mut self.current),
            self.next.as_mut(),
        ]
        .into_iter()
        .flatten()
        .filter(|table| table.from == at)
        {
            table.backend = backend;
        }
    }
}

/// The changes of one committed table, prepared on the control thread.
#[derive(Debug)]
pub(crate) struct Commit {
    /// The commit time T.
    pub(crate) at: MediaTime,
    /// New and changed RX halves.
    pub(crate) rx: Vec<PreparedRx>,
    /// New and changed TX halves.
    pub(crate) tx: Vec<PreparedTx>,
    /// RX halves that the table no longer has.
    pub(crate) remove_rx: Vec<FlowId>,
    /// TX halves that the table no longer has.
    pub(crate) remove_tx: Vec<FlowId>,
    /// B of the table.
    pub(crate) cycle: PacketTime,
    /// The table's media DSCP, `system-config` key 4.
    pub(crate) dscp: Dscp,
    /// The owner of the table's RX flows from T.
    pub(crate) owner: Segment,
}

/// From the control thread to the network thread.
#[derive(Debug)]
pub(crate) enum Command {
    /// Run this media state: start, a new rate, or stop (no flows).
    Replace(Box<Media>),
    /// Apply a committed table.
    Commit(Box<Commit>),
    /// Give the table with this commit time another owner.
    Backend { at: MediaTime, backend: RxBackend },
    /// An accepted `ProtectSwitch` (03 AB-31).
    ProtectSwitch { group: GroupId, side: Side },
}

/// Room in the ring of self-made cuts (03 AB-27). The control thread
/// empties it at each poll, and a cut is at most one per group slot.
pub(crate) const CUTS: usize = 64;

/// A protected group that the receiver cut to the backup by itself, and the
/// media time of the first sample that it played from the backup.
pub type Cut = (GroupId, MediaTime);

/// The state of every protected group of the receiver, in group order,
/// with `None` after the last ([AB-34]). A copy, so the network thread
/// pushes it without allocating; a system has at most 64 groups
/// ([ROUTE-85]).
pub type ProtectSnapshot = [Option<ProtectState>; 64];

/// Room in the ring of protected-state snapshots. The control thread keeps
/// the newest.
pub(crate) const SNAPSHOTS: usize = 4;

/// The control thread's ends of the rings from the network thread.
pub(crate) struct ControlEnds {
    /// Retired objects, freed on the control thread.
    pub(crate) garbage: rtrb::Consumer<Garbage>,
    /// Telemetry reports.
    pub(crate) reports: rtrb::Consumer<MediaStats>,
    /// Empty telemetry buffers going back.
    pub(crate) empties: rtrb::Producer<MediaStats>,
    /// Self-made cuts of protected groups.
    pub(crate) cuts: rtrb::Consumer<Cut>,
    /// Protected-state snapshots.
    pub(crate) states: rtrb::Consumer<ProtectSnapshot>,
}

/// From the network thread back to the control thread, to be dropped
/// there. Nothing reads the objects.
#[derive(Debug)]
#[expect(dead_code, reason = "held only to be dropped on the control thread")]
pub(crate) enum Garbage {
    Retired(Retired),
    Tx(TxFlow),
    PreparedTx(PreparedTx),
    Commit(Box<Commit>),
    Media(Box<Media>),
    Segment(Segment),
}

/// An empty telemetry buffer with room for every RX flow.
pub(crate) fn empty_report(capacity: Capacity) -> MediaStats {
    MediaStats {
        rx: Vec::with_capacity(capacity.rx_flows()),
        ..MediaStats::default()
    }
}
