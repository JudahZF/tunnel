//! Media configuration, telemetry and errors: the seam between tunnel-host
//! and tunnel-device.

use std::time::Duration;

use std::task::Waker;

use tunnel_media::FlowError;
use tunnel_types::{DeviceCounters, EndpointDecl, PacketTime, RxStats};

use super::packet::PacketStats;

/// What the media driver needs to know about its device.
#[derive(Clone, Debug)]
pub struct MediaConfig {
    /// The media UDP port (01 section 1).
    pub port: u16,
    /// The device's endpoints, in the order of the device configuration.
    /// The app's [`crate::audio::Block`] indexes them in this order.
    pub endpoints: Vec<EndpointDecl>,
    /// Capabilities key 4: the most TX flows.
    pub max_tx_flows: u16,
    /// Capabilities key 5: the most RX flows.
    pub max_rx_flows: u16,
    /// Woken when a protected group cuts to the backup by itself, so that
    /// its `ProtectReport` goes out at once (03 AB-27), and when a group's
    /// state changes: the control driver's waker. The cut and the states
    /// wait in rings for [`crate::media::handle::MediaHandle::cuts`] and
    /// [`crate::media::handle::MediaHandle::protect_states`].
    pub cut_waker: Option<Waker>,
}

/// One telemetry report of the network thread, for Status ([ROUTE-62]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaStats {
    /// Every RX flow, in flow ID order: cumulative counters, and the
    /// minimum arrival margin since the previous report (`status` key 4).
    /// The control driver rotates them into Status ([ROUTE-63]).
    pub rx: Vec<RxStats>,
    /// `status` key 6 ([WIRE-29], [AB-11]).
    pub counters: DeviceCounters,
    /// The cycle size B: the smallest packet time of the committed flows,
    /// or 12 with none (09 section 4.6).
    pub cycle: Option<PacketTime>,
    /// The largest cycle lateness since the previous report ([PROF-39]).
    pub max_lateness: Duration,
    /// Media datagrams that the network did not take, since the driver
    /// started. Each error loses that datagram only; its receivers count
    /// the slots as lost.
    pub send_errors: u64,
    /// Objects that the network thread had to free itself, since the driver
    /// started, because the ring back to the control thread was full. Each
    /// one is a free on the network thread ([PROF-36]): the control thread
    /// did not collect in time.
    pub garbage_overruns: u64,
    /// The packet seam, when the driver has a packet backend. The RX
    /// values of the flows that it owns come from the backend
    /// (`PacketRx::flow_stats`), and `counters` adds its counters.
    pub packet: Option<PacketStats>,
    /// `arrival − instant(t0)` over the datagrams with a media header since
    /// the previous report, before the receiver judges them; `None` with
    /// none. It reads the receiver's PTP time against the sender's directly,
    /// early datagrams included ([TIME-45]).
    pub arrival_offset: Option<ArrivalOffset>,
}

/// The smallest and largest of a set of arrival offsets, in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrivalOffset {
    /// The smallest offset: negative is before instant(t0).
    pub min_ns: i64,
    /// The largest offset.
    pub max_ns: i64,
}

impl ArrivalOffset {
    /// The extremes of `offset` and, when there are some, `seen`.
    #[must_use]
    pub fn widen(seen: Option<Self>, offset: i64) -> Self {
        seen.map_or(
            Self {
                min_ns: offset,
                max_ns: offset,
            },
            |seen| Self {
                min_ns: seen.min_ns.min(offset),
                max_ns: seen.max_ns.max(offset),
            },
        )
    }
}

/// Why the media handle did not take a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    /// Media has not started: the device is not adopted.
    #[error("media is not started")]
    NotStarted,
    /// The network thread has not taken the earlier changes; it is stalled.
    #[error("the network thread is not taking changes")]
    Busy,
    /// tunnel-media refuses a layout. Stage validation ([ROUTE-52]) should
    /// have refused it first.
    #[error("media refuses the layout: {0:?}")]
    Layout(FlowError),
}
