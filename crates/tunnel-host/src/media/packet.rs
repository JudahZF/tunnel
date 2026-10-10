//! An optional native packet RX backend: a second owner for the RX flows of
//! a table, beside the CPU receiver of tunnel-media.
//!
//! The backend has two halves. [`PacketRx`] runs on the network thread: it
//! takes the unchanged datagrams of the flows that it owns at the seam
//! before `Receiver::receive`, sees every host cycle, and gives the Status
//! values of its flows. [`RxControl`] runs on the control thread: it
//! chooses the owner of each complete table at Stage, before the final
//! `StageAck`, and arms it when the device accepts the Commit.
//!
//! Ownership is per complete table, never per datagram. The media driver
//! keeps the owner of the retained previous table, the current table and
//! the committed next table, and selects one by the datagram's flow ID and
//! timestamp: a datagram with a timestamp at or after T of the next table
//! uses that table's owner. The sender's address is never used.
//!
//! A change of owner is a cold switch: the new owner has no samples of the
//! old one. It is counted, and it is not a seamless fallback.

use std::fmt;

use tunnel_media::{Arrival, MediaHeader};
use tunnel_types::{
    DeviceCounters, DeviceTable, FlowId, Instant, MediaTime, PacketTime, RxStats, SampleRate,
    TableVersion,
};

use crate::ptp_clock::ClockMapping;

/// The owner of the RX flows of one complete table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RxBackend {
    /// The CPU receiver and the app: the media driver receives, presents
    /// and calls `AudioApp::process` as without a backend.
    #[default]
    Cpu,
    /// The packet backend: [`PacketRx::receive`] takes the datagrams of the
    /// table's RX flows, and the CPU receiver, the presentation, the audio
    /// buffers and the app are skipped.
    Packet,
}

/// One datagram of a flow that the packet backend owns, at the seam before
/// `Receiver::receive`.
#[derive(Clone, Copy, Debug)]
pub struct RxPacket<'a> {
    /// The UDP payload, unchanged. It borrows the media driver's receive
    /// buffer, which the datagram was copied into from the socket's ring,
    /// for this call only: copy what you keep.
    pub datagram: &'a [u8],
    /// The common header: version 0, type 0, a nonzero flow ID. Nothing
    /// after it is checked.
    pub header: MediaHeader,
    /// The receive timestamp of the reader (`Received::at`) on the
    /// device's host clock.
    pub received: Instant,
    /// The PTP mapping that the reader captured with `received`. It is
    /// valid; its `steps` is the timeline of the datagram.
    pub mapping: ClockMapping,
    /// The arrival of [TIME-42]: `mapping.ptp(received)`, the path of the
    /// receiving interface and the DSCP.
    pub arrival: Arrival,
}

/// What the packet backend did with a datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Admit {
    /// It took a copy.
    Queued,
    /// It has no room. The media driver counts the datagram as lost to the
    /// bridge ([`PacketStats::full`]); the CPU receiver never gets it.
    Full,
}

/// One host cycle, as the packet backend sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxCycle {
    /// The cycle start c.
    pub start: MediaTime,
    /// The cycle size B.
    pub size: PacketTime,
    /// The clock mapping of the cycle's catch-up batch.
    pub mapping: ClockMapping,
    /// The owner that presented this cycle.
    pub owner: RxBackend,
}

/// Whether the packet backend can own datagrams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Health {
    /// It can.
    Ready,
    /// It cannot: from the next cycle the CPU owns every datagram and the
    /// presentation, until the backend is ready again. Each change of
    /// owner is counted ([`PacketStats::switches`]).
    Fault,
}

/// The network-thread half of a packet backend.
///
/// Every method runs inside the host cycle: it must not block, lock,
/// allocate, free or make a system call ([PROF-36]).
pub trait PacketRx: Send {
    /// Takes one datagram of a flow that the backend owns at its
    /// timestamp.
    fn receive(&mut self, packet: &RxPacket<'_>) -> Admit;

    /// The end of each host cycle, after its datagrams. It runs in every
    /// cycle: with no datagram, while time is not valid, and while the CPU
    /// owns the flows.
    fn cycle(&mut self, cycle: &RxCycle) -> Health;

    /// The Status values of a flow that the backend owns (`status` key 4,
    /// [ROUTE-62]), in the cycle that crosses a second of media time.
    /// `None` gives the CPU receiver's values.
    fn flow_stats(&mut self, flow: FlowId) -> Option<RxStats>;

    /// The device counters of the datagrams that the backend took
    /// (`status` key 6); the media driver adds them to the CPU receiver's.
    fn counters(&mut self) -> DeviceCounters;
}

/// A complete table at Stage, before the final `StageAck`.
#[derive(Clone, Copy, Debug)]
pub struct RxStage<'a> {
    /// The version that the table takes at its swap: the Stage's epoch and
    /// transaction. `table.version` is still the committed version.
    pub target: TableVersion,
    /// The validated result table ([ROUTE-52]).
    pub table: &'a DeviceTable,
    /// The committed table.
    pub committed: &'a DeviceTable,
    /// The owner of the committed table.
    pub committed_backend: RxBackend,
    /// The system rate.
    pub rate: SampleRate,
}

/// A Commit that the device accepted.
#[derive(Clone, Copy, Debug)]
pub struct RxCommit<'a> {
    /// The staged transaction ([`RxStage::target`]).
    pub target: TableVersion,
    /// T.
    pub at: MediaTime,
    /// The owner that [`RxControl::stage`] chose.
    pub backend: RxBackend,
    /// The table.
    pub table: &'a DeviceTable,
    /// 0 for the first call, then one more for each retry.
    pub attempt: u32,
}

/// The result of [`RxControl::commit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommitStep {
    /// The owner of the table is armed for T.
    Armed,
    /// Busy: call again at this time. The control driver calls again while
    /// media time is before T, and fails the commit after that.
    Retry(Instant),
    /// The owner cannot take the table.
    Failed,
}

/// Why a staged transaction ended without a Commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Discard {
    /// Cancel for the transaction ([ROUTE-51]).
    Cancel,
    /// The staged expiry ([ROUTE-51]).
    Expired,
    /// A change of the accepted master or epoch ([ROUTE-09]).
    Authority,
    /// A new Stage replaced it.
    Superseded,
}

/// [`RxControl::stage`] refuses a table: the Stage gets `BUSY` and nothing
/// is staged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("the packet backend is not ready for the table")]
pub struct StageBusy;

/// The control-thread half of a packet backend: the checked participant in
/// Stage and Commit ([ROUTE-51]).
///
/// The control driver calls [`Self::stage`] for each validated final Stage
/// chunk, from the master and from the device's own master, and answers
/// the Stage only after it returns. A staged transaction then ends in
/// exactly one of [`Self::discard`] or [`Self::commit`]. After a commit,
/// nothing cancels it: not Cancel, not a change of authority, not a clock
/// step. It ends with [`Self::swapped`] at T, and with
/// [`Self::commit_failed`] first when its owner could not arm.
pub trait RxControl: Send {
    /// A table becomes committed without a Stage, from media time 0: boot
    /// restore, system creation or adoption ([ROUTE-32]). No
    /// [`Self::commit`] follows for it. With [`RxBackend::Packet`], the
    /// backend arms the table itself, and reports [`Health::Fault`] until
    /// it is armed.
    fn start(&mut self, table: &DeviceTable, rate: SampleRate) -> RxBackend;

    /// Chooses the owner of a complete validated table before the final
    /// `StageAck`. [`RxBackend::Packet`]: the backend holds everything that
    /// the table needs. [`RxBackend::Cpu`]: the CPU receiver takes the
    /// whole table; Stage validation has checked it for the CPU receiver.
    ///
    /// # Errors
    ///
    /// [`StageBusy`] when neither owner is ready.
    fn stage(&mut self, now: Instant, stage: &RxStage<'_>) -> Result<RxBackend, StageBusy>;

    /// A staged transaction ended without a Commit.
    fn discard(&mut self, target: TableVersion, why: Discard);

    /// The device accepted the Commit of a staged transaction: arm its
    /// owner for T.
    fn commit(&mut self, now: Instant, commit: &RxCommit<'_>) -> CommitStep;

    /// The owner of a committed transaction is not armed: the commit
    /// failed, its retry reached T, or media refused the table. The CPU
    /// owns the table from T; the switch is cold and counted.
    fn commit_failed(&mut self, target: TableVersion);

    /// The swap at T of a committed transaction is done.
    fn swapped(&mut self, target: TableVersion, at: MediaTime);

    /// The device leaves its system: every table is gone.
    fn stop(&mut self);
}

/// Both halves of a packet backend, for the device assembly.
pub struct PacketBackend {
    /// The network-thread half.
    pub packet: Box<dyn PacketRx>,
    /// The control-thread half.
    pub control: Box<dyn RxControl>,
}

impl fmt::Debug for PacketBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PacketBackend").finish_non_exhaustive()
    }
}

/// The counters of the packet seam, in [`super::types::MediaStats`]. They
/// are cumulative since the media driver started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PacketStats {
    /// The owner of the last cycle.
    pub owner: RxBackend,
    /// Datagrams that the packet backend took.
    pub forwarded: u64,
    /// Datagrams of packet-owned flows that the backend had no room for.
    pub full: u64,
    /// Datagrams with no valid captured mapping, or an arrival outside
    /// the PTP range: dropped before either owner.
    pub unmapped: u64,
    /// Datagrams for the CPU receiver whose captured mapping belongs to
    /// another clock timeline than the receiver's samples ([TIME-36]).
    pub stale: u64,
    /// Changes of the presenting owner.
    pub switches: u64,
}
