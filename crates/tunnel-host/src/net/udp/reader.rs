//! The reader thread of one OS socket. It hands each datagram over through
//! a lock-free ring ([PROF-13], [PROF-34], [PROF-36]), in one of two ways:
//!
//! - Blocking: it blocks in `recv` and takes the software receive timestamp
//!   at once, with the PTP mapping current at it when asked.
//! - Stamped (a `precise` reader that wakes per datagram and has no batch,
//!   which is the PTP event socket; Linux): as blocking, but it waits with
//!   `poll`, reads with `recvmmsg` and takes the kernel's receive stamp.
//! - Batched ([`BatchSpec`], Linux): it wakes on an absolute grid, drains
//!   the socket with `recvmmsg` without waiting, converts the kernel's
//!   `CLOCK_REALTIME` stamps to the host clock (never later than the read
//!   that took them), and publishes a [`DrainWatermark`]. The clock reads cost a system call on the board,
//!   so it reads the clocks a few times per drain, not per datagram.
//!
//! Each slot of the ring ([`tunnel_os::ring`]) has a window of
//! [`MAX_DATAGRAM`] bytes. The `recvmmsg` readers receive straight into the
//! windows of the free slots, and the consumer reads each datagram where it
//! lies: no copy on either side.

use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::task::Waker;
use std::thread;
use std::time::Duration;

use tunnel_os::ring::{self, Consumer, Producer};
use tunnel_types::Instant;

use crate::clock::Clock;
use crate::driver::Period;
use crate::net::{BatchSpec, DrainWatermark, MAX_DATAGRAM, ReaderStats, capture};
use crate::ptp_clock::{ClockMapping, PtpClock};
use crate::runtime::priority;
use crate::runtime::thread::{
    DiagnosticThreadRole, apply_zybo_diagnostic_thread_policy, diagnostic_startup,
};

/// How long a blocked `recv` waits before the thread looks at its stop flag.
const READ_TIMEOUT: Duration = Duration::from_millis(200);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

fn diagnostic_role(precise: bool, port: u16) -> DiagnosticThreadRole {
    // This private board profile uses Ports::default for both PTP sockets.
    if matches!(port, 319 | 320) {
        DiagnosticThreadRole::PtpReader
    } else if precise {
        DiagnosticThreadRole::PreciseReader
    } else if matches!(port, 5141 | 5142) {
        DiagnosticThreadRole::Control
    } else {
        DiagnosticThreadRole::Ordinary
    }
}

/// The largest change of `CLOCK_REALTIME` − host clock around a drain that
/// is not a jump. A slew moves it by at most 0.5 µs per ms; a step moves it
/// by much more. After a jump the drain's kernel stamps are not converted.
#[cfg(target_os = "linux")]
const REALTIME_JUMP: i128 = 20_000;

/// The widest bracket of two host clock reads around a `CLOCK_REALTIME`
/// read that gives an offset sample. Two clock reads take about 2 µs on
/// the board (each one is a system call); an interrupt between the reads
/// widens the bracket and would move the sample by its length. A sample is
/// within half the bracket of the true offset, so two samples of a steady
/// offset never differ by a [`REALTIME_JUMP`].
#[cfg(target_os = "linux")]
const OFFSET_BRACKET: u64 = 10_000;
#[cfg(target_os = "linux")]
const _: () = assert!((OFFSET_BRACKET as i128) < REALTIME_JUMP);

/// Brackets tried per offset sample.
#[cfg(target_os = "linux")]
const OFFSET_TRIES: usize = 3;

/// Counters of the readers of one socket and its group sockets.
#[derive(Debug, Default)]
pub(super) struct Counters {
    drains: AtomicU64,
    missed_ticks: AtomicU64,
    ring_full: AtomicU64,
    stamp_fallback: AtomicU64,
    stale_steps: AtomicU64,
    too_long: AtomicU64,
    recv_errors: AtomicU64,
    wide_offsets: AtomicU64,
    clamped: AtomicU64,
    // Peaks since the last read ([`ReaderStats`]).
    max_drain_ns: AtomicU64,
    max_wake_late_ns: AtomicU64,
    max_clamp_ns: AtomicU64,
    max_stamp_gap_ns: AtomicU64,
    last_missed_tick_ns: AtomicU64,
    receive_buffer: AtomicUsize,
}

/// The counters of every reader of the process. They outlive the sockets,
/// so a diagnostic window never sees them go back.
static TOTALS: Counters = Counters {
    drains: AtomicU64::new(0),
    missed_ticks: AtomicU64::new(0),
    ring_full: AtomicU64::new(0),
    stamp_fallback: AtomicU64::new(0),
    stale_steps: AtomicU64::new(0),
    too_long: AtomicU64::new(0),
    recv_errors: AtomicU64::new(0),
    wide_offsets: AtomicU64::new(0),
    clamped: AtomicU64::new(0),
    max_drain_ns: AtomicU64::new(0),
    max_wake_late_ns: AtomicU64::new(0),
    max_clamp_ns: AtomicU64::new(0),
    max_stamp_gap_ns: AtomicU64::new(0),
    last_missed_tick_ns: AtomicU64::new(0),
    receive_buffer: AtomicUsize::new(0),
};

/// The reader counters of the whole process, cumulative since it started
/// ([`ReaderStats`]); `receive_buffer` is that of the last media socket
/// bound. It takes the `max_*` peaks: they cover the time since the
/// previous call. Each counter is atomic; the set is not one snapshot.
pub fn reader_diagnostics() -> ReaderStats {
    TOTALS.snapshot()
}

impl Counters {
    /// Adds `by` to one counter of the socket and to the process total.
    fn add(&self, counter: fn(&Self) -> &AtomicU64, by: u64) {
        if by > 0 {
            counter(self).fetch_add(by, Ordering::Relaxed);
            counter(&TOTALS).fetch_add(by, Ordering::Relaxed);
        }
    }

    /// Raises one peak of the socket and of the process total to `value`.
    /// A clean run rarely moves a peak, so a load comes first: it is
    /// cheaper than the read-modify-write on the board.
    fn raise(&self, peak: fn(&Self) -> &AtomicU64, value: u64) {
        for counters in [self, &TOTALS] {
            let peak = peak(counters);
            if value > peak.load(Ordering::Relaxed) {
                peak.fetch_max(value, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn set_receive_buffer(&self, size: usize) {
        self.receive_buffer.store(size, Ordering::Relaxed);
        TOTALS.receive_buffer.store(size, Ordering::Relaxed);
    }

    /// Reads the counters and takes the `max_*` peaks: each one covers the
    /// time since the previous read and starts again at 0.
    pub(super) fn snapshot(&self) -> ReaderStats {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let take = |peak: &AtomicU64| peak.swap(0, Ordering::Relaxed);
        ReaderStats {
            drains: read(&self.drains),
            missed_ticks: read(&self.missed_ticks),
            ring_full: read(&self.ring_full),
            stamp_fallback: read(&self.stamp_fallback),
            stale_steps: read(&self.stale_steps),
            too_long: read(&self.too_long),
            recv_errors: read(&self.recv_errors),
            wide_offsets: read(&self.wide_offsets),
            clamped: read(&self.clamped),
            max_drain_ns: take(&self.max_drain_ns),
            max_wake_late_ns: take(&self.max_wake_late_ns),
            max_clamp_ns: take(&self.max_clamp_ns),
            max_stamp_gap_ns: take(&self.max_stamp_gap_ns),
            last_missed_tick_ns: read(&self.last_missed_tick_ns),
            receive_buffer: self.receive_buffer.load(Ordering::Relaxed),
        }
    }
}

/// How a [`Reader`] reads.
#[derive(Debug)]
pub(super) struct Options {
    /// Ring slots.
    pub(super) slots: usize,
    /// The clock whose mapping is captured with each timestamp.
    pub(super) ptp: Option<PtpClock>,
    /// Woken per datagram (blocking) or per drain (batched).
    pub(super) waker: Option<Waker>,
    /// Run at raised priority.
    pub(super) precise: bool,
    /// Drain in batches on this grid (Linux only; ignored elsewhere).
    pub(super) batch: Option<BatchSpec>,
    /// The counters of the socket.
    pub(super) counters: Arc<Counters>,
}

/// Errors in a row after which the reader rests for [`READ_TIMEOUT`]: only
/// a broken socket fails this often, and the rest keeps it from spinning.
const ERRORS_BEFORE_REST: u32 = 64;

/// The Winsock error of a datagram longer than the receive buffer.
#[cfg(windows)]
const WSAEMSGSIZE: i32 = 10_040;

/// One received datagram in a ring slot; the ring keeps its length and
/// bytes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Slot {
    pub(super) from: SocketAddrV4,
    /// The software receive timestamp on the host's monotonic clock.
    pub(super) at: Instant,
    /// The PTP mapping captured with `at` (`Received::mapping`).
    pub(super) mapping: Option<ClockMapping>,
}

/// The reader thread's end of the ring of a [`Reader`]. The ring
/// allocates only when it is made.
#[derive(Debug)]
pub(super) struct Queue {
    ring: Producer<Slot>,
}

impl Queue {
    /// A ring for `slots` datagrams of up to [`MAX_DATAGRAM`] bytes, and
    /// its consumer end.
    pub(super) fn new(slots: usize) -> (Self, Consumer<Slot>) {
        let (ring, consumer) = ring::datagram_ring(slots, MAX_DATAGRAM);
        (Self { ring }, consumer)
    }

    /// Queues one datagram, copying `data`. False when the ring is full:
    /// the datagram is dropped, as a full socket buffer drops it.
    pub(super) fn push(
        &mut self,
        from: SocketAddrV4,
        at: Instant,
        mapping: Option<ClockMapping>,
        data: &[u8],
    ) -> bool {
        self.ring.push(data, Slot { from, at, mapping })
    }

    /// Takes up to [`tunnel_os::batch::BATCH`] queued datagrams of
    /// `socket`, each straight into the window of a free slot; then
    /// [`Self::keep`] queues them. Datagrams beyond the free slots are
    /// taken too, with their bytes discarded: [`Self::had_room`] is false
    /// for them.
    #[cfg(target_os = "linux")]
    fn receive(
        &mut self,
        socket: &UdpSocket,
        messages: &mut [tunnel_os::batch::Message; tunnel_os::batch::BATCH],
    ) -> io::Result<usize> {
        let discard = std::iter::repeat_with(|| -> &mut [u8] { &mut [] });
        tunnel_os::batch::recv_batch(socket, self.ring.windows().chain(discard), messages)
    }

    /// Whether datagram `index` of the last [`Self::receive`] got a window.
    #[cfg(target_os = "linux")]
    fn had_room(&self, index: usize) -> bool {
        index < self.ring.lent()
    }

    /// Queues datagram `index` of the last [`Self::receive`], its `len`
    /// bytes in place. Indices go up; one that is skipped is dropped.
    #[cfg(target_os = "linux")]
    fn keep(&mut self, index: usize, len: usize, slot: Slot) -> bool {
        self.ring.queue(index, len, slot)
    }

    /// The ring's slots.
    #[cfg(target_os = "linux")]
    fn capacity(&self) -> usize {
        self.ring.capacity()
    }
}

/// What [`Reader::pop_into`] copied: length, source, timestamp, mapping.
pub(super) type Popped = (usize, SocketAddrV4, Instant, Option<ClockMapping>);

/// An OS socket and the detached thread that reads it. Dropping it requests
/// a stop; a blocked receive uses the read timeout to observe that request,
/// a batched reader its next grid tick.
#[derive(Debug)]
pub(super) struct Reader {
    pub(super) socket: Arc<UdpSocket>,
    ring: Consumer<Slot>,
    stop: Arc<AtomicBool>,
    /// The watermark of a batched reader.
    pub(super) drained: Option<DrainWatermark>,
}

impl Reader {
    /// Starts the reader thread of `socket` as `options` say. A blocking
    /// reader wakes the waker at each arrival, a batched one after each
    /// drain. A `precise` reader runs at raised priority, below the network
    /// thread, so its timestamps follow the arrival closely ([PROF-13],
    /// [PROF-34]). With `ptp`, each timestamp comes with the PTP mapping
    /// current at it.
    pub(super) fn spawn(
        socket: UdpSocket,
        clock: Arc<dyn Clock>,
        options: Options,
    ) -> io::Result<Self> {
        let Options {
            slots,
            ptp,
            waker,
            precise,
            batch,
            counters,
        } = options;
        #[cfg(target_os = "linux")]
        let batch = match batch {
            Some(spec) => {
                tunnel_os::batch::enable_timestamps(&socket)?;
                Some((spec, DrainWatermark::default()))
            }
            None => None,
        };
        #[cfg(not(target_os = "linux"))]
        let batch: Option<(BatchSpec, DrainWatermark)> = batch.and(None);
        // A precise reader that wakes per datagram reads PTP event
        // messages: it takes the kernel's software receive stamp
        // ([PROF-13]). Without the option it reads the clock after `recv`.
        #[cfg(target_os = "linux")]
        let stamped = precise
            && waker.is_some()
            && batch.is_none()
            && tunnel_os::batch::enable_timestamps(&socket).is_ok();
        #[cfg(not(target_os = "linux"))]
        let stamped = false;
        let drained = batch.as_ref().map(|(_, drained)| drained.clone());
        socket.set_read_timeout(Some(READ_TIMEOUT))?;
        let socket = Arc::new(socket);
        let (queue, ring) = Queue::new(slots);
        let stop = Arc::new(AtomicBool::new(false));
        let port = socket.local_addr()?.port();
        let name = format!("tunnel-rx-{port}");
        let (started, startup) = if tunnel_os::zybo_diagnostic_thread_policy_enabled() {
            let (sender, receiver) = mpsc::sync_channel(0);
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let reader = Read {
            socket: Arc::clone(&socket),
            queue,
            stop: Arc::clone(&stop),
            clock,
            ptp,
            waker,
            precise,
            port,
            started,
            batch,
            stamped,
            counters,
        };
        let thread = thread::Builder::new()
            .name(name)
            .spawn(move || reader.run())?;
        if let Some(startup) = startup {
            let result = startup
                .recv_timeout(STARTUP_TIMEOUT)
                .unwrap_or_else(|error| {
                    let kind = match error {
                        mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                        mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
                    };
                    Err(io::Error::new(
                        kind,
                        format!("tunnel-rx-{port}: diagnostic policy startup: {error}"),
                    ))
                });
            drop(startup);
            if let Err(error) = result {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                return Err(error);
            }
        }
        // Successful readers keep their existing detached stop/timeout lifecycle.
        Ok(Self {
            socket,
            ring,
            stop,
            drained,
        })
    }

    /// Copies the next queued datagram into `buf`, then releases its slot.
    /// Returns its copied length, source, timestamp and captured mapping.
    /// Never blocks and makes no system call.
    pub(super) fn pop_into(&mut self, buf: &mut [u8]) -> Option<Popped> {
        self.ring.pop_with(|slot, bytes| {
            let len = bytes.len().min(buf.len());
            buf[..len].copy_from_slice(&bytes[..len]);
            (len, slot.from, slot.at, slot.mapping)
        })
    }

    /// Lends the next queued datagram to `take` where it lies in the ring,
    /// cut to `buf`'s length as [`Self::pop_into`] would copy it, then
    /// releases its slot. False when none is queued. Never blocks and
    /// makes no system call.
    pub(super) fn pop_with(&mut self, buf: &mut [u8], take: impl FnOnce(Popped, &[u8])) -> bool {
        self.ring
            .pop_with(|slot, bytes| {
                let len = bytes.len().min(buf.len());
                take((len, slot.from, slot.at, slot.mapping), &bytes[..len]);
            })
            .is_some()
    }

    /// The receive timestamp of the next queued datagram.
    pub(super) fn next_arrival(&self) -> Option<Instant> {
        self.ring.peek().map(|slot| slot.at)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// The reader thread's side.
struct Read {
    socket: Arc<UdpSocket>,
    queue: Queue,
    stop: Arc<AtomicBool>,
    clock: Arc<dyn Clock>,
    ptp: Option<PtpClock>,
    waker: Option<Waker>,
    precise: bool,
    port: u16,
    started: Option<mpsc::SyncSender<io::Result<()>>>,
    batch: Option<(BatchSpec, DrainWatermark)>,
    /// Kernel receive stamps on a per-datagram reader.
    stamped: bool,
    counters: Arc<Counters>,
}

impl Read {
    fn run(mut self) {
        let diagnostic = self.started.is_some();
        if let Some(started) = self.started.take()
            && !diagnostic_startup(
                diagnostic_role(self.precise, self.port),
                &started,
                apply_zybo_diagnostic_thread_policy,
            )
        {
            return;
        }
        // A reader with raised priority takes its timestamps sooner after
        // the arrival. A refusal changes nothing else.
        let _promotion = (self.precise && !diagnostic)
            .then(|| {
                priority::promote(
                    priority::READER,
                    Period {
                        frames: 0,
                        rate: 48_000,
                    },
                )
                .ok()
            })
            .flatten();
        let batch = self.batch.take();
        #[cfg(target_os = "linux")]
        if let Some((spec, drained)) = batch {
            self.run_batched(spec, &drained);
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = batch;
        #[cfg(target_os = "linux")]
        if self.stamped {
            self.run_stamped();
            return;
        }
        self.run_blocking();
    }

    /// The per-datagram loop with kernel receive stamps: wait until
    /// readable, take what is queued, convert each stamp to the host clock
    /// and hand it over at once. A datagram without a kernel stamp, or
    /// read when no narrow clock offset could be read, keeps the late
    /// clock read after the receive: for PTP a late t2 only lengthens the
    /// measured delay, which the servo's minimum filters reject.
    #[cfg(target_os = "linux")]
    fn run_stamped(mut self) {
        use tunnel_os::batch::{BATCH, Message, wait_readable};
        let mut messages = [Message::default(); BATCH];
        let mut errors = 0;
        while !self.stop.load(Ordering::Acquire) {
            match wait_readable(&*self.socket, READ_TIMEOUT) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    self.counters.add(|c| &c.recv_errors, 1);
                    thread::sleep(READ_TIMEOUT);
                    continue;
                }
            }
            let taken = match self.queue.receive(&self.socket, &mut messages) {
                Ok(taken) => taken,
                Err(error) if is_per_datagram(&error) || is_transient(&error) => continue,
                Err(_) => {
                    self.counters.add(|c| &c.recv_errors, 1);
                    errors += 1;
                    if errors >= ERRORS_BEFORE_REST {
                        errors = 0;
                        thread::sleep(READ_TIMEOUT);
                    }
                    continue;
                }
            };
            errors = 0;
            let (now, mapping) = capture(&*self.clock, self.ptp.as_ref());
            let offset = realtime_offset(&*self.clock, self.clock.now(), realtime_nanos);
            if offset.is_none() {
                self.counters.add(|c| &c.wide_offsets, 1);
            }
            for (index, message) in messages[..taken].iter().enumerate() {
                if !self.queue.had_room(index) {
                    self.counters.add(|c| &c.ring_full, 1);
                    continue;
                }
                if message.truncated {
                    self.counters.add(|c| &c.too_long, 1);
                    continue;
                }
                let Some(from) = message.from else {
                    continue;
                };
                let at = message.stamp.zip(offset).map_or_else(
                    || {
                        self.counters.add(|c| &c.stamp_fallback, 1);
                        now
                    },
                    |(stamp, offset)| host_time(stamp, offset).min(now),
                );
                if !self
                    .queue
                    .keep(index, message.len, Slot { from, at, mapping })
                {
                    self.counters.add(|c| &c.ring_full, 1);
                } else if let Some(waker) = &self.waker {
                    waker.wake_by_ref();
                }
            }
        }
    }

    fn run_blocking(mut self) {
        let mut data = [0; MAX_DATAGRAM];
        let mut errors = 0;
        while !self.stop.load(Ordering::Acquire) {
            let (len, from) = match self.socket.recv_from(&mut data) {
                Ok(received) => received,
                Err(error) if is_transient(&error) => continue,
                // One bad datagram, or the ICMP error of an earlier send
                // (Windows reports it on the next receive): read on, so no
                // datagram can stop reception.
                Err(error) if is_per_datagram(&error) => continue,
                // Any other error: after many in a row, rest a little, so a
                // broken socket does not spin.
                Err(_) => {
                    self.counters.add(|c| &c.recv_errors, 1);
                    errors += 1;
                    if errors >= ERRORS_BEFORE_REST {
                        errors = 0;
                        thread::sleep(READ_TIMEOUT);
                    }
                    continue;
                }
            };
            errors = 0;
            let (at, mapping) = capture(&*self.clock, self.ptp.as_ref());
            let SocketAddr::V4(from) = from else {
                continue;
            };
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            if !self.queue.push(from, at, mapping, &data[..len]) {
                self.counters.add(|c| &c.ring_full, 1);
            } else if let Some(waker) = &self.waker {
                waker.wake_by_ref();
            }
        }
    }

    /// The batched loop: one drain per grid tick, then the watermark, then
    /// one wake.
    #[cfg(target_os = "linux")]
    fn run_batched(mut self, spec: BatchSpec, drained: &DrainWatermark) {
        let period = u64::try_from(spec.period.as_nanos())
            .unwrap_or(u64::MAX)
            .max(1);
        let guard = u64::try_from(spec.guard.as_nanos()).unwrap_or(u64::MAX);
        let mut drain = Drain::new(&*self.clock, self.ptp.as_ref());
        // CLOCK_MONOTONIC − host clock, for absolute sleeps. It is constant
        // in production ([`crate::clock::SystemClock`]); a late wake reads
        // it again, so a host clock that jumps costs one late tick.
        let offset_at = |host: Instant| {
            i128::from(tunnel_os::batch::monotonic_nanos()) - i128::from(host.as_nanos())
        };
        let host = self.clock.now();
        let mut offset = offset_at(host);
        let mut tick = (host.as_nanos() / period)
            .saturating_add(1)
            .saturating_mul(period);
        while !self.stop.load(Ordering::Acquire) {
            tunnel_os::batch::sleep_until_monotonic(
                u64::try_from(i128::from(tick) + offset).unwrap_or(0),
            );
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let (start, mapping) = capture(&*self.clock, self.ptp.as_ref());
            let now = start.as_nanos();
            let late = now.saturating_sub(tick);
            let missed = late / period;
            if missed > 0 {
                self.counters.add(|c| &c.missed_ticks, missed);
                offset = offset_at(start);
                let monotonic = u64::try_from(i128::from(now) + offset).unwrap_or(0);
                self.counters.raise(|c| &c.last_missed_tick_ns, monotonic);
            }
            self.counters.raise(|c| &c.max_wake_late_ns, late);
            tick = (now / period).saturating_add(1).saturating_mul(period);
            let complete = drain.run(&mut self, start, mapping);
            self.counters.add(|c| &c.drains, 1);
            if complete {
                drained.publish(Instant::from_nanos(now.saturating_sub(guard)));
            }
            if let Some(waker) = &self.waker {
                waker.wake_by_ref();
            }
        }
    }
}

/// `CLOCK_REALTIME` in nanoseconds since the Unix epoch.
#[cfg(target_os = "linux")]
fn realtime_nanos() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            i128::try_from(since.as_nanos()).unwrap_or(i128::MAX)
        })
}

/// `CLOCK_REALTIME` (read by `realtime`) − host clock, sampled between two
/// host clock reads, the first one at `before`: the midpoint of the reads
/// is the host time of the `CLOCK_REALTIME` read, within half their
/// distance. `None` when [`OFFSET_TRIES`] brackets were all wider than
/// [`OFFSET_BRACKET`].
#[cfg(target_os = "linux")]
fn realtime_offset(
    clock: &dyn Clock,
    mut before: Instant,
    realtime: impl Fn() -> i128,
) -> Option<i128> {
    for _ in 0..OFFSET_TRIES {
        let realtime = realtime();
        let after = clock.now();
        let width = after.as_nanos().saturating_sub(before.as_nanos());
        if width <= OFFSET_BRACKET {
            return Some(realtime - i128::from(before.as_nanos() + width / 2));
        }
        before = after;
    }
    None
}

/// `CLOCK_REALTIME` − host clock as a batched reader tracks it across
/// drains.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct Offset {
    /// The last offset sample of a drain start.
    held: Option<i128>,
}

#[cfg(target_os = "linux")]
impl Offset {
    /// The offset of a drain from its start sample, and whether it jumped
    /// against the held sample. Without a sample the held one applies and
    /// no jump is seen; `None` before the first sample.
    fn drain(&mut self, sample: Option<i128>) -> Option<(i128, bool)> {
        let Some(sample) = sample else {
            return self.held.map(|held| (held, false));
        };
        let jumped = self
            .held
            .replace(sample)
            .is_some_and(|held| is_jump(held, sample));
        Some((sample, jumped))
    }
}

/// Whether two offset samples differ by more than [`REALTIME_JUMP`].
#[cfg(target_os = "linux")]
fn is_jump(offset: i128, sample: i128) -> bool {
    (sample - offset).abs() > REALTIME_JUMP
}

/// A `CLOCK_REALTIME` kernel stamp on the host clock, given
/// `CLOCK_REALTIME` − host clock.
#[cfg(target_os = "linux")]
fn host_time(stamp: Duration, offset: i128) -> Instant {
    let nanos = i128::try_from(stamp.as_nanos()).unwrap_or(i128::MAX) - offset;
    Instant::from_nanos(u64::try_from(nanos.max(0)).unwrap_or(u64::MAX))
}

/// The state of a batched reader between drains.
#[cfg(target_os = "linux")]
struct Drain {
    /// The datagrams of one `recvmmsg` batch, whose bytes went straight
    /// into the ring.
    messages: [tunnel_os::batch::Message; tunnel_os::batch::BATCH],
    offset: Offset,
    /// The mapping `steps` at the previous drain start. Every datagram of
    /// this drain was stamped after about then.
    steps: Option<u32>,
    /// The last stamp handed over: stamps never go back.
    last: Instant,
    /// The kernel stamp of the last datagram read, for
    /// [`ReaderStats::max_stamp_gap_ns`].
    kernel: Option<Duration>,
}

#[cfg(target_os = "linux")]
impl Drain {
    fn new(clock: &dyn Clock, ptp: Option<&PtpClock>) -> Self {
        Self {
            messages: [tunnel_os::batch::Message::default(); tunnel_os::batch::BATCH],
            offset: Offset::default(),
            steps: capture(clock, ptp).1.map(|mapping| mapping.steps),
            last: Instant::ZERO,
            kernel: None,
        }
    }

    /// Drains the socket of `read` into its ring, as of drain start
    /// `start` with `mapping` current at it. True when the socket was
    /// empty at the end, so the watermark may move. A failed receive
    /// leaves the socket's queue unknown: false. Then it raises the peaks
    /// of the drain ([`ReaderStats`]).
    fn run(&mut self, read: &mut Read, start: Instant, mapping: Option<ClockMapping>) -> bool {
        let counters = &*read.counters;
        let sample = |at: Instant| {
            let sample = realtime_offset(&*read.clock, at, realtime_nanos);
            if sample.is_none() {
                counters.add(|c| &c.wide_offsets, 1);
            }
            sample
        };
        let drain = self.offset.drain(sample(start));
        let reference = std::mem::replace(&mut self.steps, mapping.map(|mapping| mapping.steps));
        // The read after the last batch, and what the stamps showed.
        let mut end = start;
        let (mut clamped, mut max_clamp, mut max_gap) = (0, 0, Duration::ZERO);
        let complete = 'drain: {
            // `recvmmsg` calls per drain: room for a full ring of datagrams.
            // A drain that ends here leaves datagrams queued.
            for _ in 0..read.queue.capacity().div_ceil(tunnel_os::batch::BATCH) {
                let taken = match read.queue.receive(&read.socket, &mut self.messages) {
                    Ok(taken) => taken,
                    Err(error) if is_per_datagram(&error) => continue,
                    Err(_) => {
                        counters.add(|c| &c.recv_errors, 1);
                        break 'drain false;
                    }
                };
                if taken == 0 {
                    break 'drain true;
                }
                // Bracket the batch: the mapping and the clock offset after it.
                let (after, mapping) = capture(&*read.clock, read.ptp.as_ref());
                end = after;
                let after_offset = sample(after);
                let steps = mapping.map(|mapping| mapping.steps);
                if reference
                    .zip(steps)
                    .is_some_and(|(before, after)| before != after)
                {
                    counters.add(|c| &c.stale_steps, taken as u64);
                } else {
                    // The offset of the batch's stamps, unless it jumped
                    // around them or the reader has no sample yet.
                    let offset = drain.and_then(|(offset, jumped_at_start)| {
                        let jumped = jumped_at_start
                            || after_offset.is_some_and(|sample| is_jump(offset, sample));
                        (!jumped).then_some(offset)
                    });
                    for (index, message) in self.messages[..taken].iter().enumerate() {
                        if let Some(stamp) = message.stamp
                            && let Some(previous) = self.kernel.replace(stamp)
                        {
                            max_gap = max_gap.max(stamp.saturating_sub(previous));
                        }
                        if !read.queue.had_room(index) {
                            counters.add(|c| &c.ring_full, 1);
                            continue;
                        }
                        if message.truncated {
                            counters.add(|c| &c.too_long, 1);
                            continue;
                        }
                        let Some(from) = message.from else {
                            continue;
                        };
                        let at = message.stamp.zip(offset).map_or_else(
                            || {
                                counters.add(|c| &c.stamp_fallback, 1);
                                start
                            },
                            |(stamp, offset)| host_time(stamp, offset),
                        );
                        // The kernel stamped the datagram before this read
                        // returned it, so only a conversion error puts its
                        // stamp after `after`. A datagram that arrived while
                        // the drain read keeps its stamp: it is after the
                        // watermark, so it waits for the next drain, and it
                        // is never early.
                        if at > after {
                            clamped += 1;
                            max_clamp = max_clamp.max(at.as_nanos() - after.as_nanos());
                        }
                        let at = at.min(after).max(self.last);
                        self.last = at;
                        if !read
                            .queue
                            .keep(index, message.len, Slot { from, at, mapping })
                        {
                            counters.add(|c| &c.ring_full, 1);
                        }
                    }
                }
                if taken < tunnel_os::batch::BATCH {
                    break 'drain true;
                }
            }
            false
        };
        counters.add(|c| &c.clamped, clamped);
        counters.raise(|c| &c.max_clamp_ns, max_clamp);
        counters.raise(
            |c| &c.max_stamp_gap_ns,
            u64::try_from(max_gap.as_nanos()).unwrap_or(u64::MAX),
        );
        counters.raise(
            |c| &c.max_drain_ns,
            end.as_nanos().saturating_sub(start.as_nanos()),
        );
        complete
    }
}

/// A timeout or an interrupt: read again.
fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// An error about one datagram, not the socket: the ICMP port unreachable
/// of an earlier send to a host that has stopped (Windows reports it as
/// `WSAECONNRESET` on the next receive), and on Windows a datagram longer
/// than the buffer (`WSAEMSGSIZE`). Anyone can cause these, so they must
/// not stop reception.
fn is_per_datagram(error: &io::Error) -> bool {
    #[cfg(windows)]
    if error.raw_os_error() == Some(WSAEMSGSIZE) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::clock::SystemClock;

    #[test]
    fn board_reader_policy_prioritizes_ptp_ports_before_the_precise_media_rule() {
        for precise in [false, true] {
            for port in [319, 320] {
                assert_eq!(
                    diagnostic_role(precise, port),
                    DiagnosticThreadRole::PtpReader
                );
            }
        }
        for (precise, port) in [
            (true, 5140),
            (true, 5141),
            (true, 5142),
            (true, 5150),
            (true, 30_000),
        ] {
            assert_eq!(
                diagnostic_role(precise, port),
                DiagnosticThreadRole::PreciseReader
            );
        }
        for port in [5141, 5142] {
            assert_eq!(diagnostic_role(false, port), DiagnosticThreadRole::Control);
        }
        for port in [0, 318, 321, 5140, 5143, 5150] {
            assert_eq!(diagnostic_role(false, port), DiagnosticThreadRole::Ordinary);
        }
    }

    #[test]
    fn lent_datagrams_keep_metadata_and_truncation_across_ring_wraps() {
        let socket = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let (mut queue, ring) = Queue::new(3);
        let mut reader = Reader {
            socket,
            ring,
            stop: Arc::new(AtomicBool::new(false)),
            drained: None,
        };
        let mut ordinal = 0_u8;
        assert_eq!(reader.pop_into(&mut []), None);
        // 30 datagrams through 3 slots: each window is reused 10 times.
        for payload_len in [0, 1, 17, MAX_DATAGRAM - 1, MAX_DATAGRAM] {
            for buffer_len in [0, 1, 19, MAX_DATAGRAM - 1, MAX_DATAGRAM, MAX_DATAGRAM + 17] {
                let data: [u8; MAX_DATAGRAM] = std::array::from_fn(|index| {
                    u8::try_from(index % 251).unwrap().wrapping_add(ordinal)
                });
                let at = Instant::from_nanos(u64::from(u32::MAX) + u64::from(ordinal) + 1);
                let from = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 30_000 + u16::from(ordinal));
                let mapping = (ordinal % 2 == 1).then(|| ClockMapping {
                    mono: at,
                    ptp_nanos: u64::from(ordinal),
                    rate_ppt: -i64::from(ordinal),
                    valid: true,
                    steps: u32::from(ordinal),
                });
                assert!(queue.push(from, at, mapping, &data[..payload_len]));
                assert_eq!(queue.ring.free(), 2);
                let mut buffer = vec![0xa5; buffer_len];
                let len = payload_len.min(buffer_len);
                assert_eq!(reader.pop_into(&mut buffer), Some((len, from, at, mapping)));
                assert_eq!(&buffer[..len], &data[..len]);
                assert!(buffer[len..].iter().all(|&byte| byte == 0xa5));
                // The whole datagram is released, also a truncated tail.
                assert_eq!(queue.ring.free(), 3);
                assert_eq!(reader.pop_into(&mut buffer), None);
                // The same datagram again, lent where it lies in the ring,
                // never through the buffer.
                assert!(queue.push(from, at, mapping, &data[..payload_len]));
                let range = buffer.as_ptr_range();
                assert!(reader.pop_with(&mut buffer, |popped, bytes| {
                    assert_eq!(popped, (len, from, at, mapping));
                    assert_eq!(bytes, &data[..len]);
                    assert!(len == 0 || !range.contains(&bytes.as_ptr()));
                }));
                assert_eq!(queue.ring.free(), 3);
                assert!(!reader.pop_with(&mut buffer, |_, _| panic!("nothing queued")));
                ordinal += 1;
            }
        }
    }

    /// A full ring refuses a datagram without touching the queued ones.
    #[test]
    fn full_ring_refuses_and_keeps_order() {
        let (mut queue, mut ring) = Queue::new(2);
        let from = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        for (index, len) in [MAX_DATAGRAM, 3].into_iter().enumerate() {
            let fill = u8::try_from(index).unwrap() + 1;
            assert!(queue.push(from, Instant::ZERO, None, &vec![fill; len]));
        }
        assert!(!queue.push(from, Instant::ZERO, None, &[9]));
        for (fill, len) in [(1, MAX_DATAGRAM), (2, 3)] {
            let bytes = ring.pop_with(|_, bytes| bytes.to_vec()).unwrap();
            assert_eq!(bytes, vec![fill; len]);
        }
        assert!(ring.is_empty());
    }

    /// `recvmmsg` straight into the ring: a datagram longer than a window
    /// is skipped and the next one moves into its slot, and datagrams
    /// beyond the free slots are taken without room.
    #[cfg(target_os = "linux")]
    #[test]
    fn receive_fills_the_free_windows_in_place() {
        use tunnel_os::batch::{BATCH, Message};
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (mut queue, mut ring) = Queue::new(4);
        assert!(queue.push(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1),
            Instant::ZERO,
            None,
            &[0]
        ));
        let sent: Vec<Vec<u8>> = (1..=6_u8)
            .map(|n| {
                vec![
                    n;
                    if n == 2 {
                        MAX_DATAGRAM + 1
                    } else {
                        100 * usize::from(n)
                    }
                ]
            })
            .collect();
        for datagram in &sent {
            sender
                .send_to(datagram, socket.local_addr().unwrap())
                .unwrap();
        }
        thread::sleep(Duration::from_millis(20));
        let mut messages = [Message::default(); BATCH];
        let taken = queue.receive(&socket, &mut messages).unwrap();
        assert_eq!(taken, 6);
        let mut kept = Vec::new();
        for (index, message) in messages[..taken].iter().enumerate() {
            let room = queue.had_room(index);
            assert_eq!(room, index < 3, "{index}");
            assert_eq!(message.truncated, index == 1 || !room, "{index}");
            if room && !message.truncated {
                let from = message.from.unwrap();
                let at = Instant::from_nanos(u64::try_from(index).unwrap());
                assert!(queue.keep(
                    index,
                    message.len,
                    Slot {
                        from,
                        at,
                        mapping: None
                    }
                ));
                kept.push(index);
            }
        }
        assert_eq!(kept, [0, 2]);
        assert_eq!(ring.pop_with(|_, bytes| bytes.to_vec()), Some(vec![0]));
        for index in kept {
            let (at, bytes) = ring
                .pop_with(|slot, bytes| (slot.at, bytes.to_vec()))
                .unwrap();
            assert_eq!(at, Instant::from_nanos(u64::try_from(index).unwrap()));
            assert_eq!(bytes, sent[index]);
        }
        assert!(ring.is_empty());
    }

    /// A host clock that gives scripted reads.
    #[cfg(target_os = "linux")]
    struct Script(std::sync::Mutex<std::collections::VecDeque<u64>>);

    #[cfg(target_os = "linux")]
    impl Clock for Script {
        fn now(&self) -> Instant {
            Instant::from_nanos(self.0.lock().unwrap().pop_front().expect("a scripted read"))
        }

        fn utc(&self) -> Duration {
            Duration::ZERO
        }
    }

    #[cfg(target_os = "linux")]
    fn script(reads: &[u64]) -> Script {
        Script(std::sync::Mutex::new(reads.iter().copied().collect()))
    }

    /// R1-3: an interrupt between the clock reads widens the bracket; the
    /// sample comes from the next narrow one, and a sample only fails
    /// after [`OFFSET_TRIES`] wide brackets.
    #[cfg(target_os = "linux")]
    #[test]
    fn offset_sample_rejects_wide_brackets() {
        const REALTIME: i128 = 1_700_000_000_000_000_000;
        let start = Instant::from_nanos(1_000_000);
        let realtime = || REALTIME;
        // Narrow at once: the midpoint of the two reads.
        let clock = script(&[1_002_000]);
        assert_eq!(
            realtime_offset(&clock, start, realtime),
            Some(REALTIME - 1_001_000)
        );
        // A 40 µs interrupt, then a narrow bracket from the late read.
        let clock = script(&[1_040_000, 1_043_000]);
        assert_eq!(
            realtime_offset(&clock, start, realtime),
            Some(REALTIME - 1_041_500)
        );
        let clock = script(&[1_040_000, 1_080_000, 1_120_000]);
        assert_eq!(realtime_offset(&clock, start, realtime), None);
    }

    /// A missing sample keeps the held offset and is no jump; a real step
    /// of `CLOCK_REALTIME` is one, once.
    #[cfg(target_os = "linux")]
    #[test]
    fn offset_holds_without_a_sample_and_sees_a_real_jump() {
        let mut offset = Offset::default();
        assert_eq!(offset.drain(None), None);
        assert_eq!(offset.drain(Some(500)), Some((500, false)));
        assert_eq!(
            offset.drain(Some(500 + REALTIME_JUMP)),
            Some((500 + REALTIME_JUMP, false))
        );
        assert_eq!(offset.drain(None), Some((500 + REALTIME_JUMP, false)));
        assert_eq!(offset.drain(Some(5_000_000)), Some((5_000_000, true)));
        assert_eq!(offset.drain(Some(5_000_000)), Some((5_000_000, false)));
    }

    /// A precise per-datagram reader (PTP event messages) hands over the
    /// kernel stamp: datagrams queued before the reader starts keep the
    /// time they arrived, not the time the reader read them ([PROF-13]).
    #[cfg(target_os = "linux")]
    #[test]
    fn precise_wake_reader_keeps_kernel_receive_stamps() {
        let clock = Arc::new(SystemClock::new());
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        tunnel_os::batch::enable_timestamps(&socket).unwrap();
        // Linux turns receive stamping on from a work item; a datagram
        // before that gets the stamp of the read instead.
        thread::sleep(Duration::from_millis(20));
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let before = clock.now();
        sender
            .send_to(&[7; 64], socket.local_addr().unwrap())
            .unwrap();
        let sent = clock.now();
        thread::sleep(Duration::from_millis(20));
        let counters = Arc::new(Counters::default());
        let mut reader = Reader::spawn(
            socket,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Options {
                slots: 4,
                ptp: None,
                waker: Some(std::task::Waker::noop().clone()),
                precise: true,
                batch: None,
                counters: Arc::clone(&counters),
            },
        )
        .unwrap();
        let mut buf = [0; MAX_DATAGRAM];
        let popped = (0..2_000).find_map(|_| {
            reader.pop_into(&mut buf).or_else(|| {
                thread::sleep(Duration::from_micros(500));
                None
            })
        });
        let (len, _, at, _) = popped.expect("the queued datagram");
        assert_eq!(len, 64);
        let slack = Duration::from_micros(50);
        assert!(
            at.saturating_add(slack) >= before,
            "{at:?} before {before:?}"
        );
        assert!(
            at <= sent.saturating_add(slack),
            "{at:?} after the send at {sent:?}"
        );
        assert_eq!(counters.snapshot().stamp_fallback, 0);
    }

    /// Datagrams that arrive while a drain reads keep their kernel stamps:
    /// a stamp is cut at the read that took it, not at the drain start, so
    /// a late or long drain makes no datagram early (the board's early
    /// drops after a delivery hole, W43). Stamps never go back, the drain's
    /// peaks show the hold-up and the pause, and a read takes the peaks.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_drain_keeps_the_kernel_stamps_of_datagrams_that_arrive_during_it() {
        use tunnel_os::batch::BATCH;
        let clock = Arc::new(SystemClock::new());
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        tunnel_os::batch::enable_timestamps(&socket).unwrap();
        // Linux turns receive stamping on from a work item.
        thread::sleep(Duration::from_millis(20));
        let to = socket.local_addr().unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (queue, mut ring) = Queue::new(64);
        let counters = Arc::new(Counters::default());
        let mut read = Read {
            socket: Arc::new(socket),
            queue,
            stop: Arc::default(),
            clock: Arc::clone(&clock) as Arc<dyn Clock>,
            ptp: None,
            waker: None,
            precise: true,
            port: to.port(),
            started: None,
            batch: None,
            stamped: false,
            counters: Arc::clone(&counters),
        };
        let mut drain = Drain::new(&*clock, None);
        // The drain starts, then the reader is held up: every datagram
        // arrives after the start, in two batches with a pause inside.
        let start = clock.now();
        thread::sleep(Duration::from_millis(2));
        let first = clock.now();
        let pause = Duration::from_millis(3);
        let sent = BATCH + 4;
        for sequence in 0..sent {
            if sequence == sent / 2 {
                thread::sleep(pause);
            }
            sender
                .send_to(&[u8::try_from(sequence).unwrap(); 32], to)
                .unwrap();
        }
        assert!(drain.run(&mut read, start, None));
        let read_by = clock.now();
        let slack = Duration::from_micros(50);
        let mut last = Instant::ZERO;
        for sequence in 0..sent {
            let (at, bytes) = ring
                .pop_with(|slot, bytes| (slot.at, bytes.to_vec()))
                .expect("every datagram");
            assert_eq!(bytes, [u8::try_from(sequence).unwrap(); 32]);
            assert!(
                at.saturating_add(slack) >= first,
                "{sequence}: {at:?} before the first send at {first:?}"
            );
            assert!(at >= last && at <= read_by, "{sequence}: {at:?}");
            last = at;
        }
        assert!(ring.is_empty());
        let stats = counters.snapshot();
        assert_eq!((stats.stamp_fallback, stats.ring_full), (0, 0));
        let nanos = |duration: Duration| u64::try_from(duration.as_nanos()).unwrap();
        assert!(
            stats.max_drain_ns >= nanos(Duration::from_millis(2) + pause),
            "{stats:?}"
        );
        assert!(stats.max_stamp_gap_ns >= nanos(pause), "{stats:?}");
        let again = counters.snapshot();
        assert_eq!(
            (
                again.max_drain_ns,
                again.max_stamp_gap_ns,
                again.max_clamp_ns
            ),
            (0, 0, 0)
        );
        assert_eq!(again.clamped, stats.clamped);
    }

    #[test]
    fn drop_requests_stop_without_shutting_down_receive() {
        let reader = Reader::spawn(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            Arc::new(SystemClock::new()),
            Options {
                slots: 1,
                ptp: None,
                waker: None,
                precise: false,
                batch: None,
                counters: Arc::default(),
            },
        )
        .unwrap();
        let socket = Arc::clone(&reader.socket);
        let stop = Arc::clone(&reader.stop);
        drop(reader);
        assert!(stop.load(Ordering::Acquire));
        // This retained test Arc checks recv_from without depending on the
        // detached reader's scheduling. Shutdown(Read) instead causes the
        // unconnected Linux socket to report a zero-length source address.
        let error = socket.recv_from(&mut [0; 1]).unwrap_err();
        assert!(is_transient(&error));
    }
}
