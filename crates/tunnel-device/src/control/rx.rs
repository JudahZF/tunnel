//! The packet backend's control half in the control driver: the checked
//! participant in Stage and Commit ([ROUTE-51]).
//!
//! It keeps the owner of the committed table, the owner that Stage chose
//! for the staged transaction, and the arming of an accepted commit. A
//! staged transaction ends in exactly one `discard` or `commit` of the
//! backend; a committed one ends in `swapped`, after `commit_failed` when
//! its owner could not arm. Cancel, a change of authority and a clock step
//! never end a committed transaction ([ROUTE-50]).

use std::fmt;
use std::time::Duration;

use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::packet::{
    CommitStep, Discard, RxBackend, RxCommit, RxControl, RxStage, StageBusy,
};
use tunnel_host::media::types::MediaError;
use tunnel_routing::Now;
use tunnel_routing::device::{StageCandidate, StagedTxn};
use tunnel_types::{DeviceTable, ErrorCode, Instant, MediaTime, SampleRate, TableVersion};

/// The wait before the media handle is asked again when the network
/// thread has not taken the earlier changes.
const MEDIA_RETRY: Duration = Duration::from_millis(10);

/// The shortest wait between two calls of `RxControl::commit`.
const MIN_RETRY: Duration = Duration::from_millis(1);

/// The participant and its transaction state.
pub(super) struct Participant {
    control: Box<dyn RxControl>,
    /// The owner of the committed table, as the plan has it. The network
    /// thread can still give the CPU the flows while the backend reports a
    /// fault.
    committed: RxBackend,
    /// The staged transaction that the backend accepted, and its owner.
    staged: Option<(TableVersion, RxBackend)>,
    /// The committed transaction that waits for its swap, and its owner.
    committing: Option<(TableVersion, RxBackend)>,
    /// An accepted commit whose owner is not armed yet.
    arming: Option<Arming>,
    /// The commit time of a table that must go to the CPU, while the media
    /// handle has not taken the change.
    fallback: Option<(MediaTime, Instant)>,
}

impl fmt::Debug for Participant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Participant")
            .field("committed", &self.committed)
            .field("staged", &self.staged)
            .field("committing", &self.committing)
            .field("arming", &self.arming.as_ref().map(|arming| arming.target))
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

/// The work of one accepted commit.
struct Arming {
    target: TableVersion,
    at: MediaTime,
    backend: RxBackend,
    table: DeviceTable,
    /// The media handle took the table.
    sent: bool,
    attempt: u32,
    /// When to try again.
    next: Instant,
}

impl Participant {
    pub(super) fn new(control: Box<dyn RxControl>) -> Self {
        Self {
            control,
            committed: RxBackend::Cpu,
            staged: None,
            committing: None,
            arming: None,
            fallback: None,
        }
    }

    /// A table becomes committed without Stage, from media time 0: boot
    /// restore, system creation or adoption. Returns its owner.
    pub(super) fn start(&mut self, table: &DeviceTable, rate: SampleRate) -> RxBackend {
        self.forget();
        self.committed = self.control.start(table, rate);
        self.committed
    }

    /// The media handle did not take the table of [`Self::start`].
    pub(super) fn start_failed(&mut self, table: &DeviceTable) {
        if self.committed == RxBackend::Packet {
            self.control.commit_failed(table.version);
        }
        self.committed = RxBackend::Cpu;
    }

    /// The device leaves its system.
    pub(super) fn stop(&mut self) {
        self.forget();
        self.committed = RxBackend::Cpu;
        self.control.stop();
    }

    fn forget(&mut self) {
        self.staged = None;
        self.committing = None;
        self.arming = None;
        self.fallback = None;
    }

    /// The complete validated table of a final Stage chunk, before the
    /// device stages it.
    ///
    /// # Errors
    ///
    /// `BUSY` when the backend has no owner ready for the table.
    pub(super) fn stage(
        &mut self,
        now: Instant,
        rate: SampleRate,
        candidate: &StageCandidate<'_>,
    ) -> Result<(), ErrorCode> {
        // The device routing discarded the earlier staged transaction when
        // this one started.
        if let Some((old, _)) = self.staged.take() {
            self.control.discard(old, Discard::Superseded);
        }
        let backend = self
            .control
            .stage(
                now,
                &RxStage {
                    target: candidate.target,
                    table: candidate.table,
                    committed: candidate.committed,
                    committed_backend: self.committed,
                    rate,
                },
            )
            .map_err(|StageBusy| ErrorCode::Busy)?;
        self.staged = Some((candidate.target, backend));
        Ok(())
    }

    /// Tells the backend about a staged transaction that the device
    /// routing no longer holds.
    pub(super) fn sync(&mut self, routing: Option<StagedTxn>, why: Discard) {
        if let Some((target, _)) = self.staged
            && routing != Some(StagedTxn::Staged(target))
        {
            self.staged = None;
            self.control.discard(target, why);
        }
    }

    /// The device accepted the Commit of `target`, with `table` and T.
    pub(super) fn commit(
        &mut self,
        now: Now,
        target: TableVersion,
        at: MediaTime,
        table: &DeviceTable,
        media: &mut MediaHandle,
    ) {
        if self
            .committing
            .is_some_and(|(committing, _)| committing == target)
        {
            // The same Commit again: it is armed or arming.
            return;
        }
        let backend = match self.staged.take() {
            Some((staged, backend)) if staged == target => backend,
            other => {
                if let Some((staged, _)) = other {
                    self.control.discard(staged, Discard::Superseded);
                }
                RxBackend::Cpu
            }
        };
        if let Some(old) = self.arming.take() {
            // Only one transaction waits for T; an older one is past it.
            self.fail(&old, media, now.mono);
        }
        self.committing = Some((target, backend));
        self.arming = Some(Arming {
            target,
            at,
            backend,
            table: table.clone(),
            sent: false,
            attempt: 0,
            next: now.mono,
        });
        self.run(now, media);
    }

    /// The swap at T of a committed transaction.
    pub(super) fn swapped(&mut self, target: TableVersion, at: MediaTime) {
        if let Some((committing, backend)) = self.committing
            && committing == target
        {
            self.committing = None;
            self.committed = backend;
            self.control.swapped(target, at);
        }
    }

    /// Runs the arming that is due. The first attempt always runs; a retry
    /// runs only while media time is before T, and fails after it.
    pub(super) fn run(&mut self, now: Now, media: &mut MediaHandle) {
        if self.fallback.is_some_and(|(_, next)| next <= now.mono) {
            self.run_fallback(media, now.mono);
        }
        let Some(mut arming) = self.arming.take() else {
            return;
        };
        if arming.next > now.mono && now.media < arming.at {
            self.arming = Some(arming);
            return;
        }
        let late = arming.attempt > 0 && now.media >= arming.at;
        if !arming.sent {
            match media.commit_with(&arming.table, arming.at, arming.backend) {
                Ok(()) => arming.sent = true,
                Err(MediaError::Busy) if !late => {
                    arming.attempt += 1;
                    arming.next = now.mono.saturating_add(MEDIA_RETRY);
                    self.arming = Some(arming);
                    return;
                }
                Err(_) => {
                    self.fail(&arming, media, now.mono);
                    return;
                }
            }
        }
        let step = self.control.commit(
            now.mono,
            &RxCommit {
                target: arming.target,
                at: arming.at,
                backend: arming.backend,
                table: &arming.table,
                attempt: arming.attempt,
            },
        );
        match step {
            CommitStep::Armed => {}
            CommitStep::Retry(next) if now.media < arming.at => {
                arming.attempt += 1;
                arming.next = next.max(now.mono.saturating_add(MIN_RETRY));
                self.arming = Some(arming);
            }
            CommitStep::Retry(_) | CommitStep::Failed => self.fail(&arming, media, now.mono),
        }
    }

    /// The owner of a committed table cannot arm it: the backend hears it,
    /// and the CPU owns the table from T.
    fn fail(&mut self, arming: &Arming, media: &mut MediaHandle, now: Instant) {
        self.control.commit_failed(arming.target);
        if let Some((committing, backend)) = &mut self.committing
            && *committing == arming.target
        {
            *backend = RxBackend::Cpu;
        }
        if arming.sent && arming.backend == RxBackend::Packet {
            self.fallback = Some((arming.at, now));
            self.run_fallback(media, now);
        }
    }

    fn run_fallback(&mut self, media: &mut MediaHandle, now: Instant) {
        if let Some((at, _)) = self.fallback {
            self.fallback = match media.set_backend(at, RxBackend::Cpu) {
                Err(MediaError::Busy) => Some((at, now.saturating_add(MEDIA_RETRY))),
                // Not started: the media state went with the table.
                Ok(()) | Err(_) => None,
            };
        }
    }

    /// When [`Self::run`] next has work.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let arming = self.arming.as_ref().map(|arming| arming.next);
        let fallback = self.fallback.map(|(_, next)| next);
        arming.into_iter().chain(fallback).min()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::task::Waker;

    use tunnel_host::audio::{AudioApp, Block};
    use tunnel_host::media::driver::MediaDriver;
    use tunnel_host::media::packet::{Admit, Health, PacketRx, RxCycle, RxPacket};
    use tunnel_host::media::types::MediaConfig;
    use tunnel_host::net::Interfaces;
    use tunnel_host::net::sim::{HostClock, HostSpec, SimHost, SimNet};
    use tunnel_host::ptp_clock::PtpClockWriter;
    use tunnel_routing::table::empty_table;
    use tunnel_types::{DeviceCounters, Epoch, FlowId, Interface, RxStats, TxnId};

    use super::*;

    const RATE: SampleRate = SampleRate::Hz96000;
    const T: MediaTime = MediaTime(960);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        Start,
        Stage(TableVersion, RxBackend),
        Discard(TableVersion, Discard),
        Commit(TableVersion, u32, RxBackend),
        Failed(TableVersion),
        Swapped(TableVersion),
        Stop,
    }

    /// A backend that records each call. Stage chooses `stage`; each
    /// commit takes the next step, then retries 5 ms later.
    struct Fake {
        calls: Arc<Mutex<Vec<Call>>>,
        stage: Result<RxBackend, StageBusy>,
        steps: VecDeque<CommitStep>,
    }

    impl Fake {
        fn record(&self, call: Call) {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(call);
        }
    }

    impl RxControl for Fake {
        fn start(&mut self, _: &DeviceTable, _: SampleRate) -> RxBackend {
            self.record(Call::Start);
            RxBackend::Cpu
        }

        fn stage(&mut self, _: Instant, stage: &RxStage<'_>) -> Result<RxBackend, StageBusy> {
            self.record(Call::Stage(stage.target, stage.committed_backend));
            self.stage
        }

        fn discard(&mut self, target: TableVersion, why: Discard) {
            self.record(Call::Discard(target, why));
        }

        fn commit(&mut self, now: Instant, commit: &RxCommit<'_>) -> CommitStep {
            self.record(Call::Commit(commit.target, commit.attempt, commit.backend));
            self.steps
                .pop_front()
                .unwrap_or(CommitStep::Retry(now.saturating_add(ms(5))))
        }

        fn commit_failed(&mut self, target: TableVersion) {
            self.record(Call::Failed(target));
        }

        fn swapped(&mut self, target: TableVersion, _: MediaTime) {
            self.record(Call::Swapped(target));
        }

        fn stop(&mut self) {
            self.record(Call::Stop);
        }
    }

    struct Idle;

    impl AudioApp for Idle {
        fn process(&mut self, _: &mut Block<'_>) {}
    }

    impl PacketRx for Idle {
        fn receive(&mut self, _: &RxPacket<'_>) -> Admit {
            Admit::Full
        }

        fn cycle(&mut self, _: &RxCycle) -> Health {
            Health::Ready
        }

        fn flow_stats(&mut self, _: FlowId) -> Option<RxStats> {
            None
        }

        fn counters(&mut self) -> DeviceCounters {
            DeviceCounters::default()
        }
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn at(millis: u64, media: u64) -> Now {
        Now {
            mono: Instant::ZERO.saturating_add(ms(millis)),
            media: MediaTime(media),
        }
    }

    fn target(txn: u32) -> TableVersion {
        TableVersion {
            epoch: Epoch(1),
            txn: TxnId(txn),
        }
    }

    /// A participant, the record of its calls, and a media handle (started
    /// or not) whose driver is kept alive.
    struct Rig {
        participant: Participant,
        calls: Arc<Mutex<Vec<Call>>>,
        media: MediaHandle,
        table: DeviceTable,
        _driver: (MediaDriver, SimHost),
    }

    impl Rig {
        fn new(stage: Result<RxBackend, StageBusy>, steps: &[CommitStep], started: bool) -> Self {
            let net = SimNet::new(1);
            let host = net.add_host(HostSpec {
                name: String::from("device"),
                interfaces: Interfaces {
                    a: Interface {
                        address: Ipv4Addr::new(10, 0, 0, 1),
                        prefix: 24,
                    },
                    b: None,
                },
                clock: HostClock::default(),
            });
            let mut view = net.view(host, Waker::noop().clone());
            let (driver, mut media) = MediaDriver::new_with_packet_rx(
                &mut view,
                Waker::noop().clone(),
                MediaConfig {
                    port: 0,
                    endpoints: Vec::new(),
                    max_tx_flows: 0,
                    max_rx_flows: 2,
                    cut_waker: None,
                },
                PtpClockWriter::new().reader(),
                Box::new(Idle),
                Box::new(Idle),
            )
            .unwrap();
            if started {
                media.start(RATE).unwrap();
            }
            let calls = Arc::default();
            let mut participant = Participant::new(Box::new(Fake {
                calls: Arc::clone(&calls),
                stage,
                steps: steps.iter().copied().collect(),
            }));
            let table = empty_table(RATE, true);
            assert_eq!(participant.start(&table, RATE), RxBackend::Cpu);
            Self {
                participant,
                calls,
                media,
                table,
                _driver: (driver, view),
            }
        }

        fn calls(&self) -> Vec<Call> {
            std::mem::take(&mut *self.calls.lock().unwrap_or_else(PoisonError::into_inner))
        }

        fn stage(&mut self, txn: u32) -> Result<(), ErrorCode> {
            let candidate = StageCandidate {
                target: target(txn),
                table: &self.table,
                committed: &self.table,
            };
            self.participant.stage(Instant::ZERO, RATE, &candidate)
        }

        fn commit(&mut self, now: Now, txn: u32) {
            self.participant
                .commit(now, target(txn), T, &self.table, &mut self.media);
        }
    }

    /// Stage chooses before the reply; a new Stage discards the old one
    /// first; a staged transaction ends in one discard. A refusal stages
    /// nothing.
    #[test]
    fn staged_transactions_end_in_one_discard() {
        let mut rig = Rig::new(Ok(RxBackend::Packet), &[], true);
        assert_eq!(rig.calls(), [Call::Start]);
        rig.stage(1).unwrap();
        rig.stage(2).unwrap();
        rig.participant
            .sync(Some(StagedTxn::Staged(target(2))), Discard::Cancel);
        assert_eq!(
            rig.calls(),
            [
                Call::Stage(target(1), RxBackend::Cpu),
                Call::Discard(target(1), Discard::Superseded),
                Call::Stage(target(2), RxBackend::Cpu),
            ]
        );
        rig.participant.sync(None, Discard::Expired);
        rig.participant.sync(None, Discard::Authority);
        assert_eq!(rig.calls(), [Call::Discard(target(2), Discard::Expired)]);

        let mut refusing = Rig::new(Err(StageBusy), &[], true);
        refusing.calls();
        assert_eq!(refusing.stage(3), Err(ErrorCode::Busy));
        refusing.participant.sync(None, Discard::Cancel);
        assert_eq!(refusing.calls(), [Call::Stage(target(3), RxBackend::Cpu)]);
    }

    /// An accepted Commit arms its owner with bounded retries; Cancel and
    /// a change of authority do not touch it; the same Commit again changes
    /// nothing; the swap makes its owner the committed one.
    #[test]
    fn a_busy_commit_retries_until_armed_and_survives_cancel() {
        let retry = CommitStep::Retry(Instant::ZERO);
        let mut rig = Rig::new(
            Ok(RxBackend::Packet),
            &[retry, retry, CommitStep::Armed],
            true,
        );
        rig.calls();
        rig.stage(4).unwrap();
        rig.commit(at(0, 900), 4);
        // A retry is never sooner than the minimum wait.
        assert_eq!(rig.participant.next_deadline(), Some(at(1, 0).mono));
        rig.participant
            .sync(Some(StagedTxn::CommitWait(target(4), T)), Discard::Cancel);
        rig.participant.sync(None, Discard::Authority);
        rig.participant.run(at(0, 900), &mut rig.media);
        rig.participant.run(at(1, 910), &mut rig.media);
        rig.participant.run(at(2, 920), &mut rig.media);
        assert_eq!(rig.participant.next_deadline(), None);
        rig.commit(at(3, 930), 4);
        rig.participant.run(at(20, 950), &mut rig.media);
        rig.participant.swapped(target(4), T);
        rig.stage(5).unwrap();
        assert_eq!(
            rig.calls(),
            [
                Call::Stage(target(4), RxBackend::Cpu),
                Call::Commit(target(4), 0, RxBackend::Packet),
                Call::Commit(target(4), 1, RxBackend::Packet),
                Call::Commit(target(4), 2, RxBackend::Packet),
                Call::Swapped(target(4)),
                Call::Stage(target(5), RxBackend::Packet),
            ]
        );
    }

    /// No silent success: a retry that reaches T, a failed arming and a
    /// media refusal each end in one `commit_failed`, and the CPU owns the
    /// table after its swap.
    #[test]
    fn every_failed_arming_is_reported_once_and_the_cpu_takes_the_table() {
        let mut rig = Rig::new(Ok(RxBackend::Packet), &[], true);
        rig.calls();
        rig.stage(7).unwrap();
        rig.commit(at(0, 950), 7);
        rig.participant.run(at(5, 959), &mut rig.media);
        rig.participant.run(at(6, 960), &mut rig.media);
        rig.participant.run(at(20, 970), &mut rig.media);
        assert_eq!(rig.participant.next_deadline(), None);
        rig.participant.swapped(target(7), T);
        rig.stage(8).unwrap();
        assert_eq!(
            rig.calls(),
            [
                Call::Stage(target(7), RxBackend::Cpu),
                Call::Commit(target(7), 0, RxBackend::Packet),
                Call::Commit(target(7), 1, RxBackend::Packet),
                Call::Commit(target(7), 2, RxBackend::Packet),
                Call::Failed(target(7)),
                Call::Swapped(target(7)),
                Call::Stage(target(8), RxBackend::Cpu),
            ]
        );

        let mut failing = Rig::new(Ok(RxBackend::Packet), &[CommitStep::Failed], true);
        failing.calls();
        failing.stage(9).unwrap();
        failing.commit(at(0, 900), 9);
        assert_eq!(
            failing.calls()[1..],
            [
                Call::Commit(target(9), 0, RxBackend::Packet),
                Call::Failed(target(9)),
            ]
        );

        // Media not started: the table never reaches it.
        let mut refused = Rig::new(Ok(RxBackend::Packet), &[CommitStep::Armed], false);
        refused.calls();
        refused.stage(10).unwrap();
        refused.commit(at(0, 900), 10);
        refused.participant.stop();
        assert_eq!(
            refused.calls(),
            [
                Call::Stage(target(10), RxBackend::Cpu),
                Call::Failed(target(10)),
                Call::Stop,
            ]
        );
    }
}
