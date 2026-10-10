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
