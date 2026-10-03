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
use tunnel_types::{Dscp, FlowId, MediaTime, PacketTime, SampleRate};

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
    /// A new B, from the first cycle start that is a multiple of it.
    pub(crate) next_cycle_size: Option<PacketTime>,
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
}

/// From the control thread to the network thread.
#[derive(Debug)]
pub(crate) enum Command {
    /// Run this media state: start, a new rate, or stop (no flows).
    Replace(Box<Media>),
    /// Apply a committed table.
    Commit(Box<Commit>),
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
}

/// An empty telemetry buffer with room for every RX flow.
pub(crate) fn empty_report(capacity: Capacity) -> MediaStats {
    MediaStats {
        rx: Vec::with_capacity(capacity.rx_flows()),
        ..MediaStats::default()
    }
}
