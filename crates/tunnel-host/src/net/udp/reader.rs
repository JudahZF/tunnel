//! The reader thread of one OS socket: it blocks in `recv`, takes the
//! software receive timestamp at once (with the PTP mapping current at it,
//! when asked), and hands the datagram over through a lock-free ring
//! ([PROF-13], [PROF-34], [PROF-36]).

use std::io;
use std::net::{Shutdown, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Waker;
use std::thread;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use socket2::SockRef;
use tunnel_types::Instant;

use crate::clock::Clock;
use crate::driver::Period;
use crate::net::{MAX_DATAGRAM, capture};
use crate::ptp_clock::{ClockMapping, PtpClock};
use crate::runtime::priority;

/// How long a blocked `recv` waits before the thread looks at its stop
/// flag, where `shutdown` cannot wake it.
const READ_TIMEOUT: Duration = Duration::from_millis(200);

/// Errors in a row after which the reader rests for [`READ_TIMEOUT`]: only
/// a broken socket fails this often, and the rest keeps it from spinning.
const ERRORS_BEFORE_REST: u32 = 64;

/// The Winsock error of a datagram longer than the receive buffer.
#[cfg(windows)]
const WSAEMSGSIZE: i32 = 10_040;

/// One received datagram in a ring slot. Slots have a fixed size, so the
/// ring never allocates after it is made.
#[derive(Debug)]
pub(super) struct Slot {
    pub(super) len: usize,
    pub(super) from: SocketAddrV4,
    /// The software receive timestamp on the host's monotonic clock.
    pub(super) at: Instant,
    /// The PTP mapping captured with `at` (`Received::mapping`).
    pub(super) mapping: Option<ClockMapping>,
    pub(super) data: [u8; MAX_DATAGRAM],
}

/// An OS socket and the thread that reads it. Dropping it stops the
/// thread; the socket closes when the thread has gone.
#[derive(Debug)]
pub(super) struct Reader {
    pub(super) socket: Arc<UdpSocket>,
    ring: Consumer<Slot>,
    stop: Arc<AtomicBool>,
}

impl Reader {
    /// Starts the reader thread of `socket` with a ring of `slots`
    /// datagrams. Each arrival wakes `waker`, when given. A `precise`
    /// reader runs at raised priority, below the network thread, so its
    /// timestamps follow the arrival closely ([PROF-13], [PROF-34]). With
    /// `ptp`, each timestamp comes with the PTP mapping current at it.
    pub(super) fn spawn(
        socket: UdpSocket,
        slots: usize,
        clock: Arc<dyn Clock>,
        ptp: Option<PtpClock>,
        waker: Option<Waker>,
        precise: bool,
    ) -> io::Result<Self> {
        socket.set_read_timeout(Some(READ_TIMEOUT))?;
        let socket = Arc::new(socket);
        let (producer, ring) = RingBuffer::new(slots);
        let stop = Arc::new(AtomicBool::new(false));
        let name = format!("tunnel-rx-{}", socket.local_addr()?.port());
        let reader = Read {
            socket: Arc::clone(&socket),
            ring: producer,
            stop: Arc::clone(&stop),
            clock,
            ptp,
            waker,
            precise,
        };
        thread::Builder::new()
            .name(name)
            .spawn(move || reader.run())?;
        Ok(Self { socket, ring, stop })
    }

    /// The next queued datagram. Never blocks and makes no system call.
    pub(super) fn pop(&mut self) -> Option<Slot> {
        self.ring.pop().ok()
    }

    /// The receive timestamp of the next queued datagram.
    pub(super) fn next_arrival(&self) -> Option<Instant> {
        self.ring.peek().ok().map(|slot| slot.at)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wakes a blocked `recv` on Linux; elsewhere the read timeout ends
        // it. Not connected, so the call reports an error that changes
        // nothing.
        let _ = SockRef::from(&*self.socket).shutdown(Shutdown::Read);
    }
}

/// The reader thread's side.
struct Read {
    socket: Arc<UdpSocket>,
    ring: Producer<Slot>,
    stop: Arc<AtomicBool>,
    clock: Arc<dyn Clock>,
    ptp: Option<PtpClock>,
    waker: Option<Waker>,
    precise: bool,
}

impl Read {
    fn run(mut self) {
        // A reader with raised priority takes its timestamps sooner after
        // the arrival. A refusal changes nothing else.
        let _promotion = self
            .precise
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
            // A full ring drops the datagram, as a full socket buffer does.
            if self
                .ring
                .push(Slot {
                    len,
                    from,
                    at,
                    mapping,
                    data,
                })
                .is_ok()
                && let Some(waker) = &self.waker
            {
                waker.wake_by_ref();
            }
        }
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
