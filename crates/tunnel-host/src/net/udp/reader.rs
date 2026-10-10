//! The reader thread of one OS socket: it blocks in `recv`, takes the
//! software receive timestamp at once (with the PTP mapping current at it,
//! when asked), and hands the datagram over through a lock-free ring
//! ([PROF-13], [PROF-34], [PROF-36]).

use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::task::Waker;
use std::thread;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use tunnel_types::Instant;

use crate::clock::Clock;
use crate::driver::Period;
use crate::net::{MAX_DATAGRAM, capture};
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

/// What [`Reader::pop_into`] copied: length, source, timestamp, mapping.
pub(super) type Popped = (usize, SocketAddrV4, Instant, Option<ClockMapping>);

/// An OS socket and the detached thread that reads it. Dropping it requests
/// a stop; a blocked receive uses the read timeout to observe that request.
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
            ring: producer,
            stop: Arc::clone(&stop),
            clock,
            ptp,
            waker,
            precise,
            port,
            started,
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
        Ok(Self { socket, ring, stop })
    }

    /// Copies the next queued datagram into `buf`, then releases its slot.
    /// Returns its copied length, source, timestamp and captured mapping.
    /// Never blocks and makes no system call.
    pub(super) fn pop_into(&mut self, buf: &mut [u8]) -> Option<Popped> {
        let chunk = self.ring.read_chunk(1).ok()?;
        let slot = &chunk.as_slices().0[0];
        let len = slot.len.min(buf.len());
        buf[..len].copy_from_slice(&slot.data[..len]);
        let received = (len, slot.from, slot.at, slot.mapping);
        chunk.commit_all();
        Some(received)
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
    ring: Producer<Slot>,
    stop: Arc<AtomicBool>,
    clock: Arc<dyn Clock>,
    ptp: Option<PtpClock>,
    waker: Option<Waker>,
    precise: bool,
    port: u16,
    started: Option<mpsc::SyncSender<io::Result<()>>>,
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
        let (mut producer, ring) = RingBuffer::new(3);
        let mut reader = Reader {
            socket,
            ring,
            stop: Arc::new(AtomicBool::new(false)),
        };
        let mut ordinal = 0_u8;
        assert_eq!(reader.pop_into(&mut []), None);
        for payload_len in [0, 1, 17, MAX_DATAGRAM - 1, MAX_DATAGRAM] {
            for buffer_len in [0, 1, 19, MAX_DATAGRAM - 1, MAX_DATAGRAM, MAX_DATAGRAM + 17] {
                let data = std::array::from_fn(|index| {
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
                producer
                    .push(Slot {
                        len: payload_len,
                        from,
                        at,
                        mapping,
                        data,
                    })
                    .unwrap();
                assert_eq!(producer.slots(), 2);
                let mut buffer = vec![0xa5; buffer_len];
                let len = payload_len.min(buffer_len);
                assert_eq!(reader.pop_into(&mut buffer), Some((len, from, at, mapping)));
                assert_eq!(&buffer[..len], &data[..len]);
                assert!(buffer[len..].iter().all(|&byte| byte == 0xa5));
                assert_eq!(producer.slots(), 3);
                assert_eq!(reader.pop_into(&mut buffer), None);
                ordinal += 1;
            }
        }
    }

    #[test]
    fn drop_requests_stop_without_shutting_down_receive() {
        let reader = Reader::spawn(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            1,
            Arc::new(SystemClock::new()),
            None,
            None,
            false,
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
