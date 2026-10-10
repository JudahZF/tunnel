//! The media driver: the host cycle on the network thread.

pub(crate) mod handoff;

use std::fmt;
use std::num::NonZeroU8;
use std::task::Waker;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use tunnel_media::{Arrival, InternalTime, Sample, TxFlow};
use tunnel_types::constants::DSCP_MEDIA_DEFAULT;
use tunnel_types::{EndpointKind, Instant, MediaTime, Path};

use self::handoff::{Capacity, Command, Commit, Garbage, Media, REPORTS};
use super::handle::MediaHandle;
use super::types::{MediaConfig, MediaStats};
use crate::audio::{AudioApp, AudioBuffers, AudioLayout};
use crate::driver::{Driver, Period};
use crate::net::{BindAt, BindSpec, MAX_DATAGRAM, Memberships, Net, NetError, SocketId};
use crate::ptp_clock::{ClockMapping, PtpClock};

/// The most cycles that one poll runs to catch up after a late start.
/// Further behind, the cycle grid starts again at the current time.
const MAX_CATCH_UP: usize = 64;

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
/// `wake: false`.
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
pub struct MediaDriver {
    clock: PtpClock,
    audio: Audio,
    io: Io,
    commands: Consumer<Command>,
    /// The media state; `None` before the first start.
    media: Option<Box<Media>>,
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
        let MediaConfig {
            port,
            endpoints,
            max_tx_flows,
            max_rx_flows,
        } = config;
        let interfaces = net.interfaces();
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
                let socket = net.bind(&BindSpec {
                    at: BindAt::Path(path),
                    port,
                    dscp: DSCP_MEDIA_DEFAULT,
                    multicast_ttl: NonZeroU8::MIN,
                    dont_fragment: true,
                    wake: false,
                    precise: true,
                })?;
                *groups = Some(net.memberships(socket, capacity.groups())?);
                *slot = Some(socket);
            }
        }
        let (commands, command_reader) = RingBuffer::new(handoff::COMMANDS);
        let (garbage, garbage_reader) = RingBuffer::new(capacity.garbage());
        let (reports, report_reader) = RingBuffer::new(REPORTS);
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
            },
            commands: command_reader,
            media: None,
        };
        let handle = MediaHandle::new(
            commands,
            garbage_reader,
            report_reader,
            empty_writer,
            waker,
            capacity,
            memberships,
        );
        Ok((driver, handle))
    }

    /// Runs every cycle that is due at `now` ([PROF-38]).
    fn run_cycles(&mut self, now: Instant, net: &mut dyn Net) {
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
            if mapping
                .mono_at(c, media.rate)
                .is_none_or(|start| start > now)
            {
                media.next = Some(c);
                return;
            }
            media.cycle(c, now, &mapping, net, &mut self.audio, &mut self.io);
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
                        self.io.retire(Garbage::Media(old));
                    }
                }
                Command::Commit(commit) => match self.media.as_deref_mut() {
                    Some(media) => media.commit(commit, &mut self.io),
                    None => self.io.retire(Garbage::Commit(commit)),
                },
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
        let media = self.media.as_deref_mut()?;
        let mapping = self.clock.mapping();
        let cycle_start = media.next.or_else(|| media.grid_start(&mapping, now));
        media.next = cycle_start;
        Some(
            cycle_start
                .and_then(|c| mapping.mono_at(c, media.rate))
                .unwrap_or_else(|| now.saturating_add(RETRY)),
        )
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

    /// One host cycle that starts at media time `c` ([PROF-38]). Allocates
    /// nothing, takes no lock and does not block ([PROF-36]).
    fn cycle(
        &mut self,
        c: MediaTime,
        now: Instant,
        mapping: &ClockMapping,
        net: &mut dyn Net,
        audio: &mut Audio,
        io: &mut Io,
    ) {
        if let Some(size) = self
            .next_cycle_size
            .filter(|size| c.is_packet_aligned(*size))
        {
            self.cycle = size;
            self.next_cycle_size = None;
            self.receiver
                .set_internal_time(InternalTime::Host { cycle: size });
        }
        let frames = self.cycle.samples();
        let valid = mapping.valid;
        // Step 6, measured at the start: actual start time − c / rate.
        let start = mapping.mono_at(c, self.rate);
        if let Some(start) = start {
            self.max_lateness = self.max_lateness.max(now.saturating_since(start));
        }

        // Step 2: every datagram that arrived by the cycle start, then lost
        // decisions up to it. The deadline is the start of the cycle that
        // hands off the packet's first sample ([PROF-15]), so a datagram
        // that came later is late here or due in a later cycle.
        let until = start.filter(|_| valid).unwrap_or(Instant::MAX);
        io.receive(net, mapping, valid, until, &mut self.receiver);
        if let Ok(start) = c.instant(self.rate) {
            self.receiver
                .advance_retiring(start, &mut |item| io.retire(Garbage::Retired(item)));
        }

        // Step 3: presentation times c to c + B − 1; zero where nothing is
        // presented ([TIME-48]) and while time is not valid ([TIME-37]).
        let Audio {
            app,
            layout,
            buffers,
        } = audio;
        buffers.clear();
        if valid {
            // Overflow leaves the cleared buffers at zero, with no callbacks.
            let _ = self
                .receiver
                .present_block(c, self.cycle, |sink, offset, block| {
                    if let Some(samples) = layout
                        .index(sink, EndpointKind::Sink)
                        .and_then(|index| buffers.sink_mut(index))
                    {
                        for (sample, target) in block.zip(samples[offset..].iter_mut()) {
                            *target = sample.get();
                        }
                    }
                });
        }

        // Step 4: the app takes the sinks and gives the sources, with
        // media timestamps c to c + B − 1 ([TIME-38]).
        let mut block = buffers.block(layout, c, usize::from(frames));
        block.clock = Some(*mapping);
        app.process(&mut block);

        // Step 5: every packet whose samples are now complete
        // ([TIME-39], [PROF-16]).
        if valid {
            for flow in &mut self.tx {
                flow.send(
                    c,
                    u32::from(frames),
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

        let Some(end) = c.checked_add(u64::from(frames)) else {
            self.next = None;
            return;
        };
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
        let rate = u64::from(self.rate.hz());
        if c.0 / rate == end.0 / rate {
            return;
        }
        let Ok(mut stats) = io.empties.pop() else {
            return;
        };
        stats.rx.clear();
        for flow in self.receiver.flows_mut() {
            if stats.rx.len() == stats.rx.capacity() {
                break;
            }
            stats.rx.push(flow.report());
        }
        stats.counters = self.receiver.counters();
        stats.cycle = Some(self.cycle);
        stats.max_lateness = std::mem::take(&mut self.max_lateness);
        stats.send_errors = io.send_errors;
        stats.garbage_overruns = io.garbage_overruns;
        // The ring has room for every buffer.
        let _ = io.reports.push(stats);
    }

    /// Applies the changes of one committed table without allocating
    /// ([PROF-36], [ROUTE-53]). RX maps are in place before T and selected
    /// by timestamp ([WIRE-26]); TX layouts switch at T ([WIRE-23]).
    fn commit(&mut self, mut commit: Box<Commit>, io: &mut Io) {
        let at = commit.at;
        let mut retire = |item| io.retire(item);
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
        if commit.cycle != self.cycle {
            self.next_cycle_size = Some(commit.cycle);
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

    /// Step 2 of [PROF-38]: every datagram that arrived by `until` goes to
    /// the receiver with its arrival time on the PTP clock ([TIME-42]).
    /// While time is not valid they are dropped ([TIME-37]).
    fn receive(
        &mut self,
        net: &mut dyn Net,
        mapping: &ClockMapping,
        valid: bool,
        until: Instant,
        receiver: &mut tunnel_media::Receiver,
    ) {
        for (socket, path) in self.sockets.into_iter().zip([Path::A, Path::B]) {
            let Some(socket) = socket else {
                continue;
            };
            while let Ok(Some(received)) = net.recv_until(socket, &mut self.packet, until) {
                let Some(time) = mapping.ptp(received.at).filter(|_| valid) else {
                    continue;
                };
                let arrival = Arrival {
                    time,
                    interface: received.path.unwrap_or(path),
                    dscp: received.dscp,
                };
                receiver.receive(&self.packet[..received.len], &arrival);
            }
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
            Instant::ZERO,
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
