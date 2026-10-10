//! The batched reader of a media socket on the loopback interface: drain
//! grid, kernel stamps, the drain watermark, and the counters that a clean
//! run must keep at 0.
#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::num::NonZeroU8;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Wake, Waker};
use std::thread;
use std::time::Duration;

use tunnel_host::clock::{Clock, SystemClock};
use tunnel_host::net::udp::UdpNet;
use tunnel_host::net::{
    BatchSpec, BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Net, Received, SocketId,
};
use tunnel_host::ptp_clock::PtpClockWriter;
use tunnel_types::{Dscp, Instant, Interface, Path, PtpTimestamp};

const MEDIA_RECEIVE_BUFFER: usize = 512 * 1024;

/// Room for the `CLOCK_REALTIME` → host clock conversion.
const SLACK: Duration = Duration::from_micros(50);

fn loopback() -> Interfaces {
    Interfaces {
        a: Interface {
            address: Ipv4Addr::LOCALHOST,
            prefix: 8,
        },
        b: None,
    }
}

fn spec(batch: Option<BatchSpec>) -> BindSpec {
    BindSpec {
        at: BindAt::Path(Path::A),
        port: 0,
        dscp: Dscp::EF,
        multicast_ttl: NonZeroU8::MIN,
        dont_fragment: true,
        wake: true,
        precise: false,
        batch,
    }
}

#[derive(Default)]
struct Wakes(AtomicU64);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A host clock that can jump forward against `CLOCK_REALTIME`.
struct Jumpy {
    inner: SystemClock,
    ahead: AtomicU64,
}

impl Clock for Jumpy {
    fn now(&self) -> Instant {
        let now = self.inner.now().as_nanos() + self.ahead.load(Ordering::Relaxed);
        Instant::from_nanos(now)
    }

    fn utc(&self) -> Duration {
        self.inner.utc()
    }
}

fn sender(net: &UdpNet, socket: SocketId) -> UdpSocket {
    let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    sender.connect(net.local_addr(socket).unwrap()).unwrap();
    sender
}

/// Waits until the socket's watermark passes `after`; returns it.
fn drained_past(net: &UdpNet, socket: SocketId, after: Instant) -> Instant {
    for _ in 0..2_000 {
        let until = net.drained_until(socket).expect("a batched socket");
        if until > after {
            return until;
        }
        thread::sleep(Duration::from_micros(500));
    }
    panic!("the watermark stays at or before {after:?}");
}

fn take_all(net: &mut UdpNet, socket: SocketId) -> Vec<(Received, Vec<u8>)> {
    let mut buf = [0; MAX_DATAGRAM];
    let mut taken = Vec::new();
    while let Some(received) = net.recv(socket, &mut buf).unwrap() {
        taken.push((received, buf[..received.len].to_vec()));
    }
    taken
}

/// 64 datagrams come out in order with kernel stamps between their send
/// and the read that took them (here before the watermark + guard), never
/// going back; the watermark moves on the grid and each drain wakes the
/// driver once, and the reader's peaks show its drains and wakes; a media
/// socket reads back its receive buffer, and a socket without a batch spec
/// has no watermark.
#[test]
fn loopback_drain_keeps_order_and_bounds_stamps() {
    let batch = BatchSpec::DEFAULT;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let wakes = Arc::new(Wakes::default());
    let mut net = UdpNet::new(
        Arc::clone(&clock),
        loopback(),
        Waker::from(Arc::clone(&wakes)),
    );
    let socket = net.bind(&spec(Some(batch))).unwrap();
    let plain = net.bind(&spec(None)).unwrap();
    assert_eq!(net.drained_until(plain), None);
    assert_eq!(net.reader_stats(plain).unwrap().receive_buffer, 0);
    let rmem_max: usize = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let receive_buffer = net.reader_stats(socket).unwrap().receive_buffer;
    assert!(
        receive_buffer >= MEDIA_RECEIVE_BUFFER.min(2 * rmem_max),
        "{receive_buffer}"
    );

    let sender = sender(&net, socket);
    let started = drained_past(&net, socket, Instant::ZERO);
    let before = clock.now();
    for sequence in 0..64_u8 {
        sender.send(&[sequence; 200]).unwrap();
    }
    let sent = clock.now();
    let until = drained_past(&net, socket, sent);
    let taken = take_all(&mut net, socket);
    assert_eq!(taken.len(), 64);
    let mut last = Instant::ZERO;
    for (sequence, (received, bytes)) in (0..64_u8).zip(&taken) {
        assert_eq!(bytes, &[sequence; 200]);
        assert_eq!(received.from, sender_addr(&sender));
        assert!(received.at >= last, "stamps go back at {sequence}");
        assert!(received.at <= until.saturating_add(batch.guard));
        // A kernel stamp, not the drain start: taken during the sends
        // (50 µs for the REALTIME conversion).
        assert!(received.at.saturating_add(SLACK) >= before);
        assert!(
            received.at <= sent.saturating_add(SLACK),
            "{sequence}: {:?} after {sent:?}",
            received.at
        );
        last = received.at;
    }
    let stats = net.reader_stats(socket).unwrap();
    assert_eq!(
        (
            stats.ring_full,
            stats.stamp_fallback,
            stats.stale_steps,
            stats.too_long
        ),
        (0, 0, 0, 0)
    );
    // Peaks since the read above: the drains that read the datagrams.
    assert!(
        stats.max_drain_ns > 0 && stats.max_wake_late_ns > 0,
        "{stats:?}"
    );
    // About one drain per period, and one wake per drain.
    let span = until.saturating_since(started).as_nanos();
    let grid = batch.period.as_nanos();
    assert!(
        u128::from(stats.drains) * grid + 5 * grid >= span,
        "{stats:?}"
    );
    let drains = net.reader_stats(socket).unwrap().drains;
    assert!(wakes.0.load(Ordering::Relaxed).abs_diff(drains) <= 2);
}

fn sender_addr(sender: &UdpSocket) -> SocketAddrV4 {
    match sender.local_addr().unwrap() {
        std::net::SocketAddr::V4(address) => address,
        std::net::SocketAddr::V6(_) => unreachable!(),
    }
}

/// A full ring drops and counts the extra datagrams, and the watermark
/// still moves, so a stalled consumer cannot stall the drain.
#[test]
fn ring_full_is_counted() {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut net = UdpNet::new(Arc::clone(&clock), loopback(), Waker::noop().clone());
    let socket = net.bind(&spec(Some(BatchSpec::DEFAULT))).unwrap();
    let sender = sender(&net, socket);
    drained_past(&net, socket, Instant::ZERO);
    let total: u64 = 1_500;
    for _ in 0..total / 100 {
        for _ in 0..100 {
            sender.send(&[7; 64]).unwrap();
        }
        thread::sleep(Duration::from_millis(1));
    }
    drained_past(&net, socket, clock.now());
    let stats = net.reader_stats(socket).unwrap();
    let taken = u64::try_from(take_all(&mut net, socket).len()).unwrap();
    // The batched ring of a media socket has 256 slots.
    assert_eq!((taken, stats.ring_full), (256, total - 256));
    // The process total keeps them after the socket closes (other tests add more).
    drop(net);
    assert!(tunnel_host::net::udp::reader_diagnostics().ring_full >= stats.ring_full);
}

/// A `CLOCK_REALTIME` jump against the host clock around a drain makes
/// that drain stamp with its start instead of converting kernel stamps,
/// and counts each such datagram.
#[test]
fn realtime_jump_falls_back_to_the_drain_start() {
    let jumpy = Arc::new(Jumpy {
        inner: SystemClock::new(),
        ahead: AtomicU64::new(0),
    });
    let clock: Arc<dyn Clock> = jumpy.clone();
    let mut net = UdpNet::new(Arc::clone(&clock), loopback(), Waker::noop().clone());
    let socket = net.bind(&spec(Some(BatchSpec::DEFAULT))).unwrap();
    let sender = sender(&net, socket);
    drained_past(&net, socket, Instant::ZERO);
    sender.send(&[1]).unwrap();
    drained_past(&net, socket, clock.now());
    assert_eq!(take_all(&mut net, socket).len(), 1);
    assert_eq!(net.reader_stats(socket).unwrap().stamp_fallback, 0);
    // A drain can fall between the sends and the jump; then try again.
    for _ in 0..20 {
        let sent = clock.now();
        for _ in 0..4 {
            sender.send(&[2]).unwrap();
        }
        jumpy.ahead.fetch_add(5_000_000, Ordering::Relaxed);
        let until = drained_past(&net, socket, clock.now());
        let taken = take_all(&mut net, socket);
        assert_eq!(taken.len(), 4);
        let fallback = net.reader_stats(socket).unwrap().stamp_fallback;
        if fallback > 0 {
            assert_eq!(fallback, 4);
            for (received, _) in taken {
                // The drain start: after the jump, so ahead of the send.
                assert!(received.at > sent.saturating_add(Duration::from_millis(5)));
                assert!(received.at <= until.saturating_add(BatchSpec::DEFAULT.guard));
            }
            return;
        }
    }
    panic!("no drain saw the jump");
}

/// A PTP step between the previous drain start and the end of a batch
/// drops the batch and counts it: its stamps could pair with the wrong
/// mapping. Every other datagram carries the current mapping.
#[test]
fn steps_change_across_a_drain_drops_the_batch() {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut writer = PtpClockWriter::new();
    writer.set_time(clock.now(), PtpTimestamp::new(1, 0).unwrap());
    let ptp = writer.reader();
    let mut net = UdpNet::new(Arc::clone(&clock), loopback(), Waker::noop().clone());
    let socket = net
        .bind_with_mapping(&spec(Some(BatchSpec::DEFAULT)), &ptp)
        .unwrap();
    let sender = sender(&net, socket);
    drained_past(&net, socket, Instant::ZERO);
    let mut sent = 0;
    let mut received = 0;
    for _ in 0..20 {
        for _ in 0..4 {
            sender.send(&[3]).unwrap();
        }
        sent += 4;
        writer.step(clock.now(), 1_000_000);
        let steps = ptp.mapping().steps;
        // Two drains: the one that saw the step, and a clean one.
        let until = drained_past(&net, socket, clock.now());
        drained_past(&net, socket, until.saturating_add(Duration::from_millis(1)));
        for (datagram, _) in take_all(&mut net, socket) {
            received += 1;
            assert!(datagram.mapping.unwrap().steps <= steps);
        }
        let stale = net.reader_stats(socket).unwrap().stale_steps;
        assert_eq!(received + stale, sent);
        if stale > 0 {
            assert_eq!(stale % 4, 0);
            return;
        }
    }
    panic!("no drain saw a step");
}

/// The watermark of a socket is the minimum over its readers: a group
/// reader that has not drained yet holds it at zero while the main reader
/// has moved on.
#[test]
fn watermark_is_the_minimum_over_main_and_group_readers() {
    // A long period, so the group reader's first drain is far away.
    let batch = BatchSpec {
        period: Duration::from_millis(200),
        guard: Duration::from_micros(200),
    };
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut net = UdpNet::new(Arc::clone(&clock), loopback(), Waker::noop().clone());
    let socket = net.bind(&spec(Some(batch))).unwrap();
    let main = drained_past(&net, socket, Instant::ZERO);
    net.join(socket, Ipv4Addr::new(239, 69, 1, 1)).unwrap();
    assert_eq!(net.drained_until(socket), Some(Instant::ZERO));
    let both = drained_past(&net, socket, main);
    assert!(net.reader_stats(socket).unwrap().receive_buffer > 0);
    net.leave(socket, Ipv4Addr::new(239, 69, 1, 1)).unwrap();
    assert!(net.drained_until(socket).unwrap() >= both);
}
