//! The PL engine as the device's packet backend
//! ([`crate::media::packet`]).
//!
//! On a hardware-class device the MAC's media lane takes every media
//! datagram before the PS sees it, and `tunnel_net_tx` sends the device's
//! media. So the engine owns every table that it can run, for receive and
//! send, and keeps it ([`PacketRx::keeps_ownership`],
//! [`PacketRx::sends_tx`]); the CPU media driver still runs the
//! transactions, the swap at T and the multicast joins (IGMP goes out
//! through the TAP), and presents and sends nothing.
//!
//! - Stage: [`super::plan::plan`]. A table that the engine cannot run is
//!   refused (`BUSY`), so a committed table always runs in the PL.
//! - Commit: the program goes to the engine with T as its activation; a
//!   new generation of the armed flow switches at T in the engine.
//! - Status: the engine's counters, read on the network thread through a
//!   second mapping of the block. They are 32 bits and wrap; the backend
//!   extends them, and an engine reset starts them again.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tunnel_types::{
    DeviceCounters, DeviceTable, FlowId, Instant, MediaTime, RxStats, SampleRate, TableVersion,
};

use super::plan::{Layout, Neighbors, Program, plan};
use super::{PlCounters, PlEngine};
use crate::mac::registers::Registers;
use crate::media::packet::{
    Admit, Cadence, CommitStep, Discard, Health, PacketBackend, PacketRx, RxBackend, RxCommit,
    RxControl, RxCycle, RxPacket, RxStage, StageBusy,
};

/// The wait before a commit is tried again after the engine was busy.
const COMMIT_RETRY: Duration = Duration::from_millis(1);

/// The CPU wakes once per this many cycles while the engine presents: it
/// runs the cycles only to swap tables and report.
const WAKE_CYCLES: u8 = 32;

/// The engine as a packet backend. `engine` is the control mapping of the
/// block; `counters` a second mapping that the network thread reads.
pub fn backend<C, S>(
    engine: PlEngine<C>,
    counters: S,
    layout: Layout,
    neighbors: Box<dyn Neighbors>,
) -> PacketBackend
where
    C: Registers + Send + 'static,
    S: Registers + Send + 'static,
{
    let armed_rx = Arc::new(AtomicU32::new(0));
    PacketBackend {
        packet: Box::new(PlPacket {
            counters,
            armed_rx: Arc::clone(&armed_rx),
            totals: Totals::default(),
        }),
        control: Box::new(PlControl {
            engine,
            layout,
            neighbors,
            staged: None,
            armed_rx,
        }),
    }
}

/// The control-thread half.
struct PlControl<C> {
    engine: PlEngine<C>,
    layout: Layout,
    neighbors: Box<dyn Neighbors>,
    /// The staged transaction and its program.
    staged: Option<(TableVersion, Program)>,
    /// The RX flow that the engine presents, 0 for none: the network
    /// thread reports the engine's counters for it.
    armed_rx: Arc<AtomicU32>,
}

impl<C: Registers> PlControl<C> {
    fn run(&mut self, program: &Program, at: MediaTime) -> bool {
        match self.engine.program(program, at) {
            Ok(()) => {
                let rx = program.rx.and(program.flow).map_or(0, |(id, _)| id.get());
                self.armed_rx.store(rx, Ordering::Release);
                true
            }
            Err(error) => {
                eprintln!("tunnel-pl: cannot program the PL engine: {error}");
                self.armed_rx.store(0, Ordering::Release);
                false
            }
        }
    }
}

impl<C: Registers + Send> RxControl for PlControl<C> {
    fn start(&mut self, table: &DeviceTable, rate: SampleRate) -> RxBackend {
        self.staged = None;
        match plan(table, rate, &self.layout, &mut *self.neighbors) {
            Ok(program) if self.run(&program, MediaTime(0)) => RxBackend::Packet,
            Ok(_) => RxBackend::Cpu,
            Err(reason) => {
                // A restored table that this PL build cannot run: nothing
                // plays, because media never reaches the CPU.
                eprintln!("tunnel-pl: the PL engine cannot run the table: {reason}");
                let _ = self.engine.stop();
                RxBackend::Cpu
            }
        }
    }

    fn stage(&mut self, _now: Instant, stage: &RxStage<'_>) -> Result<RxBackend, StageBusy> {
        match plan(stage.table, stage.rate, &self.layout, &mut *self.neighbors) {
            Ok(program) => {
                self.staged = Some((stage.target, program));
                Ok(RxBackend::Packet)
            }
            Err(reason) => {
                eprintln!("tunnel-pl: Stage refused, the PL engine cannot run it: {reason}");
                Err(StageBusy)
            }
        }
    }

    fn discard(&mut self, target: TableVersion, _why: Discard) {
        if self.staged.is_some_and(|(staged, _)| staged == target) {
            self.staged = None;
        }
    }

    fn commit(&mut self, now: Instant, commit: &RxCommit<'_>) -> CommitStep {
        let Some((_, program)) = self.staged.filter(|(staged, _)| *staged == commit.target) else {
            return CommitStep::Failed;
        };
        if self.run(&program, commit.at) {
            self.staged = None;
            CommitStep::Armed
        } else if commit.attempt < 3 {
            CommitStep::Retry(now.saturating_add(COMMIT_RETRY))
        } else {
            CommitStep::Failed
        }
    }

    fn commit_failed(&mut self, _target: TableVersion) {
        self.armed_rx.store(0, Ordering::Release);
    }

    fn swapped(&mut self, _target: TableVersion, _at: MediaTime) {}

    fn stop(&mut self) {
        self.staged = None;
        self.armed_rx.store(0, Ordering::Release);
        if let Err(error) = self.engine.stop() {
            eprintln!("tunnel-pl: cannot stop the PL engine: {error}");
        }
    }
}

/// 64-bit totals of the engine's 32-bit counters.
#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    last: [u32; 8],
    total: [u64; 8],
}

impl Totals {
    /// Adds what each counter moved; a smaller value is a reset.
    fn update(&mut self, now: &PlCounters) {
        let raw = [
            now.received,
            now.late,
            now.lost,
            now.duplicate,
            now.invalid,
            now.unknown_flow,
            now.wrong_generation,
            now.path_mismatch,
        ];
        for ((last, total), value) in self.last.iter_mut().zip(&mut self.total).zip(raw) {
            *total += u64::from(if value >= *last { value - *last } else { value });
            *last = value;
        }
    }
}

/// The network-thread half: no work per datagram (none reaches the CPU),
/// only the engine's counters for the status.
struct PlPacket<S> {
    counters: S,
    armed_rx: Arc<AtomicU32>,
    totals: Totals,
}

impl<S: Registers> PlPacket<S> {
    fn read(&mut self) -> [u64; 8] {
        let counters = PlCounters::read(&mut self.counters);
        self.totals.update(&counters);
        self.totals.total
    }
}

impl<S: Registers + Send> PacketRx for PlPacket<S> {
    fn receive(&mut self, _packet: &RxPacket<'_>) -> Admit {
        // The media lane keeps media from the PS; nothing to present here.
        Admit::Queued
    }

    fn cycle(&mut self, _cycle: &RxCycle) -> Health {
        Health::Ready
    }

    fn flow_stats(&mut self, flow: FlowId) -> Option<RxStats> {
        if self.armed_rx.load(Ordering::Acquire) != flow.get() {
            return None;
        }
        let [received, late, lost, duplicate, ..] = self.read();
        Some(RxStats {
            flow,
            received,
            late,
            lost,
            duplicate,
            margin_us: None,
            more: None,
        })
    }

    fn counters(&mut self) -> DeviceCounters {
        let [.., invalid, unknown_flow, wrong_generation, path_mismatch] = self.read();
        DeviceCounters {
            invalid,
            unknown_flow,
            wrong_generation,
            path_mismatch,
        }
    }

    fn cadence(&self) -> Cadence {
        Cadence {
            wake_cycles: std::num::NonZeroU8::new(WAKE_CYCLES).unwrap_or(std::num::NonZeroU8::MIN),
            batch: None,
        }
    }

    fn keeps_ownership(&self) -> bool {
        true
    }

    fn sends_tx(&self) -> bool {
        true
    }
}
