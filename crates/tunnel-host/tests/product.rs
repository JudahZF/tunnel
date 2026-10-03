//! The product driver on the simulated network: commit-time activation, the
//! lookup round trip through the control driver, the port's handles, and
//! release.

mod common;

use std::net::SocketAddrV4;
use std::task::Waker;
use std::time::Duration;

use common::{SYSTEM, address, device_id, key};
use tunnel_host::config::Ports;
use tunnel_host::driver::DriverClass;
use tunnel_host::net::Interfaces;
use tunnel_host::net::sim::{HostClock, HostSpec};
use tunnel_host::product::driver::ProductDriver;
use tunnel_host::product::messages::{
    self, Lookup, ProductCommand, ProductControlEnds, ProductEvent,
};
use tunnel_host::product::port::ProductPort;
use tunnel_host::ptp_clock::PtpClockWriter;
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_product::{
    Config, FailureReason, LaneKey, Location, LookupResult, MessageHandle, Namespace, SendError,
};
use tunnel_types::{Dscp, EndpointId, Instant, Interface, MediaTime, PtpTimestamp, SampleRate};

const RATE: SampleRate = SampleRate::Hz48000;

/// A product driver on host `n`, with a valid PTP clock at TAI 1.79 × 10⁹ s.
fn device(scheduler: &mut Scheduler, n: u8) -> (ProductControlEnds, ProductPort, PtpClockWriter) {
    let host = scheduler.net().add_host(HostSpec {
        name: format!("product {n}"),
        interfaces: Interfaces {
            a: Interface {
                address: address(n),
                prefix: 24,
            },
            b: None,
        },
        clock: HostClock::default(),
    });
    let mut writer = PtpClockWriter::new();
    writer.set_time(Instant::ZERO, PtpTimestamp::new(1_790_000_000, 0).unwrap());
    writer.set_valid(true);
    let mut runtime = scheduler.host(host);
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "tunnel-product",
            class: DriverClass::Normal,
        })
        .unwrap();
    let (control, ends, port) = messages::wire(worker.waker.clone(), Waker::noop().clone());
    let random = runtime.random();
    let driver = ProductDriver::new(
        &mut worker.net,
        Ports::default().product,
        ends,
        writer.reader(),
        random,
    )
    .unwrap();
    runtime.start(worker, Box::new(driver)).unwrap();
    (control, port, writer)
}

/// Adoption of device `n`, as the control driver does it: a new channel,
/// then `endpoint` active from `at`.
fn adopt(control: &ProductControlEnds, n: u8, endpoint: EndpointId, at: MediaTime) {
    let commands = [
        ProductCommand::Start {
            config: Config::new(key(), SYSTEM, device_id(n)),
            dscp: Dscp::CS0,
            rate: RATE,
        },
        ProductCommand::SetEndpointActive {
            endpoint,
            active: true,
            at,
        },
    ];
    for command in commands {
        assert!(control.commands.send(command));
    }
}

fn events(port: &mut ProductPort) -> Vec<ProductEvent> {
    std::iter::from_fn(|| port.poll_event()).collect()
}

/// [PROD-05], [PROD-35], [PROD-40], [PROD-46]: a send before adoption or
/// before the endpoint's commit time is rejected; after it, the driver asks
/// the control driver for the location, delivers the message to the other
/// device's handler, and reports delivery with the port's handle. Release
/// fails what is in flight with `released`.
#[test]
fn messages_flow_between_ports() {
    let mut scheduler = Scheduler::new(31);
    let (mut sender, mut sender_port, _sender_clock) = device(&mut scheduler, 1);
    let (receiver, mut receiver_port, _receiver_clock) = device(&mut scheduler, 2);
    let (from, to, absent) = (
        EndpointId([0x11; 16]),
        EndpointId([0x22; 16]),
        EndpointId([0x33; 16]),
    );
    let lane = LaneKey {
        source: from,
        destination: to,
        namespace: Namespace::LAMBDA,
        number: 7,
    };
    let run = |scheduler: &mut Scheduler| scheduler.run_for(Duration::from_millis(20));

    // Not adopted: rejected at once.
    assert_eq!(sender_port.send(lane, b"early".to_vec()), MessageHandle(0));
    run(&mut scheduler);
    assert_eq!(
        events(&mut sender_port),
        [ProductEvent::Rejected {
            handle: MessageHandle(0),
            reason: SendError::NotActive
        }]
    );

    // Adopted. The source endpoint is active from T, 1 s ahead.
    adopt(
        &sender,
        1,
        from,
        MediaTime(1_790_000_001 * u64::from(RATE.hz())),
    );
    adopt(&receiver, 2, to, MediaTime(0));
    receiver_port.register(to, Namespace::LAMBDA).unwrap();
    run(&mut scheduler);
    sender_port.send(lane, b"before T".to_vec());
    run(&mut scheduler);
    assert!(matches!(
        events(&mut sender_port).as_slice(),
        [ProductEvent::Rejected {
            reason: SendError::NotActive,
            ..
        }]
    ));

    scheduler.run_until(Instant::from_nanos(1_000_000_000));
    let handle = sender_port.send(lane, b"hello".to_vec());
    run(&mut scheduler);
    assert_eq!(sender.lookups.try_recv(), Some(Lookup { endpoint: to }));
    let location = Location {
        host: device_id(2),
        addr: SocketAddrV4::new(address(2), Ports::default().product),
    };
    assert!(sender.commands.send(ProductCommand::LookupResult {
        endpoint: to,
        result: LookupResult::Found(location),
    }));
    run(&mut scheduler);
    let ready = events(&mut receiver_port);
    let [
        ProductEvent::Ready {
            lane: got,
            session,
            sequence,
            message,
            ..
        },
    ] = ready.as_slice()
    else {
        panic!("one message: {ready:?}");
    };
    assert_eq!((*got, message.as_slice()), (lane, &b"hello"[..]));
    receiver_port.take(lane, *session, *sequence);
    run(&mut scheduler);
    assert_eq!(events(&mut sender_port), [ProductEvent::Delivered(handle)]);

    // A message whose lookup never answers is in flight at release.
    let pending = sender_port.send(
        LaneKey {
            destination: absent,
            ..lane
        },
        b"never".to_vec(),
    );
    run(&mut scheduler);
    assert!(sender.commands.send(ProductCommand::Stop));
    run(&mut scheduler);
    assert_eq!(
        events(&mut sender_port),
        [ProductEvent::Failed {
            handle: pending,
            reason: FailureReason::Released
        }]
    );
}
