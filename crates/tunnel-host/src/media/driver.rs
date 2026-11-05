//! The media driver: the host cycle on the network thread.

pub(crate) mod handoff;
#[cfg(test)]
mod packet_tests;

use std::fmt;
use std::num::NonZeroU8;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Waker;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use tunnel_media::{
    Arrival, Disposition, InternalTime, Invalid, MediaHeader, Sample, SelectedMap, TxFlow,
};
use tunnel_types::constants::DSCP_MEDIA_DEFAULT;
use tunnel_types::{
    DeviceCounters, EndpointKind, GroupId, Instant, MediaTime, Path, PtpTimestamp, SampleRate,
};

use self::handoff::{Capacity, Command, Commit, Cut, Garbage, Media, ProtectSnapshot, REPORTS};
use super::handle::MediaHandle;
use super::packet::{Admit, Cadence, Health, PacketRx, PacketStats, RxBackend, RxCycle, RxPacket};
use super::types::{ArrivalOffset, MediaConfig, MediaStats};
use crate::audio::{AudioApp, AudioBuffers, AudioLayout};
use crate::driver::{Driver, Period};
use crate::net::{BindAt, BindSpec, MAX_DATAGRAM, Memberships, Net, NetError, Received, SocketId};
use crate::ptp_clock::{ClockMapping, PtpClock};

/// Stable order of process-lifetime, diagnostic-only receive counters: the
/// CPU receiver's disposition of each datagram that it judges, also of the
/// flows that a packet backend owns. The final counter counts drops before
/// the receiver because the mapping is invalid or cannot convert the stored
/// monotonic timestamp to PTP time. Stale datagrams are in
/// [`MediaStats::packet`].
pub const RX_DISPOSITION_NAMES: [&str; 12] = [
    "accepted",
    "duplicate",
    "late",
    "wrong_generation",
    "unknown_flow",
    "invalid_short",
    "invalid_version",
    "invalid_type",
    "invalid_misaligned",
    "invalid_length",
    "invalid_early",
    "dropped_invalid_mapping",
];
static RX_DISPOSITIONS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

/// Loads cumulative receive diagnostics across all media drivers in this process.
/// Each counter is atomic; the array is not a coherent snapshot across counters.
pub fn rx_disposition_diagnostics() -> [u64; 12] {
    std::array::from_fn(|index| RX_DISPOSITIONS[index].load(Ordering::Relaxed))
}

/// The index of `dropped_invalid_mapping` in [`RX_DISPOSITION_NAMES`].
const DROPPED_INVALID_MAPPING: usize = 11;

fn count_disposition(disposition: Disposition) {
    RX_DISPOSITIONS[disposition_index(disposition)].fetch_add(1, Ordering::Relaxed);
}

const fn disposition_index(disposition: Disposition) -> usize {
    match disposition {
        Disposition::Accepted => 0,
        Disposition::Duplicate => 1,
        Disposition::Late => 2,
        Disposition::WrongGeneration => 3,
        Disposition::UnknownFlow => 4,
        Disposition::Invalid(Invalid::Short) => 5,
        Disposition::Invalid(Invalid::Version) => 6,
        Disposition::Invalid(Invalid::Type) => 7,
        Disposition::Invalid(Invalid::Misaligned) => 8,
        Disposition::Invalid(Invalid::Length) => 9,
        Disposition::Invalid(Invalid::Early) => 10,
    }
}

fn count_invalid_mapping() {
    RX_DISPOSITIONS[DROPPED_INVALID_MAPPING].fetch_add(1, Ordering::Relaxed);
}

/// The names of [`seam_skip_diagnostics`], in [`SeamSkip`] order.
pub const SEAM_SKIP_NAMES: [&str; 3] = ["fault", "cpu_owned", "no_map"];
static SEAM_SKIPS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Loads the cumulative counts of datagrams that the receiver accepted and
/// the packet seam did not give to the backend, across all media drivers
/// in this process ([`SEAM_SKIP_NAMES`]). With a packet backend each
/// accepted datagram is forwarded, full ([`PacketStats`]), or one of these.
pub fn seam_skip_diagnostics() -> [u64; 3] {
    std::array::from_fn(|index| SEAM_SKIPS[index].load(Ordering::Relaxed))
}

/// Why the packet seam kept an accepted datagram from the backend.
#[derive(Clone, Copy)]
enum SeamSkip {
    /// The backend reported a fault: the CPU owns every datagram from the
    /// next cycle. A datagram that the receiver only judged is lost.
    Fault = 0,
    /// The current table does not give its flow at its timestamp to the
    /// packet backend: the CPU receiver keeps it when it stores samples.
    CpuOwned = 1,
    /// No held map selects its timestamp. The receiver accepted it with
    /// one, so this is a defect: nothing presents it.
    NoMap = 2,
}

fn count_seam_skip(skip: SeamSkip) {
    SEAM_SKIPS[skip as usize].fetch_add(1, Ordering::Relaxed);
}

/// The most cycles that one poll runs to catch up after a late start.
/// Further behind, the cycle grid starts again at the current time.
const MAX_CATCH_UP: usize = 64;

/// The most cycles per timer wake ([`Cadence::wake_cycles`]): half of
/// [`MAX_CATCH_UP`], so a late wake still catches up.
const MAX_WAKE_CYCLES: NonZeroU8 = NonZeroU8::new(32).unwrap();

/// When the PTP clock gives no time for the next cycle (outside its
/// range), the driver looks again after this long.
const RETRY: Duration = Duration::from_millis(1);

/// Runs the host cycle of 09 section 4.6 with tunnel-media.
///
/// Each poll is one cycle ([PROF-38]): wait until PTP time reaches c / rate,
/// read every media datagram that arrived by then into the receiver,
/// present the sink samples, call the app, packetise and send, and record
/// the cycle lateness. A poll that comes late runs each missed cycle in
/// turn, and each takes only the datagrams that arrived by its own start
/// ([`Net::recv_until`]): so the receive ring never overwrites samples that
/// a missed cycle has not presented yet. It never allocates, takes a lock
/// or blocks inside a cycle ([PROF-36]); it binds its media sockets with
/// `wake: false`, unless their readers drain in batches.
///
/// Changes from the [`MediaHandle`] come through a wait-free ring and are
/// applied after the cycle; the objects that the cycle stops using go back
/// through another ring and are freed on the control thread. Multicast
/// joins and leaves run on the control thread ([`Net::memberships`]): the
/// network thread only takes the ready group readers at its next receive.
///
/// While the PTP clock is not valid, the cycle runs with zeros: it drops
/// what arrives, presents nothing and sends nothing ([TIME-37]). When the
/// clock steps, it discards the buffered samples, restarts every TX flow
/// and starts the cycle grid again on the new timeline ([TIME-36]).
///
/// # Packet backend
///
/// With [`Self::new_with_packet_rx`], a [`PacketRx`] can own the RX flows
/// of a table ([`MediaHandle::commit_with`]). Its media sockets capture
/// the PTP mapping with each receive timestamp ([`Net::bind_with_mapping`]),
/// and every datagram is converted with its own captured mapping, never
/// with the cycle's; one of another timeline than the receiver's samples
/// is dropped and counted as stale. The CPU receiver judges every other
/// datagram and moves its time on in every cycle, so its counters and lost
/// decisions do not depend on the owner. A datagram that it accepts for a
/// flow that the backend owns, by flow ID and timestamp, then goes to the
/// backend with the held map that judged it. While the backend owns the
/// current table, the cycle skips the CPU presentation, the audio buffers
/// and the app, and TX flows send silence, or nothing when the backend
/// sends them itself ([`PacketRx::sends_tx`]); with a backend that keeps its
/// flows ([`PacketRx::keeps_ownership`]) the receiver also stores no
/// samples then, unless a committed next table is the CPU's. Every cycle
/// still runs, receives, sends, takes commands and reports.
///
/// # Batched readers
///
/// With a [`Cadence::batch`], the media readers drain their sockets in
/// batches and wake the driver after each drain. A cycle runs only when
/// every datagram stamped by its start is drained ([`Net::drained_until`]):
/// so a datagram never comes after the cycle that it was due in, and each
/// cycle takes the same datagrams as with one read per datagram. Cycles
/// then run up to a drain period plus the guard late, and the reported
/// lateness shows it.
pub struct MediaDriver {
    clock: PtpClock,
    audio: Audio,
    io: Io,
    commands: Consumer<Command>,
    /// The media state; `None` before the first start.
    media: Option<Box<Media>>,
    deadline_cache: CycleDeadlineCache,
    /// The packet backend's cadence, with at most [`MAX_WAKE_CYCLES`].
    cadence: Cadence,
}

/// Reuses an exact inverse only for the same mapping, rate and cycle time.
#[derive(Default)]
struct CycleDeadlineCache {
    entry: Option<((ClockMapping, SampleRate, MediaTime), Option<Instant>)>,
    #[cfg(test)]
    computations: usize,
}

impl CycleDeadlineCache {
    fn get(&mut self, mapping: &ClockMapping, c: MediaTime, rate: SampleRate) -> Option<Instant> {
        let key = (*mapping, rate, c);
        if let Some((cached_key, start)) = self.entry.as_ref()
            && *cached_key == key
        {
            return *start;
        }
        let start = mapping.mono_at(c, rate);
        self.entry = Some((key, start));
        #[cfg(test)]
        {
            self.computations += 1;
        }
        start
    }
}

/// The app and its buffers.
struct Audio {
    app: Box<dyn AudioApp>,
    layout: AudioLayout,
    buffers: AudioBuffers,
}

/// The sockets, the receive buffer, and the rings back to the control
/// thread.
struct Io {
    /// The media socket of each path.
    sockets: [Option<SocketId>; 2],
    packet: Box<[u8]>,
    garbage: Producer<Garbage>,
    reports: Producer<MediaStats>,
    empties: Consumer<MediaStats>,
    /// [`MediaStats::send_errors`].
    send_errors: u64,
    /// [`MediaStats::garbage_overruns`].
    garbage_overruns: u64,
    /// The packet backend.
    backend: Option<Box<dyn PacketRx>>,
    /// [`MediaStats::packet`].
    packet_stats: PacketStats,
    /// [`MediaStats::arrival_offset`] since the last report.
    arrival_offset: Option<ArrivalOffset>,
    /// [`PacketRx::keeps_ownership`] of the backend.
    keeps_ownership: bool,
    /// [`PacketRx::sends_tx`] of the backend.
    sends_tx: bool,
    /// Self-made cuts of protected groups, to the control thread (03
    /// AB-27).
    cuts: Producer<Cut>,
    /// Snapshots of the protected groups' states, to the control thread
    /// (03 AB-34).
    states: Producer<ProtectSnapshot>,
    /// [`MediaConfig::cut_waker`].
    cut_waker: Option<Waker>,
}

impl fmt::Debug for MediaDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaDriver")
            .field("sockets", &self.io.sockets)
            .field("media", &self.media)
            .finish_non_exhaustive()
    }
}

impl MediaDriver {
    /// Binds the media socket on each path, and returns the driver and the
    /// control driver's handle. `waker` is the driver's worker waker: the
    /// handle wakes the driver when it gives it work while it is idle.
    ///
    /// The sockets mark media with the default media DSCP until a table
    /// sets one ([WIRE-04]), send multicast with TTL 1 ([WIRE-05]) and set
    /// Don't Fragment ([WIRE-01]).
    ///
    /// # Errors
    ///
    /// [`NetError::Bind`] when a media port cannot be bound ([PROF-29]).
    pub fn new(
        net: &mut dyn Net,
        waker: Waker,
        config: MediaConfig,
        clock: PtpClock,
        app: Box<dyn AudioApp>,
    ) -> Result<(Self, MediaHandle), NetError> {
        Self::build(net, waker, config, clock, app, None)
    }

    /// As [`Self::new`], with a packet backend: tables committed with
    /// [`RxBackend::Packet`] give their RX datagrams to `packet`. `app` runs
    /// while the CPU owns the current table.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub fn new_with_packet_rx(
        net: &mut dyn Net,
        waker: Waker,
        config: MediaConfig,
        clock: PtpClock,
        app: Box<dyn AudioApp>,
        packet: Box<dyn PacketRx>,
    ) -> Result<(Self, MediaHandle), NetError> {
        Self::build(net, waker, config, clock, app, Some(packet))
    }

    fn build(
        net: &mut dyn Net,
        waker: Waker,
        config: MediaConfig,
        clock: PtpClock,
        app: Box<dyn AudioApp>,
        backend: Option<Box<dyn PacketRx>>,
    ) -> Result<(Self, MediaHandle), NetError> {
        let MediaConfig {
            port,
            endpoints,
            max_tx_flows,
            max_rx_flows,
            cut_waker,
        } = config;
        let interfaces = net.interfaces();
        let mut cadence = backend
            .as_deref()
            .map_or_else(Cadence::default, PacketRx::cadence);
        let keeps_ownership = backend.as_deref().is_some_and(PacketRx::keeps_ownership);
        let sends_tx = backend.as_deref().is_some_and(PacketRx::sends_tx);
        cadence.wake_cycles = cadence.wake_cycles.min(MAX_WAKE_CYCLES);
        let capacity = Capacity {
            rx: usize::from(max_rx_flows),
            tx: usize::from(max_tx_flows),
        };
        let mut sockets = [None; 2];
        let mut memberships: [Option<Box<dyn Memberships>>; 2] = [None, None];
        for ((slot, groups), path) in sockets
            .iter_mut()
            .zip(&mut memberships)
            .zip([Path::A, Path::B])
        {
            if interfaces.get(path).is_some() {
                let spec = BindSpec {
                    at: BindAt::Path(path),
                    port,
                    dscp: DSCP_MEDIA_DEFAULT,
                    multicast_ttl: NonZeroU8::MIN,
                    dont_fragment: true,
                    // A batched reader wakes the driver once per drain.
                    wake: cadence.batch.is_some(),
                    precise: true,
                    batch: cadence.batch,
                };
                let socket = match backend {
                    Some(_) => net.bind_with_mapping(&spec, &clock)?,
                    None => net.bind(&spec)?,
                };
                *groups = Some(net.memberships(socket, capacity.groups())?);
                *slot = Some(socket);
            }
        }
        let (commands, command_reader) = RingBuffer::new(handoff::COMMANDS);
        let (garbage, garbage_reader) = RingBuffer::new(capacity.garbage());
        let (reports, report_reader) = RingBuffer::new(REPORTS);
        let (cuts, cut_reader) = RingBuffer::new(handoff::CUTS);
        let (states, state_reader) = RingBuffer::new(handoff::SNAPSHOTS);
        let (mut empty_writer, empties) = RingBuffer::new(REPORTS);
        for _ in 0..REPORTS {
            // The ring has room for every buffer.
            let _ = empty_writer.push(handoff::empty_report(capacity));
        }
        let layout = AudioLayout::new(&endpoints);
        let driver = Self {
            clock,
            audio: Audio {
                app,
                buffers: AudioBuffers::new(&layout),
                layout,
            },
            io: Io {
                sockets,
                packet: vec![0; MAX_DATAGRAM].into_boxed_slice(),
                garbage,
                reports,
                empties,
                send_errors: 0,
                garbage_overruns: 0,
                backend,
                packet_stats: PacketStats::default(),
                arrival_offset: None,
                keeps_ownership,
                sends_tx,
                cuts,
                states,
                cut_waker,
            },
            commands: command_reader,
            media: None,
            deadline_cache: CycleDeadlineCache::default(),
            cadence,
        };
        let ends = handoff::ControlEnds {
            garbage: garbage_reader,
            reports: report_reader,
            empties: empty_writer,
            cuts: cut_reader,
            states: state_reader,
        };
        let handle = MediaHandle::new(commands, ends, waker, capacity, memberships);
        Ok((driver, handle))
    }

    /// `now`, held back to where the batched media readers have drained
    /// every datagram ([`Cadence::batch`]); `now` without them.
    fn drained(&self, now: Instant, net: &dyn Net) -> Instant {
        if self.cadence.batch.is_none() {
            return now;
        }
        self.io
            .sockets
            .iter()
            .flatten()
            .filter_map(|&socket| net.drained_until(socket))
            .fold(now, Instant::min)
    }

    /// Runs every cycle that is due at `now` and drained ([PROF-38],
    /// [`Self::drained`]).
    fn run_cycles(&mut self, now: Instant, net: &mut dyn Net) {
        let drained = self.drained(now, net);
        let Some(media) = self.media.as_deref_mut() else {
            return;
        };
        let mapping = self.clock.mapping();
        if mapping.steps != media.steps {
            // [TIME-36]: buffered samples belong to the old timeline.
            media.steps = mapping.steps;
            media.receiver.clock_step();
            media.tx.iter_mut().for_each(TxFlow::restart);
            media.next = None;
        }
        for _ in 0..MAX_CATCH_UP {
            let Some(c) = media.next.or_else(|| media.grid_start(&mapping, now)) else {
                return;
            };
            let start = self.deadline_cache.get(&mapping, c, media.rate);
            if start.is_none_or(|start| start > drained) {
                media.next = Some(c);
                return;
            }
            media.cycle(
                c,
                (now, start),
                &mapping,
                net,
                &mut self.audio,
                &mut self.io,
            );
        }
        // Too far behind: start the grid again at the current time.
        media.next = None;
    }

    /// Applies the control thread's changes, after the cycle.
    fn take_commands(&mut self) {
        while let Ok(command) = self.commands.pop() {
            match command {
                Command::Replace(media) => {
                    if let Some(old) = self.media.replace(media) {
                        if old.owner != RxBackend::Cpu {
                            // The new media state starts with the CPU.
                            self.io.packet_stats.switches += 1;
                        }
                        self.io.retire(Garbage::Media(old));
                    }
                }
                Command::Commit(commit) => match self.media.as_deref_mut() {
                    Some(media) => media.commit(commit, &mut self.io),
                    None => self.io.retire(Garbage::Commit(commit)),
                },
                Command::Backend { at, backend } => {
                    if let Some(media) = self.media.as_deref_mut() {
                        media.owners.set_backend(at, backend);
                    }
                }
                Command::ProtectSwitch { group, side } => {
                    if let Some(media) = self.media.as_deref_mut() {
                        media.receiver.protect_switch(group, side);
                    }
                }
            }
        }
    }
}

impl Driver for MediaDriver {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        self.run_cycles(now, net);
        self.take_commands();
        // A start can make a cycle due at once.
        self.run_cycles(now, net);
        let drained = self.drained(now, net);
        let media = self.media.as_deref_mut()?;
        let mapping = self.clock.mapping();
        let cycle_start = media.next.or_else(|| media.grid_start(&mapping, now));
        media.next = cycle_start;
        let wake = cycle_start
            .map(|c| media.wake_cycle(c, self.cadence.wake_cycles, self.io.sends_tx))
            .and_then(|c| self.deadline_cache.get(&mapping, c, media.rate));
        // The batched readers have not drained up to the wake cycle: only a
        // drain can make it due, and each drain wakes the driver, so the
        // timer is a fallback after the next drain.
        let fallback = self
            .cadence
            .batch
            .map_or(RETRY, |batch| batch.period.saturating_add(RETRY));
        Some(match wake {
            Some(start) if start > drained && drained < now => {
                start.max(now).saturating_add(fallback)
            }
            Some(start) => start,
            None => now.saturating_add(RETRY),
        })
    }

    fn period(&self) -> Option<Period> {
        self.media.as_deref().map(|media| Period {
            frames: u32::from(media.cycle.samples()),
            rate: media.rate.hz(),
        })
    }
}

impl Media {
    /// The first cycle start at or after the media time of `now`: a
    /// multiple of B (09 section 4.6).
    fn grid_start(&self, mapping: &ClockMapping, now: Instant) -> Option<MediaTime> {
        mapping.media(now, self.rate)?.packet_ceil(self.cycle)
    }

    /// The cycle at whose start the timer wakes the driver: `c`, or, while
    /// the backend presents and no TX flow sends on the CPU (none, or the
    /// backend sends them: `sends_tx`), the first cycle start at or after
    /// `c` that is a multiple of `wake_cycles` cycles. The cycles before it
    /// run at that wake, each with its own datagrams.
    fn wake_cycle(&self, c: MediaTime, wake_cycles: NonZeroU8, sends_tx: bool) -> MediaTime {
        if self.owner != RxBackend::Packet || !(self.tx.is_empty() || sends_tx) {
            return c;
        }
        let span = u64::from(self.cycle.samples()) * u64::from(wake_cycles.get());
        c.0.checked_next_multiple_of(span).map_or(c, MediaTime)
    }

    /// One host cycle that starts at media time `c` ([PROF-38]). Allocates
    /// nothing, takes no lock and does not block ([PROF-36]). The start
    /// time comes from the due test using this same mapping.
    fn cycle(
        &mut self,
        c: MediaTime,
        (now, start): (Instant, Option<Instant>),
        mapping: &ClockMapping,
        net: &mut dyn Net,
        audio: &mut Audio,
        io: &mut Io,
    ) {
        if let Some((size, _)) = self
            .next_cycle_size
            .filter(|&(size, at)| c >= at && c.is_packet_aligned(size))
        {
            self.cycle = size;
            self.next_cycle_size = None;
            self.receiver
                .set_internal_time(InternalTime::Host { cycle: size });
        }
        let owner = self.owner_at(c, io, &mut audio.buffers);
        let cpu = owner == RxBackend::Cpu;
        let frames = self.cycle.samples();
        let valid = mapping.valid;
        // Step 6, measured at the start: actual start time − c / rate.
        if let Some(start) = start {
            self.max_lateness = self.max_lateness.max(now.saturating_since(start));
        }

        // Step 2: every datagram that arrived by the cycle start, then lost
        // decisions up to it. The deadline is the start of the cycle that
        // hands off the packet's first sample ([PROF-15]), so a datagram
        // that came later is late here or due in a later cycle. The
        // receiver's time moves on whoever presents: lost decisions and
        // map releases do not depend on the owner.
        let until = start.filter(|_| valid).unwrap_or(Instant::MAX);
        self.receive(net, mapping, valid, until, io);
        if let Ok(start) = c.instant(self.rate) {
            self.receiver
                .advance_retiring(start, &mut |item| io.retire(Garbage::Retired(item)));
        }

        // Step 3: presentation times c to c + B − 1; zero where nothing is
        // presented ([TIME-48]) and while time is not valid ([TIME-37]).
        // The cycle start is the deadline of each protected group slot that
        // starts in the block, so the groups decide here first (03 AB-27).
        let Audio {
            app,
            layout,
            buffers,
        } = audio;
        let mut withheld = false;
        if cpu {
            buffers.clear();
            if valid {
                let cut = |group, at| io.cut(group, at);
                self.receiver.decide_groups(c, self.cycle, cut);
                // Overflow leaves the cleared buffers at zero, with no
                // callbacks.
                let _ = self
                    .receiver
                    .present_block(c, self.cycle, |sink, offset, block| {
                        if let Some(samples) = layout
                            .index(sink, EndpointKind::Sink)
                            .and_then(|index| buffers.sink_mut(index))
                        {
                            block.copy_to_i32(&mut samples[offset..]);
                        }
                    });
            }

            // Step 4: the app takes the sinks and gives the sources, with
            // media timestamps c to c + B − 1 ([TIME-38]).
            let mut block = buffers.block(layout, c, usize::from(frames));
            block.clock = Some(*mapping);
            app.process(&mut block);
            // The app may mark the cycle as not rendered (03 AB-25).
            withheld = block.is_withheld();
        }

        // Step 5: every packet whose samples are now complete
        // ([TIME-39], [PROF-16]), unless the backend sends them.
        if valid && !(io.sends_tx && owner == RxBackend::Packet) {
            for flow in &mut self.tx {
                flow.send(
                    c,
                    u32::from(frames),
                    withheld,
                    |channel, time| {
                        let offset = usize::try_from(time.0 - c.0).unwrap_or(usize::MAX);
                        layout
                            .index(channel, EndpointKind::Source)
                            .and_then(|index| buffers.source(index))
                            .and_then(|samples| samples.get(offset))
                            .map_or(Sample::ZERO, |&value| to_sample(value))
                    },
                    |packet| {
                        let Some(socket) = io.socket(packet.path) else {
                            return;
                        };
                        for to in packet.addresses() {
                            // A send error loses that datagram only; the
                            // receivers count it as lost.
                            if net.send(socket, to, packet.datagram).is_err() {
                                io.send_errors += 1;
                            }
                        }
                    },
                );
            }
        }

        if let Some(backend) = io.backend.as_deref_mut() {
            let cycle = RxCycle {
                start: c,
                size: self.cycle,
                mapping: *mapping,
                owner,
            };
            self.fault = backend.cycle(&cycle) == Health::Fault;
        }

        let Some(end) = c.checked_add(u64::from(frames)) else {
            self.next = None;
            return;
        };
        self.send_protect_changes(io);
        self.retire_finished(end, io);
        if let Some((dscp, _)) = self.dscp_change.filter(|&(_, at)| c >= at) {
            self.dscp = dscp;
            self.dscp_change = None;
            for socket in io.sockets.into_iter().flatten() {
                let _ = net.set_dscp(socket, dscp);
            }
        }
        self.report(c, end, io);
        self.next = Some(end);
    }

    /// Step 2 of [PROF-38]: every datagram that arrived by `until` goes to
    /// the receiver with its arrival time on the PTP clock ([TIME-42]).
    /// While time is not valid they are dropped ([TIME-37]).
    ///
    /// With a packet backend, each datagram's arrival comes from the
    /// mapping that its reader captured with the timestamp, and a datagram
    /// whose mapping belongs to another timeline than the receiver's
    /// samples is dropped as stale. The receiver judges every other
    /// datagram; the backend gets those that the receiver accepts for the
    /// flows that it owns, with the held map that judged them. The
    /// receiver stores no samples while only a backend that keeps its
    /// flows can present them.
    fn receive(
        &mut self,
        net: &mut dyn Net,
        mapping: &ClockMapping,
        valid: bool,
        until: Instant,
        io: &mut Io,
    ) {
        let Io {
            sockets,
            packet: buffer,
            backend,
            packet_stats: stats,
            arrival_offset,
            keeps_ownership,
            ..
        } = io;
        let rate = self.rate;
        let store = !*keeps_ownership || self.cpu_may_present();
        // Every datagram with a media header: `arrival − instant(t0)`.
        let mut note = |header: Option<MediaHeader>, time: PtpTimestamp| {
            if let Some(t0) = header.and_then(|header| header.timestamp.instant(rate).ok()) {
                let offset = time.nanos_since(t0);
                let offset =
                    i64::try_from(offset).unwrap_or(if offset < 0 { i64::MIN } else { i64::MAX });
                *arrival_offset = Some(ArrivalOffset::widen(*arrival_offset, offset));
            }
        };
        for (socket, path) in sockets.iter().copied().zip([Path::A, Path::B]) {
            let Some(socket) = socket else {
                continue;
            };
            // Each datagram is lent from the reader's ring when it can be.
            let mut take = |received: &Received, datagram: &[u8]| {
                let interface = received.path.unwrap_or(path);
                let Some(backend) = backend.as_deref_mut() else {
                    let Some(time) = mapping.ptp(received.at).filter(|_| valid) else {
                        count_invalid_mapping();
                        return;
                    };
                    note(MediaHeader::decode(datagram).ok(), time);
                    let arrival = Arrival {
                        time,
                        interface,
                        dscp: received.dscp,
                    };
                    count_disposition(self.receiver.receive(datagram, &arrival));
                    return;
                };
                if !valid {
                    count_invalid_mapping();
                    return;
                }
                let Some((captured, time)) = received
                    .mapping
                    .filter(|captured| captured.valid)
                    .and_then(|captured| Some((captured, captured.ptp(received.at)?)))
                else {
                    stats.unmapped += 1;
                    count_invalid_mapping();
                    return;
                };
                if captured.steps != self.steps {
                    stats.stale += 1;
                    return;
                }
                let header = MediaHeader::decode(datagram).ok();
                note(header, time);
                let arrival = Arrival {
                    time,
                    interface,
                    dscp: received.dscp,
                };
                let disposition = if store {
                    self.receiver.receive(datagram, &arrival)
                } else {
                    self.receiver.judge(datagram, &arrival)
                };
                count_disposition(disposition);
                if disposition != Disposition::Accepted {
                    return;
                }
                let (header, map) = match self.seam_map(header) {
                    Ok(taken) => taken,
                    Err(skip) => return count_seam_skip(skip),
                };
                let packet = RxPacket {
                    datagram,
                    header,
                    received: received.at,
                    mapping: captured,
                    arrival,
                    map,
                };
                match backend.receive(&packet) {
                    Admit::Queued => stats.forwarded += 1,
                    Admit::Full => stats.full += 1,
                }
            };
            while let Ok(true) = net.recv_until_with(socket, buffer, until, &mut take) {}
        }
    }

    /// Returns the header and the held map of an accepted datagram that the
    /// packet backend takes, or why the seam keeps it from the backend.
    fn seam_map(
        &self,
        header: Option<MediaHeader>,
    ) -> Result<(MediaHeader, SelectedMap<'_>), SeamSkip> {
        if self.fault {
            return Err(SeamSkip::Fault);
        }
        // The receiver accepted it, so it has a media header.
        let header = header
            .filter(|header| self.owners.packet_owns(header.flow, header.timestamp))
            .ok_or(SeamSkip::CpuOwned)?;
        // Accepted: a held map applies to the timestamp.
        let map = self
            .receiver
            .selected_map(header.flow, header.timestamp)
            .ok_or(SeamSkip::NoMap)?;
        Ok((header, map))
    }

    /// A CPU cycle may present the samples received now: the CPU owns the
    /// cycle (also after a fault), or a committed next table is the CPU's.
    fn cpu_may_present(&self) -> bool {
        self.owner == RxBackend::Cpu
            || self
                .owners
                .next
                .as_ref()
                .is_some_and(|next| next.backend == RxBackend::Cpu)
    }

    /// Moves the table owners on to cycle `c`, and returns the owner that
    /// presents it: the current table's, or the CPU without a backend or
    /// while it reports a fault.
    fn owner_at(&mut self, c: MediaTime, io: &mut Io, buffers: &mut AudioBuffers) -> RxBackend {
        self.owners
            .advance(c, &mut |table| io.retire(Garbage::Segment(table)));
        let owner = match io.backend {
            Some(_) if !self.fault => self.owners.current.backend,
            _ => RxBackend::Cpu,
        };
        if owner != self.owner {
            // The backend has none of the samples from before it took
            // over. The receiver keeps judging, so its slot records and
            // lost decisions stay current for a switch back, and so do its
            // samples unless the backend keeps its flows.
            // TX flows send silence while the app does not run.
            io.packet_stats.switches += 1;
            if owner == RxBackend::Packet {
                buffers.clear();
            }
            self.owner = owner;
        }
        owner
    }

    /// Moves TX flows whose last packet is out to the garbage ring.
    fn retire_finished(&mut self, now: MediaTime, io: &mut Io) {
        let mut index = 0;
        while let Some(flow) = self.tx.get(index) {
            if flow.is_finished(now) {
                io.retire(Garbage::Tx(self.tx.remove(index)));
            } else {
                index += 1;
            }
        }
    }

    /// Sends a telemetry report in the cycle that crosses a second of media
    /// time: RX counters and margins, device counters, B and the largest
    /// lateness ([ROUTE-62], [PROF-39]). With no empty buffer it skips the
    /// report and keeps the margins and the lateness for the next one.
    fn report(&mut self, c: MediaTime, end: MediaTime, io: &mut Io) {
        if self.rate.div_rem(c.0).0 == self.rate.div_rem(end.0).0 {
            return;
        }
        let Ok(mut stats) = io.empties.pop() else {
            return;
        };
        stats.rx.clear();
        let packet = self.owner == RxBackend::Packet;
        for flow in self.receiver.flows_mut() {
            if stats.rx.len() == stats.rx.capacity() {
                break;
            }
            // The receiver judged every datagram; a backend that judges
            // more gives its own values for its flows.
            let owned = io
                .backend
                .as_deref_mut()
                .filter(|_| packet && self.owners.owns_now(flow.id()))
                .and_then(|backend| backend.flow_stats(flow.id()));
            stats.rx.push(owned.unwrap_or_else(|| flow.report()));
        }
        stats.counters = self.receiver.counters();
        // Each report also refreshes the protected states, in case a
        // snapshot of a change found the ring full.
        self.push_states(io);
        if let Some(backend) = io.backend.as_deref_mut() {
            stats.counters = add(stats.counters, backend.counters());
            io.packet_stats.owner = self.owner;
            stats.packet = Some(io.packet_stats);
        }
        stats.cycle = Some(self.cycle);
        stats.max_lateness = std::mem::take(&mut self.max_lateness);
        stats.arrival_offset = io.arrival_offset.take();
        stats.send_errors = io.send_errors;
        stats.garbage_overruns = io.garbage_overruns;
        // The ring has room for every buffer.
        let _ = io.reports.push(stats);
    }

    /// A changed protected state goes to the control thread at once, and
    /// wakes it (03 AB-33, AB-34).
    fn send_protect_changes(&mut self, io: &mut Io) {
        if self.receiver.protect_changed() {
            self.push_states(io);
            if let Some(waker) = &io.cut_waker {
                waker.wake_by_ref();
            }
        }
    }

    /// Sends the protected groups' states to the control thread (03
    /// AB-34). A full ring keeps the older snapshots: the next change or
    /// report sends one again.
    fn push_states(&self, io: &mut Io) {
        let mut snapshot: ProtectSnapshot = [None; 64];
        for (slot, state) in snapshot.iter_mut().zip(self.receiver.protect_states()) {
            *slot = Some(state);
        }
        let _ = io.states.push(snapshot);
    }

    /// Applies the changes of one committed table without allocating
    /// ([PROF-36], [ROUTE-53]). RX maps are in place before T and selected
    /// by timestamp ([WIRE-26]); TX layouts switch at T ([WIRE-23]).
    fn commit(&mut self, mut commit: Box<Commit>, io: &mut Io) {
        let at = commit.at;
        let mut retire = |item| io.retire(item);
        self.owners
            .commit(std::mem::take(&mut commit.owner), &mut |table| {
                retire(Garbage::Segment(table));
            });
        for prepared in commit.rx.drain(..) {
            // Full only when removed flows still drain and the new table
            // adds more than the capabilities allow: the flow is lost, the
            // prepared half went back.
            let _ = self
                .receiver
                .install(prepared, &mut |item| retire(Garbage::Retired(item)));
        }
        for id in commit.remove_rx.drain(..) {
            // An unknown flow is already gone.
            let _ = self
                .receiver
                .remove_retiring(id, at, &mut |item| retire(Garbage::Retired(item)));
        }
        for prepared in commit.tx.drain(..) {
            match self.tx.binary_search_by_key(&prepared.id(), TxFlow::id) {
                Ok(index) => {
                    // The IDs match, so the install cannot fail.
                    let _ = self.tx[index]
                        .install(prepared, &mut |item| retire(Garbage::Retired(item)));
                }
                Err(index) if self.tx.len() < self.tx.capacity() => {
                    self.tx.insert(index, prepared.into_flow());
                }
                Err(_) => retire(Garbage::PreparedTx(prepared)),
            }
        }
        for id in commit.remove_tx.drain(..) {
            if let Ok(index) = self.tx.binary_search_by_key(&id, TxFlow::id) {
                // `at` is a multiple of 24: the handle checked it.
                let _ =
                    self.tx[index].remove_retiring(at, &mut |item| retire(Garbage::Retired(item)));
            }
        }
        // The cycle size is that of the committed flows (09 section 4.6), so
        // it changes at T, as the TX layouts do. Receivers disarm a
        // protected group at T (03 AB-30); an earlier change made a main
        // sender's slots missing while they were still armed.
        if commit.cycle != self.cycle {
            self.next_cycle_size = Some((commit.cycle, at));
        }
        if commit.dscp != self.dscp {
            self.dscp_change = Some((commit.dscp, at));
        }
        retire(Garbage::Commit(commit));
    }
}

impl Io {
    /// The media socket of `path`.
    const fn socket(&self, path: Path) -> Option<SocketId> {
        match path {
            Path::A => self.sockets[0],
            Path::B => self.sockets[1],
        }
    }

    /// A protected group cut to the backup by itself (03 AB-27): the cut
    /// goes to the control thread, which sends `ProtectReport` at once. A
    /// full ring drops it; the Status repair then moves the group
    /// ([ROUTE-91]).
    fn cut(&mut self, group: GroupId, at: MediaTime) {
        if self.cuts.push((group, at)).is_ok()
            && let Some(waker) = &self.cut_waker
        {
            waker.wake_by_ref();
        }
    }

    /// Hands an object back to the control thread to be freed there. When
    /// the control thread has stopped taking them and the ring is full, the
    /// object is freed here, the lesser harm, and counted.
    fn retire(&mut self, item: Garbage) {
        if self.garbage.push(item).is_err() {
            self.garbage_overruns += 1;
        }
    }
}

/// The sum of two counter sets: the CPU receiver's and the packet
/// backend's.
const fn add(a: DeviceCounters, b: DeviceCounters) -> DeviceCounters {
    DeviceCounters {
        invalid: a.invalid.wrapping_add(b.invalid),
        unknown_flow: a.unknown_flow.wrapping_add(b.unknown_flow),
        wrong_generation: a.wrong_generation.wrapping_add(b.wrong_generation),
        path_mismatch: a.path_mismatch.wrapping_add(b.path_mismatch),
    }
}

/// A sample from the app: 24-bit, clipped ([WIRE-12]).
fn to_sample(value: i32) -> Sample {
    Sample::new(value.clamp(Sample::MIN.get(), Sample::MAX.get())).unwrap_or(Sample::ZERO)
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tunnel_types::{
        ChannelRef, DeviceId, EndpointDecl, EndpointId, FlowId, FlowRx, Generation, Interface,
        PacketTime, PtpTimestamp, RxMap, SampleRate,
    };

    use super::*;
    use crate::audio::Block;
    use crate::net::Interfaces;
    use crate::net::sim::{HostClock, HostSpec, SimNet};
    use crate::ptp_clock::PtpClockWriter;

    /// Status readers find each counter by its published name.
    #[test]
    fn disposition_counters_follow_the_published_names() {
        for (disposition, name) in [
            (Disposition::Accepted, "accepted"),
            (Disposition::Duplicate, "duplicate"),
            (Disposition::Late, "late"),
            (Disposition::WrongGeneration, "wrong_generation"),
            (Disposition::UnknownFlow, "unknown_flow"),
            (Disposition::Invalid(Invalid::Short), "invalid_short"),
            (Disposition::Invalid(Invalid::Version), "invalid_version"),
            (Disposition::Invalid(Invalid::Type), "invalid_type"),
            (
                Disposition::Invalid(Invalid::Misaligned),
                "invalid_misaligned",
            ),
            (Disposition::Invalid(Invalid::Length), "invalid_length"),
            (Disposition::Invalid(Invalid::Early), "invalid_early"),
        ] {
            assert_eq!(RX_DISPOSITION_NAMES[disposition_index(disposition)], name);
        }
        assert_eq!(
            RX_DISPOSITION_NAMES[DROPPED_INVALID_MAPPING],
            "dropped_invalid_mapping"
        );
    }

    /// Every mapping field, cycle time and rate participates in the cache key.
    #[test]
    fn deadline_cache_reuses_only_the_full_exact_key() {
        const RATE: SampleRate = SampleRate::Hz48000;
        let original = ClockMapping {
            mono: Instant::from_nanos(500),
            ptp_nanos: 1_000_000_000,
            rate_ppt: -500_000_000,
            valid: true,
            steps: 7,
        };
        let c = MediaTime(48_000);
        let variants = [
            ClockMapping {
                mono: Instant::from_nanos(501),
                ..original
            },
            ClockMapping {
                ptp_nanos: 1_000_000_001,
                ..original
            },
            ClockMapping {
                rate_ppt: 500_000_000,
                ..original
            },
            ClockMapping {
                valid: false,
                ..original
            },
            ClockMapping {
                steps: 8,
                ..original
            },
        ];
        for changed in variants {
            let mut cache = CycleDeadlineCache::default();
            for _ in 0..2 {
                assert_eq!(cache.get(&original, c, RATE), original.mono_at(c, RATE));
            }
            assert_eq!(cache.computations, 1);
            for _ in 0..2 {
                assert_eq!(cache.get(&changed, c, RATE), changed.mono_at(c, RATE));
            }
            assert_eq!(cache.computations, 2);
        }
        let mut cache = CycleDeadlineCache::default();
        cache.get(&original, c, RATE);
        let later = MediaTime(c.0 + 1);
        assert_eq!(
            cache.get(&original, later, RATE),
            original.mono_at(later, RATE)
        );
        assert_eq!(cache.computations, 2);
        assert_eq!(
            cache.get(&original, later, SampleRate::Hz96000),
            original.mono_at(later, SampleRate::Hz96000)
        );
        assert_eq!(cache.computations, 3);
    }

    /// None is a cached answer and must still invalidate when the key changes.
    #[test]
    fn deadline_cache_preserves_cached_none() {
        let mapping = ClockMapping::default();
        let c = MediaTime(u64::MAX);
        let mut cache = CycleDeadlineCache::default();
        for _ in 0..2 {
            assert_eq!(cache.get(&mapping, c, SampleRate::Hz48000), None);
        }
        assert_eq!(cache.computations, 1);
        let changed = ClockMapping {
            valid: true,
            ..mapping
        };
        assert_eq!(cache.get(&changed, c, SampleRate::Hz48000), None);
        assert_eq!(cache.computations, 2);
    }

    /// A stable poll reuses the due start and computes only the next deadline.
    #[test]
    fn deadline_cache_reuses_due_start_and_poll_deadline() {
        let (mut driver, mut view, mut recorded, mapping) = buffer_probe_driver();
        assert_eq!(driver.deadline_cache.computations, 2);
        assert_eq!(recorded.pop().unwrap().clock, mapping);
        for now in [125_000, 250_000] {
            let before = driver.deadline_cache.computations;
            let deadline = driver.poll(Instant::from_nanos(now), &mut view).unwrap();
            assert_eq!(driver.deadline_cache.computations, before + 1);
            assert_eq!(deadline, Instant::from_nanos(now + 125_000));
            assert_eq!(recorded.pop().unwrap().clock, mapping);
            assert!(recorded.pop().is_err());
        }
    }

    #[derive(Debug)]
    struct RecordedClock {
        time: MediaTime,
        frames: usize,
        clock: ClockMapping,
        live: ClockMapping,
    }

    struct ClockProbe {
        writer: PtpClockWriter,
        changes: Consumer<(Instant, bool)>,
        blocks: Producer<RecordedClock>,
    }

    impl AudioApp for ClockProbe {
        fn process(&mut self, block: &mut Block<'_>) {
            if let Ok((now, valid)) = self.changes.pop() {
                self.writer.step(now, 1_000_000_000);
                self.writer.set_valid(valid);
            }
            self.blocks
                .push(RecordedClock {
                    time: block.time(),
                    frames: block.frames(),
                    clock: block.clock.expect("the media cycle supplies its mapping"),
                    live: self.writer.reader().mapping(),
                })
                .unwrap();
        }
    }

    /// A clock step during the first catch-up callback must not relabel
    /// that callback or the later callbacks of the old batch. Validity
    /// also comes from the batch snapshot; the next batch uses live time.
    #[test]
    fn catch_up_blocks_keep_the_cycle_clock_mapping() {
        const RATE: SampleRate = SampleRate::Hz48000;
        const FRAMES: usize = 12;

        for new_valid in [true, false] {
            let net = SimNet::new(3);
            let host = net.add_host(HostSpec {
                name: String::from("clock provenance"),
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
            let mut writer = PtpClockWriter::new();
            writer.set_time(Instant::ZERO, PtpTimestamp::new(1, 0).unwrap());
            writer.set_valid(true);
            let clock = writer.reader();
            let old = clock.mapping();
            let first = old.media(Instant::ZERO, RATE).unwrap();
            let (mut changes, change_reader) = RingBuffer::new(1);
            let (blocks, mut recorded) = RingBuffer::new(MAX_CATCH_UP + 1);
            let (mut driver, mut handle) = MediaDriver::new(
                &mut view,
                Waker::noop().clone(),
                MediaConfig {
                    port: 0,
                    endpoints: vec![EndpointDecl {
                        id: EndpointId([1; 16]),
                        kind: EndpointKind::Sink,
                        channel_count: 1,
                        label: String::from("sink"),
                        channel_labels: None,
                    }],
                    max_tx_flows: 0,
                    max_rx_flows: 0,
                    cut_waker: None,
                },
                clock.clone(),
                Box::new(ClockProbe {
                    writer,
                    changes: change_reader,
                    blocks,
                }),
            )
            .unwrap();
            handle.start(RATE).unwrap();
            driver.poll(Instant::ZERO, &mut view);
            assert_eq!(recorded.pop().unwrap().clock, old);
            assert!(recorded.pop().is_err());

            // Eight missed 12-frame cycles. The first callback steps the
            // live writer; all callbacks still use run_cycles' old map.
            let now = Instant::from_nanos(2_000_000);
            changes.push((now, new_valid)).unwrap();
            driver.run_cycles(now, &mut view);
            let new = clock.mapping();
            assert_eq!(new.steps, old.steps + 1);
            assert_eq!(new.valid, new_valid);
            for cycle in 1..=8 {
                let block = recorded.pop().expect("each missed cycle ran");
                assert_eq!(block.time, MediaTime(first.0 + cycle * 12));
                assert_eq!(block.frames, FRAMES);
                assert_eq!(block.clock, old);
                assert_eq!(block.live, new);
            }
            assert!(recorded.pop().is_err());

            driver.run_cycles(now, &mut view);
            let block = recorded.pop().expect("the new timeline starts a cycle");
            assert_eq!(block.time, new.media(now, RATE).unwrap());
            assert_eq!(block.clock, new);
            assert_eq!(block.live, new);
            assert!(recorded.pop().is_err());
        }
    }

    #[derive(Debug)]
    struct RecordedRx {
        time: MediaTime,
        clock: ClockMapping,
        samples: [[i32; 12]; 3],
    }

    struct BufferProbe(Producer<RecordedRx>);

    impl AudioApp for BufferProbe {
        fn process(&mut self, block: &mut Block<'_>) {
            assert_eq!(block.frames(), 12);
            let mut samples = [[0; 12]; 3];
            for (channel, out) in (0..3).zip(&mut samples) {
                out.copy_from_slice(block.sink(0, channel).unwrap());
            }
            self.0
                .push(RecordedRx {
                    time: block.time(),
                    clock: block.clock.unwrap(),
                    samples,
                })
                .unwrap();
        }
    }

    fn buffer_probe_driver() -> (
        MediaDriver,
        crate::net::sim::SimHost,
        Consumer<RecordedRx>,
        ClockMapping,
    ) {
        const RATE: SampleRate = SampleRate::Hz96000;
        const SINK: EndpointId = EndpointId([7; 16]);
        let net = SimNet::new(3);
        let host = net.add_host(HostSpec {
            name: String::from("block RX"),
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
        let mut writer = PtpClockWriter::new();
        writer.set_time(Instant::ZERO, PtpTimestamp::new(1, 0).unwrap());
        writer.set_valid(true);
        let mapping = writer.mapping();
        let (blocks, recorded) = RingBuffer::new(16);
        let (mut driver, mut handle) = MediaDriver::new(
            &mut view,
            Waker::noop().clone(),
            MediaConfig {
                port: 0,
                endpoints: vec![EndpointDecl {
                    id: SINK,
                    kind: EndpointKind::Sink,
                    channel_count: 3,
                    label: String::from("sink"),
                    channel_labels: None,
                }],
                max_tx_flows: 0,
                max_rx_flows: 1,
                cut_waker: None,
            },
            writer.reader(),
            Box::new(BufferProbe(blocks)),
        )
        .unwrap();
        handle.start(RATE).unwrap();
        driver.poll(Instant::ZERO, &mut view);

        (driver, view, recorded, mapping)
    }

    fn feed_buffer_flow(
        receiver: &mut tunnel_media::Receiver,
        flow: FlowId,
        from: u64,
        to: u64,
        change: u64,
    ) {
        for time in (from..to).step_by(3) {
            let header = tunnel_media::MediaHeader {
                path: Path::A,
                generation: Generation(u16::from(time >= change)),
                flow,
                timestamp: MediaTime(time),
            };
            let mut bytes = header.encode().to_vec();
            let mut payload = [0; 18];
            tunnel_media::pack_test_pattern(PacketTime::N3, &[0, 1], MediaTime(time), &mut payload)
                .unwrap();
            bytes.extend_from_slice(&payload);
            assert_eq!(
                receiver.receive(
                    &bytes,
                    &Arrival {
                        time: MediaTime(time).instant(SampleRate::Hz96000).unwrap(),
                        interface: Path::A,
                        dscp: None,
                    }
                ),
                tunnel_media::Disposition::Accepted
            );
        }
    }

    /// Runs the production cycle and catch-up loop. The map changes four
    /// frames into a cycle, and sinks outside each map must remain cleared.
    #[test]
    fn block_buffers_and_clock_follow_a_map_boundary_during_catch_up() {
        const RATE: SampleRate = SampleRate::Hz96000;
        const SINK: EndpointId = EndpointId([7; 16]);
        let (mut driver, mut view, mut recorded, mapping) = buffer_probe_driver();
        let first = mapping.media(Instant::ZERO, RATE).unwrap().0;
        assert_eq!(recorded.pop().unwrap().samples, [[0; 12]; 3]);

        let channel = |channel| ChannelRef {
            endpoint: SINK,
            channel,
        };
        let mut flow = FlowRx {
            id: FlowId::new(1).unwrap(),
            generation: Generation(0),
            packet_time: PacketTime::N3,
            channel_count: 2,
            map: vec![
                RxMap {
                    position: 0,
                    sink: channel(0),
                },
                RxMap {
                    position: 1,
                    sink: channel(1),
                },
            ],
            declared_latency: 16,
            sender: DeviceId([2; 8]),
            group_a: None,
            group_b: None,
            protect: None,
        };
        let t = first + 24;
        let media = driver.media.as_deref_mut().unwrap();
        media
            .receiver
            .install(
                tunnel_media::PreparedRx::new(&flow, MediaTime(0), 240).unwrap(),
                &mut drop,
            )
            .unwrap();
        flow.generation = Generation(1);
        flow.map = [(1, 0), (0, 2)]
            .map(|(position, sink)| RxMap {
                position,
                sink: channel(sink),
            })
            .to_vec();
        media
            .receiver
            .install(
                tunnel_media::PreparedRx::new(&flow, MediaTime(t), 240).unwrap(),
                &mut drop,
            )
            .unwrap();
        feed_buffer_flow(&mut media.receiver, flow.id, first - 6, first + 96, t);
        driver.run_cycles(Instant::from_nanos(1_000_000), &mut view);
        let mut frames = 0;
        for cycle in 1..=8 {
            let block = recorded.pop().expect("each catch-up cycle ran");
            assert_eq!(block.time, MediaTime(first + cycle * 12));
            assert_eq!(block.clock, mapping);
            for offset in 0..12 {
                let time = block.time.0 + offset as u64 - 16;
                let expected = if time < t {
                    [
                        tunnel_media::test_pattern(0, MediaTime(time)).get(),
                        tunnel_media::test_pattern(1, MediaTime(time)).get(),
                        0,
                    ]
                } else {
                    [
                        tunnel_media::test_pattern(1, MediaTime(time)).get(),
                        0,
                        tunnel_media::test_pattern(0, MediaTime(time)).get(),
                    ]
                };
                assert_eq!(block.samples.map(|samples| samples[offset]), expected);
                frames += 1;
            }
        }
        assert_eq!(frames, 96);
        assert!(recorded.pop().is_err());

        // Even a direct, impossible cycle clears old buffers and keeps the
        // original mapping without overflowing its presentation or next time.
        for index in 0..3 {
            driver.audio.buffers.sink_mut(index).unwrap().fill(123);
        }
        let c = MediaTime(u64::MAX - 2);
        driver.media.as_deref_mut().unwrap().cycle(
            c,
            (Instant::ZERO, mapping.mono_at(c, RATE)),
            &mapping,
            &mut view,
            &mut driver.audio,
            &mut driver.io,
        );
        let overflow = recorded.pop().unwrap();
        assert_eq!(overflow.time, c);
        assert_eq!(overflow.clock, mapping);
        assert_eq!(overflow.samples, [[0; 12]; 3]);
        assert_eq!(driver.media.as_deref().unwrap().next, None);
    }
}
