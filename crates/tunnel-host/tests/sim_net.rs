//! The simulated network and scheduler: impairments repeat with the seed,
//! and the delivery model follows the rules that the data plane depends
//! on (subnet-scoped multicast, link down, filters, exact timestamps).

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use tunnel_host::driver::{Driver, DriverClass};
use tunnel_host::net::sim::{
    HostClock, HostId, HostSpec, Impairment, SimHost, SimNetStats, Verdict,
};
use tunnel_host::net::{BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Net, SocketId};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_types::{Dscp, Instant, Interface, Path};

const PORT: u16 = 6000;

fn interfaces(last: u8) -> Interfaces {
    Interfaces {
        a: Interface {
            address: Ipv4Addr::new(10, 0, 0, last),
            prefix: 24,
        },
        b: None,
    }
}

fn spec(port: u16, wake: bool) -> BindSpec {
    BindSpec {
        at: BindAt::Path(Path::A),
        port,
        dscp: Dscp::AF41,
        multicast_ttl: NonZeroU8::MIN,
        dont_fragment: true,
        wake,
        precise: false,
        batch: None,
    }
}

/// Sends a numbered datagram to `to` every `every`, `count` times.
struct Sender {
    socket: SocketId,
    to: SocketAddrV4,
    every: Duration,
    due: Option<Instant>,
    sent: u32,
    count: u32,
}

impl Driver for Sender {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let due = *self.due.get_or_insert(now);
        if now >= due && self.sent < self.count {
            net.send(self.socket, self.to, &self.sent.to_be_bytes())
                .unwrap();
            self.sent += 1;
            self.due = Some(due.saturating_add(self.every));
        }
        (self.sent < self.count).then_some(self.due?)
    }
}

/// Records (sequence, receive timestamp) of every datagram.
struct Recorder {
    socket: SocketId,
    log: Arc<Mutex<Vec<(u32, Instant)>>>,
}

impl Driver for Recorder {
    fn poll(&mut self, _now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let mut buf = [0; MAX_DATAGRAM];
        while let Some(received) = net.recv(self.socket, &mut buf).unwrap() {
            let sequence = u32::from_be_bytes(buf[..4].try_into().unwrap());
            self.log.lock().unwrap().push((sequence, received.at));
        }
        None
    }
}

fn add_host(scheduler: &Scheduler, last: u8, clock: HostClock) -> HostId {
    scheduler.net().add_host(HostSpec {
        name: format!("host {last}"),
        interfaces: interfaces(last),
        clock,
    })
}

/// Runs 2 000 datagrams through an impaired link and returns what arrived.
fn impaired_run(seed: u64) -> (Vec<(u32, Instant)>, SimNetStats) {
    let mut scheduler = Scheduler::new(seed);
    let a = add_host(&scheduler, 1, HostClock::default());
    let b = add_host(&scheduler, 2, HostClock::default());
    scheduler.net().set_link(
        a,
        b,
        Path::A,
        Impairment {
            latency: Duration::from_micros(100),
            jitter: Duration::from_micros(50),
            loss_ppm: 100_000,
            duplicate_ppm: 50_000,
            reorder_ppm: 50_000,
            reorder_delay: Duration::from_micros(300),
        },
    );
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut runtime = scheduler.host(b);
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "recorder",
            class: DriverClass::Normal,
        })
        .unwrap();
    let socket = worker.net.bind(&spec(PORT, true)).unwrap();
    let recorder = Recorder {
        socket,
        log: Arc::clone(&log),
    };
    runtime.start(worker, Box::new(recorder)).unwrap();

    let mut runtime = scheduler.host(a);
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "sender",
            class: DriverClass::Normal,
        })
        .unwrap();
    let socket = worker.net.bind(&spec(0, false)).unwrap();
    let sender = Sender {
        socket,
        to: SocketAddrV4::new(interfaces(2).a.address, PORT),
        every: Duration::from_micros(10),
        due: None,
        sent: 0,
        count: 2_000,
    };
    runtime.start(worker, Box::new(sender)).unwrap();

    scheduler.run_for(Duration::from_millis(50));
    let arrivals = log.lock().unwrap().clone();
    (arrivals, scheduler.net().stats())
}

/// The same seed gives the same arrivals to the nanosecond; another seed
/// gives others. Loss, duplication and reordering show up at about their
/// rates, and every copy is accounted for.
#[test]
fn impairments_repeat_with_the_seed() {
    let (first, stats) = impaired_run(7);
    let (again, stats_again) = impaired_run(7);
    let (other, _) = impaired_run(8);
    assert_eq!(first, again);
    assert_eq!(stats, stats_again);
    assert_ne!(first, other);

    assert_eq!(stats.sent, 2_000);
    assert_eq!(
        stats.delivered + stats.dropped,
        stats.sent + stats.duplicated
    );
    // 10 % loss, 5 % duplication: about 1 890 copies.
    assert!(
        (1_750..2_050).contains(&first.len()),
        "{} arrivals",
        first.len()
    );
    assert!((50..160).contains(&stats.duplicated));
    let reordered = first
        .windows(2)
        .filter(|pair| pair[1].0 < pair[0].0)
        .count();
    assert!(reordered > 20, "{reordered} reordered");
    // Latency plus at most jitter and the reorder delay.
    for (sequence, at) in &first {
        let sent = u64::from(*sequence) * 10_000;
        let delay = at.as_nanos() - sent;
        assert!(
            (100_000..=450_000).contains(&delay),
            "{sequence}: {delay} ns"
        );
    }
}

/// Unicast reaches the bound socket; multicast reaches the sockets that
/// joined, in the sender's subnet only and not the sender; a down link
/// carries nothing and reports down; a filter drops before the link.
/// Receive timestamps are exact in the receiver's drifting clock.
#[test]
fn delivery_rules() {
    let mut scheduler = Scheduler::new(1);
    let drift = HostClock {
        offset: Duration::from_secs(3),
        drift_ppb: 100_000,
        ..HostClock::default()
    };
    let hosts = [
        add_host(&scheduler, 1, HostClock::default()),
        add_host(&scheduler, 2, drift),
        add_host(&scheduler, 3, HostClock::default()),
    ];
    let outsider = scheduler.net().add_host(HostSpec {
        name: String::from("other subnet"),
        interfaces: Interfaces {
            a: Interface {
                address: Ipv4Addr::new(10, 0, 1, 4),
                prefix: 24,
            },
            b: None,
        },
        clock: HostClock::default(),
    });
    let net = scheduler.net().clone();
    let group = Ipv4Addr::new(239, 1, 2, 3);
    let mut views: Vec<_> = hosts
        .iter()
        .chain([&outsider])
        .map(|&host| net.view(host, Waker::noop().clone()))
        .collect();
    let sockets: Vec<_> = views
        .iter_mut()
        .map(|view| {
            let socket = view.bind(&spec(PORT, false)).unwrap();
            view.join(socket, group).unwrap();
            socket
        })
        .collect();
    let mut buf = [0; MAX_DATAGRAM];
    let mut drain = |views: &mut Vec<_>, index: usize| {
        let view: &mut SimHost = &mut views[index];
        std::iter::from_fn(|| view.recv(sockets[index], &mut buf).unwrap()).collect::<Vec<_>>()
    };

    // Multicast from host 0: hosts 1 and 2 only.
    views[0]
        .send(sockets[0], SocketAddrV4::new(group, PORT), b"m")
        .unwrap();
    scheduler.run_for(Duration::from_millis(1));
    let counts: Vec<_> = (0..4).map(|index| drain(&mut views, index).len()).collect();
    assert_eq!(counts, [0, 1, 1, 0]);

    // Unicast to host 1 at 1 ms + 20 µs of virtual time: its clock reads
    // 3 s + 1.02 ms × (1 + 10⁻⁴).
    let to_b = SocketAddrV4::new(interfaces(2).a.address, PORT);
    views[0].send(sockets[0], to_b, b"u").unwrap();
    scheduler.run_for(Duration::from_millis(1));
    let received = drain(&mut views, 1);
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].at, Instant::from_nanos(3_001_020_102));
    assert_eq!(
        received[0].from,
        SocketAddrV4::new(interfaces(1).a.address, PORT)
    );

    // A down link drops in and out, and reports down.
    net.set_link_up(hosts[1], Path::A, false);
    assert!(!views[1].link_up(Path::A));
    views[0].send(sockets[0], to_b, b"x").unwrap();
    views[1]
        .send(
            sockets[1],
            SocketAddrV4::new(interfaces(3).a.address, PORT),
            b"y",
        )
        .unwrap();
    scheduler.run_for(Duration::from_millis(1));
    assert!(drain(&mut views, 1).is_empty());
    assert!(drain(&mut views, 2).is_empty());
    net.set_link_up(hosts[1], Path::A, true);

    // A filter sees the packet before the link.
    net.set_filter(Some(Box::new(|packet| {
        if packet.bytes == b"drop" {
            Verdict::Drop
        } else {
            Verdict::Deliver
        }
    })));
    views[0].send(sockets[0], to_b, b"drop").unwrap();
    views[0].send(sockets[0], to_b, b"keep").unwrap();
    scheduler.run_for(Duration::from_millis(1));
    assert_eq!(drain(&mut views, 1).len(), 1);
}
