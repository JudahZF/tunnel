//! An optional native packet RX backend: a second owner for the RX flows of
//! a table, beside the CPU receiver of tunnel-media.
//!
//! The backend has two halves. [`PacketRx`] runs on the network thread: it
//! takes each datagram of the flows that it owns after `Receiver::receive`
//! accepted it, with the held map that the receiver selected, and sees
//! every host cycle. [`RxControl`] runs on the control thread: it chooses
//! the owner of each complete table at Stage, before the final `StageAck`,
//! and arms it when the device accepts the Commit.
//!
//! The CPU receiver judges every datagram, also of the flows that the
//! backend owns: the drop rules, the A/B merge, the lost decisions, the
//! counters and the held maps have one implementation and one state. The
//! backend only presents.
//!
//! Ownership is per complete table, never per datagram. The media driver
//! keeps the owner of the retained previous table, the current table and
//! the committed next table, and selects one by the datagram's flow ID and
//! timestamp: a datagram with a timestamp at or after T of the next table
//! uses that table's owner. The sender's address is never used.
//!
//! A change of owner is counted. The backend has no samples from before it
//! took over. The CPU receiver keeps every sample that it accepted, so
//! after a switch back it presents them; with a backend that keeps its
//! flows ([`PacketRx::keeps_ownership`]) it keeps only those that a CPU
//! cycle can present.

use std::fmt;
use std::num::NonZeroU8;

use tunnel_media::{Arrival, MediaHeader, SelectedMap};
use tunnel_types::{
    DeviceCounters, DeviceTable, FlowId, Instant, MediaTime, PacketTime, RxStats, SampleRate,
    TableVersion,
};

use crate::net::BatchSpec;
use crate::ptp_clock::ClockMapping;

/// The owner of the RX flows of one complete table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RxBackend {
    /// The CPU receiver and the app: the media driver receives, presents
    /// and calls `AudioApp::process` as without a backend.
    #[default]
    Cpu,
    /// The packet backend: [`PacketRx::receive`] takes the accepted
    /// datagrams of the table's RX flows, and the CPU presentation, the
    /// audio buffers and the app are skipped. The CPU receiver still
    /// judges every datagram.
    Packet,
}

/// One datagram of a flow that the packet backend owns, which
/// `Receiver::receive` accepted ([WIRE-28] steps 1 to 10). Each slot of a
/// flow comes at most once: the receiver merged the A/B copies.
#[derive(Clone, Copy, Debug)]
pub struct RxPacket<'a> {
    /// The UDP payload, unchanged. It borrows the socket reader's ring (the
    /// media driver's receive buffer for a datagram that wraps the ring's
    /// end) for this call only: copy what you keep.
    pub datagram: &'a [u8],
    /// The common header. Generation, alignment, length and arrival time
    /// passed the drop rules of `map`.
    pub header: MediaHeader,
    /// The receive timestamp of the reader (`Received::at`) on the
    /// device's host clock.
    pub received: Instant,
    /// The PTP mapping that the reader captured with `received`. It is
    /// valid, and its `steps` is the timeline of the cycle and of the
    /// receiver's samples ([TIME-36]).
    pub mapping: ClockMapping,
    /// The arrival of [TIME-42]: `mapping.ptp(received)`, the path of the
    /// receiving interface and the DSCP.
    pub arrival: Arrival,
    /// The held map that judged the datagram: the one that applies to
    /// `header.timestamp`. It gives T, the layout and where each position
    /// presents. It borrows the receiver for this call only.
    pub map: SelectedMap<'a>,
}

/// How often the network thread wakes for a packet backend, and how its
/// media sockets are read. [`PacketRx::cadence`] gives it once, when the
/// media driver binds its media sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cadence {
    /// While the backend presents and no TX flow runs, the driver's timer
    /// wakes it only at cycle starts that are a multiple of this many
    /// cycles; each wake runs every due cycle in turn, each with the
    /// datagrams that arrived by its own start. Values above 32, half the
    /// catch-up limit, act as 32.
    pub wake_cycles: NonZeroU8,
    /// Read the media sockets in batches: they are bound with this and
    /// `wake: true`, and a cycle runs only when the readers have drained
    /// every datagram stamped by its start (`Net::drained_until`). The
    /// readers' wakes then drive the cycles, and the cycle lateness in
    /// [`super::types::MediaStats::max_lateness`] reads up to the drain
    /// period plus the guard (about 1.2 ms) by design. `None`: one read per
    /// datagram, as without a backend.
    pub batch: Option<BatchSpec>,
}

impl Default for Cadence {
    /// A wake per cycle, one read per datagram.
    fn default() -> Self {
        Self {
            wake_cycles: NonZeroU8::MIN,
            batch: None,
        }
    }
}

/// What the packet backend did with a datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Admit {
    /// It took a copy.
    Queued,
    /// It has no room. The media driver counts the datagram as lost to the
    /// bridge ([`PacketStats::full`]). The CPU receiver counted it as
    /// received, and nothing presents it.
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
    /// Takes one accepted datagram of a flow that the backend owns at its
    /// timestamp.
    fn receive(&mut self, packet: &RxPacket<'_>) -> Admit;

    /// The end of each host cycle, after its datagrams. It runs in every
    /// cycle: with no datagram, while time is not valid, and while the CPU
    /// owns the flows.
    fn cycle(&mut self, cycle: &RxCycle) -> Health;

    /// The Status values of a flow that the backend owns (`status` key 4,
    /// [ROUTE-62]), in the cycle that crosses a second of media time.
    /// `None` gives the CPU receiver's values, which count every datagram
    /// of the flow: return `None` unless the backend judges more.
    fn flow_stats(&mut self, flow: FlowId) -> Option<RxStats>;

    /// Device counters of the backend's own (`status` key 6); the media
    /// driver adds them to the CPU receiver's, which count every datagram.
    fn counters(&mut self) -> DeviceCounters;

    /// How the network thread feeds the backend.
    fn cadence(&self) -> Cadence {
        Cadence::default()
    }

    /// True when the backend presents the datagrams that it owns until a
    /// committed table gives them back: [`Self::cycle`] never reports
    /// [`Health::Fault`] and [`RxControl::commit`] arms every table that it
    /// owns. The CPU receiver then judges those datagrams without storing
    /// their samples ([`tunnel_media::Receiver::judge`]) while no CPU cycle
    /// can present them: the current table is the backend's and no
    /// committed next table is the CPU's. A switch back that breaks the
    /// promise (a fault, a failed arming) or a CPU table committed less
    /// than L + N samples before its T presents zeros where nothing was
    /// stored, as a switch to the backend does. Read once, when the media
    /// driver binds its media sockets.
    fn keeps_ownership(&self) -> bool {
        false
    }

    /// True when the backend also sends the TX flows of the tables that it
    /// owns, from samples that the CPU never sees (a PL media engine):
    /// while it owns the current table the CPU sends no media. After a
    /// switch back the CPU's TX flows send from the next packet boundary.
    /// Read once, when the media driver binds its media sockets.
    fn sends_tx(&self) -> bool {
        false
    }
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
    /// Accepted datagrams of packet-owned flows that the backend took.
    pub forwarded: u64,
    /// Accepted datagrams of packet-owned flows that the backend had no
    /// room for. Each one is a slot that nothing presents.
    pub full: u64,
    /// Datagrams with no valid captured mapping, or an arrival outside
    /// the PTP range: dropped before the receiver.
    pub unmapped: u64,
    /// Datagrams whose captured mapping belongs to another clock timeline
    /// than the receiver's samples ([TIME-36]): dropped before the
    /// receiver, also those of packet-owned flows.
    pub stale: u64,
    /// Changes of the presenting owner.
    pub switches: u64,
}
