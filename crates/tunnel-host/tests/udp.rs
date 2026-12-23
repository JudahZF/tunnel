//! The production network and runner on the loopback interface: real
//! sockets, reader threads, wake-ups and software timestamps.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use tunnel_host::clock::{Clock, SystemClock};
use tunnel_host::driver::{Driver, DriverClass};
use tunnel_host::net::udp::UdpNet;
use tunnel_host::net::{BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Net, NetError, SocketId};
use tunnel_host::runtime::thread::ThreadRuntime;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_types::{Dscp, Instant, Interface, Path};

fn loopback() -> Interfaces {
    Interfaces {
        a: Interface {
            address: Ipv4Addr::LOCALHOST,
            prefix: 8,
        },
        b: None,
    }
}

fn spec(wake: bool) -> BindSpec {
    BindSpec {
        at: BindAt::Path(Path::A),
        port: 0,
        dscp: Dscp::EF,
        multicast_ttl: NonZeroU8::MIN,
        dont_fragment: true,
        wake,
        precise: false,
        batch: None,
    }
}

/// Sends every datagram back to its sender. It has no deadline: it runs
/// only when an arrival wakes it.
struct Echo {
    socket: SocketId,
}

impl Driver for Echo {
    fn poll(&mut self, _now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let mut buf = [0; MAX_DATAGRAM];
        while let Ok(Some(received)) = net.recv(self.socket, &mut buf) {
            let _ = net.send(self.socket, received.from, &buf[..received.len]);
        }
        None
    }
}

/// [PROF-13], [PROF-34]: a datagram wakes the parked driver thread, the
/// reply comes back through the reader thread's ring with a receive
/// timestamp after the send timestamp on the same monotonic clock, and the
/// net refuses datagrams above the MTU. Dropping the runtime joins its
/// threads.
#[test]
fn datagrams_wake_drivers_and_carry_timestamps() {
    let mut runtime = ThreadRuntime::new(loopback());
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "echo",
            class: DriverClass::Normal,
        })
        .unwrap();
    let socket = worker.net.bind(&spec(true)).unwrap();
    let echo: SocketAddrV4 = worker.net.local_addr(socket).unwrap();
    assert_eq!(*echo.ip(), Ipv4Addr::LOCALHOST);
    runtime.start(worker, Box::new(Echo { socket })).unwrap();

    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut net = UdpNet::new(Arc::clone(&clock), loopback(), Waker::noop().clone());
    let mine = net.bind(&spec(false)).unwrap();
    assert!(matches!(
        net.send(mine, echo, &[0; MAX_DATAGRAM + 1]),
        Err(NetError::TooLong(_))
    ));
    let sent = net.send(mine, echo, b"ping").unwrap();

    let mut buf = [0; MAX_DATAGRAM];
    let received = (0..2_000)
        .find_map(|_| {
            let received = net.recv(mine, &mut buf).unwrap();
            if received.is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            received
        })
        .expect("the echo");
    assert_eq!(&buf[..received.len], b"ping");
    assert_eq!(received.from, echo);
    assert_eq!(received.path, Some(Path::A));
    assert!(received.at > sent);
    assert!(received.at <= clock.now());
    drop(runtime);
}

/// [WIRE-01], [WIRE-03]: a media socket may send a run of datagrams with one
/// system call, but each one arrives as a datagram of its own, unchanged and
/// in order: across a change of length or address, more datagrams than one
/// call can carry, and an address that the OS refuses (counted per
/// datagram).
#[test]
fn runs_arrive_as_the_same_datagrams() {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut net = UdpNet::new(clock, loopback(), Waker::noop().clone());
    let sender = net.bind(&spec(false)).unwrap();
    let receivers = [(); 2].map(|()| {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
    });
    let to = receivers.each_ref().map(|receiver| {
        let port = receiver.local_addr().unwrap().port();
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
    });
    // (receiver, length): full, shorter (ends its run), longer, empty.
    let mut plan = vec![(0, 700), (0, 700), (0, 100), (0, 100), (0, 700)];
    plan.extend([(1, 700), (1, 700), (0, 0), (0, 9), (0, MAX_DATAGRAM)]);
    plan.extend([(1, 40); 100]);
    plan.extend([(0, MAX_DATAGRAM); 50]);
    let datagram = |index: usize, len: usize| -> Vec<u8> {
        (0..len)
            .map(|at| u8::try_from((index * 7 + at) % 251).unwrap())
            .collect()
    };
    for (index, &(receiver, len)) in plan.iter().enumerate() {
        net.send_in_run(sender, to[receiver], &datagram(index, len))
            .unwrap();
    }
    assert_eq!(net.flush(sender), 0);
    assert_eq!(net.flush(sender), 0, "nothing is held after a flush");
    for (index, &(receiver, len)) in plan.iter().enumerate() {
        let mut buf = [0; 2 * MAX_DATAGRAM];
        let received = receivers[receiver].recv(&mut buf).unwrap();
        assert_eq!(buf[..received], datagram(index, len), "datagram {index}");
    }

    assert!(matches!(
        net.send_in_run(sender, to[0], &[0; MAX_DATAGRAM + 1]),
        Err(NetError::TooLong(_))
    ));
    // The socket may not broadcast.
    let refused = SocketAddrV4::new(Ipv4Addr::BROADCAST, 9);
    for _ in 0..3 {
        net.send_in_run(sender, refused, &[1; 40]).unwrap();
    }
    net.send_in_run(sender, to[0], &[2; 40]).unwrap();
    assert_eq!(net.flush(sender), 3);
    assert_eq!(receivers[0].recv(&mut [0; 64]).unwrap(), 40);
}
