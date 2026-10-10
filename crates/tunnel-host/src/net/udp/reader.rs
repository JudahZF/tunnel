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
//!   `CLOCK_REALTIME` stamps to the host clock, and publishes a
//!   [`DrainWatermark`]. The clock reads cost a system call on the board,
//!   so it reads the clocks a few times per drain, not per datagram.
//!
//! The ring holds each datagram's metadata; its bytes go into a byte ring
//! next to it, so only the received length is copied.

use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::task::Waker;
use std::thread;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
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
    receive_buffer: AtomicUsize::new(0),
};

/// The reader counters of the whole process, cumulative since it started
/// ([`ReaderStats`]); `receive_buffer` is that of the last media socket
/// bound. Each counter is atomic; the set is not one snapshot.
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

    pub(super) fn set_receive_buffer(&self, size: usize) {
        self.receive_buffer.store(size, Ordering::Relaxed);
        TOTALS.receive_buffer.store(size, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> ReaderStats {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        ReaderStats {
            drains: read(&self.drains),
            missed_ticks: read(&self.missed_ticks),
            ring_full: read(&self.ring_full),
            stamp_fallback: read(&self.stamp_fallback),
            stale_steps: read(&self.stale_steps),
            too_long: read(&self.too_long),
            recv_errors: read(&self.recv_errors),
            wide_offsets: read(&self.wide_offsets),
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

/// One received datagram in a ring slot. Its `len` bytes follow those of
/// the slot before it in the byte ring.
#[derive(Clone, Copy, Debug)]
pub(super) struct Slot {
    pub(super) len: usize,
    pub(super) from: SocketAddrV4,
    /// The software receive timestamp on the host's monotonic clock.
    pub(super) at: Instant,
    /// The PTP mapping captured with `at` (`Received::mapping`).
    pub(super) mapping: Option<ClockMapping>,
}

/// The reader thread's end of the two rings of a [`Reader`]. Neither ring
/// allocates after it is made.
#[derive(Debug)]
pub(super) struct Queue {
    slots: Producer<Slot>,
    bytes: Producer<u8>,
}

impl Queue {
    /// Rings for `slots` datagrams of up to [`MAX_DATAGRAM`] bytes, and
    /// their consumer ends.
    pub(super) fn new(slots: usize) -> (Self, Consumer<Slot>, Consumer<u8>) {
        let (slot_producer, slot_consumer) = RingBuffer::new(slots);
        let (byte_producer, byte_consumer) = RingBuffer::new(slots * MAX_DATAGRAM);
        let queue = Self {
            slots: slot_producer,
            bytes: byte_producer,
        };
        (queue, slot_consumer, byte_consumer)
    }

    /// Queues one datagram, copying only `data`. False when the ring is
    /// full: the datagram is dropped, as a full socket buffer drops it.
    pub(super) fn push(
        &mut self,
        from: SocketAddrV4,
        at: Instant,
        mapping: Option<ClockMapping>,
        data: &[u8],
    ) -> bool {
        let slot = Slot {
            len: data.len(),
            from,
            at,
            mapping,
        };
        // The bytes go first, so a slot that the consumer sees has its
        // bytes. With a free slot the byte ring has room for a datagram.
        !self.slots.is_full()
            && self.bytes.push_entire_slice(data).is_ok()
            && self.slots.push(slot).is_ok()
    }

    /// The ring's slots.
    fn capacity(&self) -> usize {
        self.slots.buffer().capacity()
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
    bytes: Consumer<u8>,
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
        let (queue, ring, bytes) = Queue::new(slots);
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
            bytes,
            stop,
            drained,
        })
    }

    /// Copies the next queued datagram into `buf`, then releases its slot.
    /// Returns its copied length, source, timestamp and captured mapping.
    /// Never blocks and makes no system call.
    pub(super) fn pop_into(&mut self, buf: &mut [u8]) -> Option<Popped> {
        let slot = *self.ring.peek().ok()?;
        let bytes = self.bytes.read_chunk(slot.len).ok()?;
        let len = slot.len.min(buf.len());
        let (first, second) = bytes.as_slices();
        let head = len.min(first.len());
        buf[..head].copy_from_slice(&first[..head]);
        buf[head..len].copy_from_slice(&second[..len - head]);
        bytes.commit_all();
        let _ = self.ring.pop();
        Some((len, slot.from, slot.at, slot.mapping))
    }

    /// Lends the next queued datagram to `take`, then releases its slot:
    /// straight from the ring when its bytes lie whole there, else copied
    /// into `buf` (one that wraps the ring's end). False when none is
    /// queued. Never blocks and makes no system call.
    pub(super) fn pop_with(&mut self, buf: &mut [u8], take: impl FnOnce(Popped, &[u8])) -> bool {
        let Ok(&slot) = self.ring.peek() else {
            return false;
        };
        let Ok(bytes) = self.bytes.read_chunk(slot.len) else {
            return false;
        };
        let len = slot.len.min(buf.len());
        let popped = (len, slot.from, slot.at, slot.mapping);
        match bytes.as_slices() {
            (whole, []) => take(popped, &whole[..len]),
            (first, second) => {
                let head = len.min(first.len());
                buf[..head].copy_from_slice(&first[..head]);
                buf[head..len].copy_from_slice(&second[..len - head]);
                take(popped, &buf[..len]);
            }
        }
        bytes.commit_all();
        let _ = self.ring.pop();
        true
    }

    /// The receive timestamp of the next queued datagram.
    pub(super) fn next_arrival(&self) -> Option<Instant> {
        self.ring.peek().ok().map(|slot| slot.at)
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
        use tunnel_os::batch::{BATCH, Message, recv_batch, wait_readable};
        let mut staged = vec![[0; MAX_DATAGRAM]; BATCH].into_boxed_slice();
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
            let taken = match recv_batch(
                &*self.socket,
                staged.iter_mut().map(|data| &mut data[..]),
                &mut messages,
            ) {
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
            for (message, data) in messages[..taken].iter().zip(&staged) {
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
                if !self.queue.push(from, at, mapping, &data[..message.len]) {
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
            let missed = now.saturating_sub(tick) / period;
            if missed > 0 {
                self.counters.add(|c| &c.missed_ticks, missed);
                offset = offset_at(start);
            }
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
    /// One `recvmmsg` batch, before it goes into the ring.
    staged: Box<[[u8; MAX_DATAGRAM]]>,
    messages: [tunnel_os::batch::Message; tunnel_os::batch::BATCH],
    offset: Offset,
    /// The mapping `steps` at the previous drain start. Every datagram of
    /// this drain was stamped after about then.
    steps: Option<u32>,
    /// The last stamp handed over: stamps never go back.
    last: Instant,
}

#[cfg(target_os = "linux")]
impl Drain {
    fn new(clock: &dyn Clock, ptp: Option<&PtpClock>) -> Self {
        Self {
            staged: vec![[0; MAX_DATAGRAM]; tunnel_os::batch::BATCH].into_boxed_slice(),
            messages: [tunnel_os::batch::Message::default(); tunnel_os::batch::BATCH],
            offset: Offset::default(),
            steps: capture(clock, ptp).1.map(|mapping| mapping.steps),
            last: Instant::ZERO,
        }
    }

    /// Drains the socket of `read` into its ring, as of drain start
    /// `start` with `mapping` current at it. True when the socket was
    /// empty at the end, so the watermark may move. A failed receive
    /// leaves the socket's queue unknown: false.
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
        // `recvmmsg` calls per drain: room for a full ring of datagrams. A
        // drain that ends here leaves datagrams queued.
        for _ in 0..read.queue.capacity().div_ceil(tunnel_os::batch::BATCH) {
            let taken = match tunnel_os::batch::recv_batch(
                &*read.socket,
                self.staged.iter_mut().map(|data| &mut data[..]),
                &mut self.messages,
            ) {
                Ok(taken) => taken,
                Err(error) if is_per_datagram(&error) => continue,
                Err(_) => {
                    counters.add(|c| &c.recv_errors, 1);
                    return false;
                }
            };
            if taken == 0 {
                return true;
            }
            // Bracket the batch: the mapping and the clock offset after it.
            let (after, mapping) = capture(&*read.clock, read.ptp.as_ref());
            let after_offset = sample(after);
            let steps = mapping.map(|mapping| mapping.steps);
            if reference
                .zip(steps)
                .is_some_and(|(before, after)| before != after)
            {
                counters.add(|c| &c.stale_steps, taken as u64);
            } else {
                // The offset of the batch's stamps, unless it jumped around
                // them or the reader has no sample yet.
                let offset = drain.and_then(|(offset, jumped_at_start)| {
                    let jumped = jumped_at_start
                        || after_offset.is_some_and(|sample| is_jump(offset, sample));
                    (!jumped).then_some(offset)
                });
                for (message, data) in self.messages[..taken].iter().zip(&self.staged) {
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
                    // A kernel stamp is before the drain start unless the
                    // datagram arrived during the drain or the conversion
                    // erred; it is never later than the watermark source.
                    let at = at.min(start).max(self.last);
                    self.last = at;
                    if !read.queue.push(from, at, mapping, &data[..message.len]) {
                        counters.add(|c| &c.ring_full, 1);
                    }
                }
            }
            if taken < tunnel_os::batch::BATCH {
                return true;
            }
        }
        false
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
    fn borrowed_slot_copy_keeps_metadata_truncation_tail_and_ring_wrap() {
        let socket = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let (mut queue, ring, bytes) = Queue::new(3);
        let mut reader = Reader {
            socket,
            ring,
            bytes,
            stop: Arc::new(AtomicBool::new(false)),
            drained: None,
        };
        let mut ordinal = 0_u8;
        let (mut lent, mut copies) = (0, 0);
        assert_eq!(reader.pop_into(&mut []), None);
        // The byte ring holds 3 × MAX_DATAGRAM: these lengths wrap it at
        // many offsets.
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
                assert_eq!(queue.slots.slots(), 2);
                let mut buffer = vec![0xa5; buffer_len];
                let len = payload_len.min(buffer_len);
                assert_eq!(reader.pop_into(&mut buffer), Some((len, from, at, mapping)));
                assert_eq!(&buffer[..len], &data[..len]);
                assert!(buffer[len..].iter().all(|&byte| byte == 0xa5));
                // The whole datagram is released, also a truncated tail.
                assert_eq!(queue.slots.slots(), 3);
                assert_eq!(queue.bytes.slots(), 3 * MAX_DATAGRAM);
                assert_eq!(reader.pop_into(&mut buffer), None);
                // The same datagram again, lent: from the ring unless it
                // wraps the ring's end, then from the buffer.
                assert!(queue.push(from, at, mapping, &data[..payload_len]));
                let range = buffer.as_ptr_range();
                assert!(reader.pop_with(&mut buffer, |popped, bytes| {
                    assert_eq!(popped, (len, from, at, mapping));
                    assert_eq!(bytes, &data[..len]);
                    if len > 0 {
                        let in_buffer = range.contains(&bytes.as_ptr());
                        *if in_buffer { &mut copies } else { &mut lent } += 1;
                    }
                }));
                assert_eq!(queue.slots.slots(), 3);
                assert_eq!(queue.bytes.slots(), 3 * MAX_DATAGRAM);
                assert!(!reader.pop_with(&mut buffer, |_, _| panic!("nothing queued")));
                ordinal += 1;
            }
        }
        assert!(lent > 0 && copies > 0, "lent {lent}, copied {copies}");
    }

    /// A full ring refuses a datagram without touching the queued ones.
    #[test]
    fn full_ring_refuses_and_keeps_order() {
        let (mut queue, mut ring, mut bytes) = Queue::new(2);
        let from = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        for (index, len) in [MAX_DATAGRAM, 3].into_iter().enumerate() {
            let fill = u8::try_from(index).unwrap() + 1;
            assert!(queue.push(from, Instant::ZERO, None, &vec![fill; len]));
        }
        assert!(!queue.push(from, Instant::ZERO, None, &[9]));
        for (fill, len) in [(1, MAX_DATAGRAM), (2, 3)] {
            let slot = ring.pop().unwrap();
            assert_eq!(slot.len, len);
            let chunk = bytes.read_chunk(len).unwrap();
            let (first, second) = chunk.as_slices();
            assert!(first.iter().chain(second).all(|&byte| byte == fill));
            chunk.commit_all();
        }
        assert!(ring.pop().is_err() && bytes.is_empty());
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
