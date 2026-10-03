//! Scenario tests of the product channel state machine (07 sections 6 to
//! 11), through the public API. Together they cover the cases that the
//! `product-channel` trace vectors must include (vectors/README.md section
//! 3.7): loss, reorder and duplicates; every timeout to give-up; each error
//! code; `not-here` with relocation; a session change; a datagram of the
//! previous session; a base jump; backpressure.

use std::net::{Ipv4Addr, SocketAddrV4};

use tunnel_product::{
    AckBody, Body, Config, DataBody, Datagram, DropCounters, Envelope, ErrorBody, FailureReason,
    HandlerError, LaneKey, Location, LookupResult, MessageHandle, Namespace, Output, Partial,
    ProductChannel, SendError, SessionId, open,
};
use tunnel_types::{DeviceId, EndpointId, Instant, SystemId, SystemKey};

const SYSTEM: SystemId = SystemId([
    0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f,
]);

const fn endpoint(last: u8) -> EndpointId {
    EndpointId([
        0x01, 0x92, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, last,
    ])
}

const EA: EndpointId = endpoint(0x0a);
const EA2: EndpointId = endpoint(0xa2);
const EB: EndpointId = endpoint(0x0b);
const EC: EndpointId = endpoint(0x0c);

/// A device that hosts one endpoint.
struct Node {
    device: DeviceId,
    addr: SocketAddrV4,
    endpoint: EndpointId,
}

const A: Node = Node {
    device: DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]),
    addr: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5142),
    endpoint: EA,
};
const B: Node = Node {
    device: DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x02]),
    addr: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 11), 5142),
    endpoint: EB,
};
/// The standby host of endpoint EB.
const B2: Node = Node {
    device: DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x03]),
    addr: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 12), 5142),
    endpoint: EB,
};

type Machine = ProductChannel<Box<dyn FnMut() -> SessionId>>;

fn key() -> SystemKey {
    SystemKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()))
}

fn ms(millis: u64) -> Instant {
    Instant::from_micros(millis * 1000)
}

fn location(node: &Node) -> Location {
    Location {
        host: node.device,
        addr: node.addr,
    }
}

/// The lane from EA to EB, lane number 7.
fn lane(namespace: Namespace) -> LaneKey {
    LaneKey {
        source: EA,
        destination: EB,
        namespace,
        number: 7,
    }
}

fn session(id: u64) -> SessionId {
    SessionId::new(id).unwrap()
}

/// A device with `node.endpoint` active. Its random source gives the
/// sessions `first`, `first + 1` and so on.
fn machine_with(config: Config, node: &Node, first: u64) -> Machine {
    let mut next = first;
    let random: Box<dyn FnMut() -> SessionId> = Box::new(move || {
        next += 1;
        session(next - 1)
    });
    let mut machine = ProductChannel::new(config, random);
    machine.set_endpoint_active(node.endpoint, true);
    machine
}

fn machine(node: &Node, first: u64) -> Machine {
    machine_with(Config::new(key(), SYSTEM, node.device), node, first)
}

fn drain(machine: &mut Machine) -> Vec<Output> {
    std::iter::from_fn(|| machine.poll_output()).collect()
}

fn datagrams(outputs: &[Output]) -> Vec<Vec<u8>> {
    outputs
        .iter()
        .filter_map(|output| match output {
            Output::Transmit { datagram, .. } => Some(datagram.clone()),
            _ => None,
        })
        .collect()
}

/// An output with the datagram decoded, for compact assertions.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Data {
        to: SocketAddrV4,
        session: u64,
        sequence: u64,
        base: u64,
        index: u64,
    },
    Ack {
        to: SocketAddrV4,
        session: u64,
        next: u64,
        partial: Vec<(u64, u64)>,
    },
    Error {
        to: SocketAddrV4,
        session: u64,
        sequence: u64,
        code: u64,
    },
    Lookup(EndpointId),
    Delivered(u64),
    Failed(u64, FailureReason),
    Ready {
        lane: LaneKey,
        session: u64,
        sequence: u64,
        session_start: bool,
        message: Vec<u8>,
    },
}

fn seen(outputs: &[Output]) -> Vec<Seen> {
    outputs
        .iter()
        .map(|output| match output {
            Output::Transmit { to, datagram } => {
                let to = *to;
                match open(datagram, &key(), SYSTEM).unwrap().body().unwrap() {
                    Body::Data(data) => Seen::Data {
                        to,
                        session: data.session.get(),
                        sequence: data.sequence,
                        base: data.base,
                        index: data.index,
                    },
                    Body::Ack(ack) => Seen::Ack {
                        to,
                        session: ack.session.get(),
                        next: ack.next,
                        partial: ack
                            .partial
                            .iter()
                            .map(|entry| (entry.sequence, entry.received))
                            .collect(),
                    },
                    Body::Error(error) => Seen::Error {
                        to,
                        session: error.session.map_or(0, SessionId::get),
                        sequence: error.sequence,
                        code: error.code,
                    },
                }
            }
            Output::Lookup { endpoint } => Seen::Lookup(*endpoint),
            Output::Delivered { handle } => Seen::Delivered(handle.0),
            Output::Failed { handle, reason } => Seen::Failed(handle.0, *reason),
            Output::Ready {
                lane,
                session,
                sequence,
                session_start,
                message,
            } => Seen::Ready {
                lane: *lane,
                session: session.get(),
                sequence: *sequence,
                session_start: *session_start,
                message: message.clone(),
            },
        })
        .collect()
}

fn step(machine: &mut Machine) -> Vec<Seen> {
    seen(&drain(machine))
}

/// Gives `machine` one datagram from A at `at` ms.
fn receive(machine: &mut Machine, datagram: &[u8], at: u64) -> Vec<Seen> {
    machine.handle_datagram(A.addr, datagram, ms(at));
    step(machine)
}

fn data_seen(to: &Node, session: u64, sequence: u64, base: u64, index: u64) -> Seen {
    Seen::Data {
        to: to.addr,
        session,
        sequence,
        base,
        index,
    }
}

fn ack_seen(to: &Node, session: u64, next: u64, partial: &[(u64, u64)]) -> Seen {
    Seen::Ack {
        to: to.addr,
        session,
        next,
        partial: partial.to_vec(),
    }
}

fn error_seen(to: &Node, session: u64, sequence: u64, code: u64) -> Seen {
    Seen::Error {
        to: to.addr,
        session,
        sequence,
        code,
    }
}

/// Seals a datagram that `sender` sends on `lane`.
fn seal(sender: &Node, lane: LaneKey, body: Body<'_>) -> Vec<u8> {
    let envelope = Envelope {
        system: SYSTEM,
        sender: sender.device,
        lane,
    };
    Datagram { envelope, body }.seal(&key())
}

/// Data from A.
fn data(
    lane: LaneKey,
    session: u64,
    sequence: u64,
    base: u64,
    message: &[u8],
    index: usize,
) -> Vec<u8> {
    let body = DataBody::new(self::session(session), sequence, base, message, index).unwrap();
    seal(&A, lane, Body::Data(body))
}

/// An ack from B.
fn ack(lane: LaneKey, session: u64, next: u64, partial: &[(u64, u64)]) -> Vec<u8> {
    let partial = partial
        .iter()
        .map(|&(sequence, received)| Partial { sequence, received })
        .collect();
    let body = AckBody {
        session: self::session(session),
        next,
        partial,
    };
    seal(&B, lane, Body::Ack(body))
}

/// An error from B.
fn error(lane: LaneKey, session: u64, code: u64) -> Vec<u8> {
    let body = ErrorBody {
        session: SessionId::new(session),
        sequence: 0,
        code,
    };
    seal(&B, lane, Body::Error(body))
}

/// Gives each datagram to `machine`, and has the product take each ready
/// message at once. Returns the datagrams that `machine` transmits. Appends
/// every other output to `log`.
fn feed(
    machine: &mut Machine,
    from: SocketAddrV4,
    datagrams: Vec<Vec<u8>>,
    now: Instant,
    log: &mut Vec<Output>,
) -> Vec<Vec<u8>> {
    let mut sent = Vec::new();
    for datagram in datagrams {
        machine.handle_datagram(from, &datagram, now);
        while let Some(output) = machine.poll_output() {
            match output {
                Output::Transmit { datagram, .. } => sent.push(datagram),
                Output::Ready {
                    lane,
                    session,
                    sequence,
                    ..
                } => {
                    machine.take(lane, session, sequence, now);
                    log.push(output);
                }
                other => log.push(other),
            }
        }
    }
    sent
}

/// [PROD-45] echo, [PROD-44] handler override, [PROD-36] session start,
/// [PROD-24] delivered, [PROD-04] reply address, [PROD-09] envelope.
#[test]
fn echo_round_trip() {
    let mut a = machine(&A, 100);
    let mut b = machine(&B, 200);
    // A test tool reads the echo replies.
    a.register_handler(EA, Namespace::TEST).unwrap();
    let outward = lane(Namespace::TEST);
    // The reply goes back on lane number n + 32 768.
    let back = LaneKey {
        number: 7 + 32_768,
        ..outward.reverse()
    };
    assert_eq!(outward.echo_reply(), Some(back));

    assert_eq!(
        a.send(outward, b"ping".to_vec(), ms(0)),
        Ok(MessageHandle(0))
    );
    assert_eq!(step(&mut a), [Seen::Lookup(EB)]);
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    let out = drain(&mut a);
    let [Output::Transmit { to, datagram }] = out.as_slice() else {
        panic!("one datagram expected: {out:?}");
    };
    assert_eq!(*to, B.addr);
    let opened = open(datagram, &key(), SYSTEM).unwrap();
    let expected_envelope = Envelope {
        system: SYSTEM,
        sender: A.device,
        lane: outward,
    };
    assert_eq!(opened.envelope, expected_envelope);
    let body = DataBody::new(session(100), 0, 0, b"ping", 0).unwrap();
    assert_eq!(opened.body(), Ok(Body::Data(body)));

    b.handle_datagram(A.addr, datagram, ms(1));
    let to_a = drain(&mut b);
    assert_eq!(seen(&to_a), [ack_seen(&A, 100, 1, &[]), Seen::Lookup(EA)]);
    b.handle_lookup(EA, LookupResult::Found(location(&A)), ms(1));
    let echo = drain(&mut b);
    assert_eq!(seen(&echo), [data_seen(&A, 200, 0, 0, 0)]);

    a.handle_datagram(B.addr, &datagrams(&to_a)[0], ms(2));
    assert_eq!(step(&mut a), [Seen::Delivered(0)]);
    a.handle_datagram(B.addr, &datagrams(&echo)[0], ms(2));
    let ready = Seen::Ready {
        lane: back,
        session: 200,
        sequence: 0,
        session_start: true,
        message: b"ping".to_vec(),
    };
    assert_eq!(step(&mut a), [ready, ack_seen(&B, 200, 0, &[(0, 1)])]);
    a.take(back, session(200), 0, ms(3));
    let to_b = drain(&mut a);
    assert_eq!(seen(&to_b), [ack_seen(&B, 200, 1, &[])]);

    // The echo handler gets no report.
    b.handle_datagram(A.addr, &datagrams(&to_b)[0], ms(4));
    assert_eq!(step(&mut b), []);
}

/// [PROD-45]: the built-in echo takes a message on an echo reply lane
/// (lane number 32 768 or above) and sends nothing back, so two devices
/// never echo one message back and forth.
#[test]
fn echo_reply_gets_no_echo() {
    let mut b = machine(&B, 200);
    let reply = LaneKey {
        number: 32_768,
        ..lane(Namespace::TEST)
    };
    assert_eq!(reply.echo_reply(), None);
    b.handle_datagram(A.addr, &data(reply, 100, 0, 0, b"pong", 0), ms(0));
    assert_eq!(step(&mut b), [ack_seen(&A, 100, 1, &[])]);
    assert_eq!(b.next_deadline(), Some(ms(60_000)));
}

/// One run of a lane through loss, reorder and duplicates ([PROD-24],
/// [PROD-27], [PROD-33], [PROD-36], [PROD-38]). Returns the sender and
/// receiver outputs other than datagrams.
fn lossy_run() -> (Vec<Output>, Vec<Output>) {
    let mut a = machine(&A, 100);
    let mut b = machine(&B, 200);
    b.register_handler(EB, Namespace::LAMBDA).unwrap();
    let (mut sender_log, mut receiver_log) = (Vec::new(), Vec::new());

    // Fragments: 1, 1, 2, 3 and 1.
    for length in [0, 1, 1500, 3000, 10] {
        let message = (0..length)
            .map(|i| u8::try_from(i % 256).unwrap())
            .collect();
        a.send(lane(Namespace::LAMBDA), message, ms(0)).unwrap();
    }
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    let mut first = datagrams(&drain(&mut a));
    assert_eq!(first.len(), 8);

    // Lose fragment 0 of message 2, reverse the order, and repeat the first.
    first.remove(2);
    let repeat = first[0].clone();
    first.reverse();
    first.push(repeat);
    let acks = feed(&mut b, A.addr, first, ms(1), &mut receiver_log);
    feed(&mut a, B.addr, acks, ms(2), &mut sender_log);

    // Run the timers until every message is delivered.
    while let Some(deadline) = a.next_deadline().filter(|&deadline| deadline < ms(10_000)) {
        a.handle_timer(deadline);
        let again = datagrams(&drain(&mut a));
        let acks = feed(&mut b, A.addr, again, deadline, &mut receiver_log);
        feed(&mut a, B.addr, acks, deadline, &mut sender_log);
    }
    (sender_log, receiver_log)
}

#[test]
fn loss_reorder_and_duplicates() {
    let (sender_log, receiver_log) = lossy_run();
    let delivered: Vec<Seen> = (0..5).map(Seen::Delivered).collect();
    assert_eq!(seen(&sender_log), delivered);
    let ready: Vec<(bool, usize)> = receiver_log
        .iter()
        .map(|output| match output {
            Output::Ready {
                session_start,
                message,
                ..
            } => (*session_start, message.len()),
            other => panic!("unexpected output {other:?}"),
        })
        .collect();
    assert_eq!(
        ready,
        [
            (true, 0),
            (false, 1),
            (false, 1500),
            (false, 3000),
            (false, 10)
        ]
    );
    let Output::Ready { message, .. } = &receiver_log[3] else {
        unreachable!()
    };
    assert!(
        message
            .iter()
            .enumerate()
            .all(|(i, &byte)| usize::from(byte) == i % 256)
    );

    // [PROD-47]: the same inputs give the same outputs.
    assert_eq!(lossy_run(), (sender_log, receiver_log));
}

/// [PROD-26], [PROD-27], [PROD-42], [PROD-30], [PROD-41], [PROD-23]:
/// retransmission at 50, 100, 200, 400, 800, 800 and 800 ms, a new lookup
/// at the 2nd timeout, give-up 3 150 ms after the send, then a new session.
#[test]
fn every_timeout_to_give_up() {
    let mut a = machine(&A, 100);
    a.send(lane(Namespace::LAMBDA), b"x".to_vec(), ms(0))
        .unwrap();
    assert_eq!(step(&mut a), [Seen::Lookup(EB)]);
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    let first = datagrams(&drain(&mut a));

    for (count, deadline) in (1..).zip([50, 150, 350, 750, 1550, 2350]) {
        assert_eq!(a.next_deadline(), Some(ms(deadline)), "timeout {count}");
        a.handle_timer(ms(deadline));
        let out = drain(&mut a);
        assert_eq!(datagrams(&out), first, "same datagram again");
        if count == 2 {
            assert_eq!(seen(&out[1..]), [Seen::Lookup(EB)]);
            // The registry gives the same location: nothing changes.
            a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(deadline));
            assert_eq!(step(&mut a), []);
        } else {
            assert_eq!(out.len(), 1);
        }
    }
    assert_eq!(a.next_deadline(), Some(ms(3150)));
    a.handle_timer(ms(3150));
    assert_eq!(step(&mut a), [Seen::Failed(0, FailureReason::Timeout)]);
    // The timeout invalidated the location, and the lane is closed.
    assert_eq!(a.next_deadline(), None);

    a.send(lane(Namespace::LAMBDA), b"y".to_vec(), ms(3200))
        .unwrap();
    assert_eq!(step(&mut a), [Seen::Lookup(EB)]);
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(3200));
    assert_eq!(step(&mut a), [data_seen(&B, 101, 0, 0, 0)]);
}

/// [PROD-28], [PROD-16], [PROD-25], [PROD-30]: each error code at the
/// sender.
#[test]
fn sender_error_codes() {
    let mut a = machine(&A, 100);
    let lambda = lane(Namespace::LAMBDA);
    a.send(lambda, b"m0".to_vec(), ms(0)).unwrap();
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    assert_eq!(
        step(&mut a),
        [Seen::Lookup(EB), data_seen(&B, 100, 0, 0, 0)]
    );

    // no-resources: no change, the timer continues.
    a.handle_datagram(B.addr, &error(lambda, 100, 4), ms(10));
    assert_eq!(step(&mut a), []);
    assert_eq!(a.next_deadline(), Some(ms(50)));
    // An error of another session is ignored.
    a.handle_datagram(B.addr, &error(lambda, 999, 3), ms(20));
    assert_eq!(step(&mut a), []);
    a.handle_timer(ms(50));
    assert_eq!(step(&mut a), [data_seen(&B, 100, 0, 0, 0)]);

    // malformed ends the lane.
    a.handle_datagram(B.addr, &error(lambda, 100, 3), ms(60));
    assert_eq!(step(&mut a), [Seen::Failed(0, FailureReason::Malformed)]);

    // The next message starts session 101, at the cached location.
    a.send(lambda, b"m1".to_vec(), ms(70)).unwrap();
    assert_eq!(step(&mut a), [data_seen(&B, 101, 0, 0, 0)]);
    // An unknown code counts as malformed.
    a.handle_datagram(B.addr, &error(lambda, 101, 99), ms(80));
    assert_eq!(step(&mut a), [Seen::Failed(1, FailureReason::Malformed)]);

    a.send(lambda, b"m2".to_vec(), ms(90)).unwrap();
    assert_eq!(step(&mut a), [data_seen(&B, 102, 0, 0, 0)]);
    a.handle_datagram(B.addr, &error(lambda, 102, 2), ms(100));
    assert_eq!(step(&mut a), [Seen::Failed(2, FailureReason::NoHandler)]);
}

/// [PROD-28], [PROD-29], [PROD-42], [PROD-35] and [PROD-33] step 1: the
/// endpoint moves from B to its standby B2. The lane follows it and B2
/// continues from the base.
#[test]
fn not_here_and_relocation() {
    let mut a = machine(&A, 100);
    let mut b = machine(&B, 200);
    b.register_handler(EB, Namespace::LAMBDA).unwrap();
    let lambda = lane(Namespace::LAMBDA);
    let (mut a_log, mut b_log) = (Vec::new(), Vec::new());

    a.send(lambda, b"m0".to_vec(), ms(0)).unwrap();
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    let d0 = datagrams(&drain(&mut a));
    let acks = feed(&mut b, A.addr, d0, ms(1), &mut b_log);
    feed(&mut a, B.addr, acks, ms(2), &mut a_log);
    assert_eq!(seen(&a_log), [Seen::Delivered(0)]);

    // EB moves away from B. B deletes its receive lane.
    b.set_endpoint_active(EB, false);
    a.send(lambda, b"m1".to_vec(), ms(10)).unwrap();
    let d1 = drain(&mut a);
    assert_eq!(seen(&d1), [data_seen(&B, 100, 1, 1, 0)]);
    b.handle_datagram(A.addr, &datagrams(&d1)[0], ms(11));
    let not_here = drain(&mut b);
    assert_eq!(seen(&not_here), [error_seen(&A, 100, 1, 1)]);
    a.handle_datagram(B.addr, &datagrams(&not_here)[0], ms(12));
    assert_eq!(step(&mut a), [Seen::Lookup(EB)]);

    // The registry still names B: wait for the timer, then send to B again.
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(13));
    assert_eq!(step(&mut a), []);
    assert_eq!(a.next_deadline(), Some(ms(60)));
    a.handle_timer(ms(60));
    let again = drain(&mut a);
    assert_eq!(seen(&again), [data_seen(&B, 100, 1, 1, 0)]);
    b.handle_datagram(A.addr, &datagrams(&again)[0], ms(61));
    a.handle_datagram(B.addr, &datagrams(&drain(&mut b))[0], ms(62));
    assert_eq!(step(&mut a), [Seen::Lookup(EB)]);

    // Now the registry names B2, another host: retransmit at once.
    let mut b2 = machine(&B2, 300);
    b2.register_handler(EB, Namespace::LAMBDA).unwrap();
    a.handle_lookup(EB, LookupResult::Found(location(&B2)), ms(70));
    let moved = drain(&mut a);
    assert_eq!(seen(&moved), [data_seen(&B2, 100, 1, 1, 0)]);

    // B2 has no state for the session, so it starts at the base.
    let mut standby_log = Vec::new();
    let acks = feed(&mut b2, A.addr, datagrams(&moved), ms(71), &mut standby_log);
    let ready = Seen::Ready {
        lane: lambda,
        session: 100,
        sequence: 1,
        session_start: true,
        message: b"m1".to_vec(),
    };
    assert_eq!(seen(&standby_log), [ready]);
    feed(&mut a, B2.addr, acks, ms(72), &mut a_log);
    assert_eq!(seen(&a_log), [Seen::Delivered(0), Seen::Delivered(1)]);
}

/// [PROD-33] steps 1 to 4, [PROD-36], [PROD-37], [PROD-38]: backpressure,
/// a session change, a datagram of the previous session and a base jump at
/// the receiver.
#[test]
fn receiver_sessions_base_and_backpressure() {
    let mut b = machine(&B, 200);
    b.register_handler(EB, Namespace::LAMBDA).unwrap();
    let lambda = lane(Namespace::LAMBDA);
    let ready =
        |(session, sequence): (u64, u64), session_start: bool, message: &[u8]| Seen::Ready {
            lane: lambda,
            session,
            sequence,
            session_start,
            message: message.to_vec(),
        };

    // Backpressure: the product does not take message 0, so message 1 waits
    // and `next` stays at 0.
    assert_eq!(
        receive(&mut b, &data(lambda, 100, 0, 0, b"a", 0), 0),
        [ready((100, 0), true, b"a"), ack_seen(&A, 100, 0, &[(0, 1)])]
    );
    assert_eq!(
        receive(&mut b, &data(lambda, 100, 1, 0, b"b", 0), 1),
        [ack_seen(&A, 100, 0, &[(0, 1), (1, 1)])]
    );
    // A Take must name the given-out message.
    b.take(lambda, session(100), 1, ms(2));
    assert_eq!(step(&mut b), []);
    b.take(lambda, session(100), 0, ms(2));
    assert_eq!(
        step(&mut b),
        [
            ready((100, 1), false, b"b"),
            ack_seen(&A, 100, 1, &[(1, 1)])
        ]
    );
    b.take(lambda, session(100), 1, ms(3));
    assert_eq!(step(&mut b), [ack_seen(&A, 100, 2, &[])]);
    b.take(lambda, session(100), 2, ms(4));
    assert_eq!(step(&mut b), []);

    // Session 101 replaces session 100.
    assert_eq!(
        receive(&mut b, &data(lambda, 101, 0, 0, b"c", 0), 10),
        [ready((101, 0), true, b"c"), ack_seen(&A, 101, 0, &[(0, 1)])]
    );
    b.take(lambda, session(101), 0, ms(11));
    assert_eq!(step(&mut b), [ack_seen(&A, 101, 1, &[])]);
    // A late datagram of session 100 is dropped with no reply.
    assert_eq!(receive(&mut b, &data(lambda, 100, 2, 2, b"d", 0), 12), []);

    // Fragment 0 of a 2-fragment message 1, then a base jump to 5 deletes it.
    let long = vec![7; 1025];
    assert_eq!(
        receive(&mut b, &data(lambda, 101, 1, 1, &long, 0), 20),
        [ack_seen(&A, 101, 1, &[(1, 1)])]
    );
    assert_eq!(
        receive(&mut b, &data(lambda, 101, 5, 5, b"e", 0), 21),
        [ready((101, 5), true, b"e"), ack_seen(&A, 101, 5, &[(5, 1)])]
    );
    // A late Take of a message that the base jump deleted, and a Take of
    // the old session, are ignored.
    b.take(lambda, session(101), 1, ms(21));
    b.take(lambda, session(100), 5, ms(21));
    assert_eq!(step(&mut b), []);
    // Old and out-of-window sequences only get an ack.
    assert_eq!(
        receive(&mut b, &data(lambda, 101, 1, 1, &long, 1), 22),
        [ack_seen(&A, 101, 5, &[(5, 1)])]
    );
    assert_eq!(
        receive(&mut b, &data(lambda, 101, 13, 5, b"f", 0), 23),
        [ack_seen(&A, 101, 5, &[(5, 1)])]
    );
}

/// Builds a datagram from A by hand, for versions, message types and bodies
/// that the encoder does not make.
fn raw(version: u64, lane: LaneKey, message_type: u64, body: &[u8]) -> Vec<u8> {
    let mut encoder = minicbor::Encoder::new(Vec::new());
    let head: Result<_, minicbor::encode::Error<std::convert::Infallible>> = encoder
        .map(9)
        .and_then(|e| e.u8(0)?.u64(version)?.u8(1)?.bytes(&SYSTEM.0))
        .and_then(|e| e.u8(2)?.bytes(&A.device.0)?.u8(3)?.bytes(&lane.source.0))
        .and_then(|e| {
            e.u8(4)?
                .bytes(&lane.destination.0)?
                .u8(5)?
                .u16(lane.namespace.0)
        })
        .and_then(|e| e.u8(6)?.u16(lane.number)?.u8(7)?.u64(message_type)?.u8(8))
        .map(drop);
    head.unwrap();
    let mut datagram = encoder.into_writer();
    datagram.extend_from_slice(body);
    let tag = key().tag(&[&datagram]);
    datagram.extend_from_slice(&tag.0);
    datagram
}

/// [PROD-10], [PROD-15], [PROD-18], [PROD-20], [PROD-33] step 6: the
/// receive errors of CT-PROD-07 that get a reply.
#[test]
fn receive_errors() {
    let mut config = Config::new(key(), SYSTEM, B.device);
    config.receive_lanes = 1; // Raised to the minimum of 4.
    let mut b = machine_with(config, &B, 200);
    b.register_handler(EB, Namespace::LAMBDA).unwrap();
    let lambda = lane(Namespace::LAMBDA);
    let body = |sequence: u64, length: u64, index: u64, fragment: &[u8]| {
        let body = DataBody {
            session: session(100),
            sequence,
            base: 0,
            length,
            index,
            fragment,
        };
        seal(&A, lambda, Body::Data(body))
    };

    // Unknown message type: `malformed` with no session, on the same lane
    // key, to the source address.
    b.handle_datagram(A.addr, &raw(0, lambda, 9, &[0xa0]), ms(0));
    let out = drain(&mut b);
    assert_eq!(seen(&out), [error_seen(&A, 0, 0, 3)]);
    let expected_envelope = Envelope {
        system: SYSTEM,
        sender: B.device,
        lane: lambda,
    };
    let reply = datagrams(&out);
    assert_eq!(
        open(&reply[0], &key(), SYSTEM).unwrap().envelope,
        expected_envelope
    );

    // Destination not active here, and no handler for the namespace.
    let elsewhere = LaneKey {
        destination: EC,
        ..lambda
    };
    let private = lane(Namespace(32_768));
    assert_eq!(
        receive(&mut b, &data(elsewhere, 100, 0, 0, b"x", 0), 0),
        [error_seen(&A, 100, 0, 1)]
    );
    assert_eq!(
        receive(&mut b, &data(private, 100, 0, 0, b"x", 0), 0),
        [error_seen(&A, 100, 0, 2)]
    );

    // [PROD-18]: wrong fragment size, index not below the count, length
    // above 65 536. Then a data body without key 5: {0: 100, 1: 3}.
    for datagram in [
        body(0, 2000, 0, &[0; 1000]),
        body(0, 10, 1, &[]),
        body(0, 65_537, 0, &[0; 1024]),
    ] {
        assert_eq!(receive(&mut b, &datagram, 0), [error_seen(&A, 100, 0, 3)]);
    }
    let no_fragment = raw(0, lambda, 0, &[0xa2, 0x00, 0x18, 0x64, 0x01, 0x03]);
    assert_eq!(
        receive(&mut b, &no_fragment, 0),
        [error_seen(&A, 100, 3, 3)]
    );

    // Buffer: 40 000 + 40 000 bytes is above 65 536. A length that differs
    // from an earlier fragment is malformed.
    assert_eq!(
        receive(&mut b, &body(0, 40_000, 0, &[1; 1024]), 0),
        [ack_seen(&A, 100, 0, &[(0, 1)])]
    );
    assert_eq!(
        receive(&mut b, &body(0, 30_000, 1, &[1; 1024]), 0),
        [error_seen(&A, 100, 0, 3)]
    );
    assert_eq!(
        receive(&mut b, &body(1, 40_000, 0, &[1; 1024]), 0),
        [error_seen(&A, 100, 1, 4)]
    );

    // Lane state: 4 lanes fit, the 5th gets `no-resources`.
    for number in 1..=3 {
        let other = LaneKey { number, ..lambda };
        assert_eq!(
            receive(&mut b, &data(other, 100, 0, 0, b"x", 0), 0).len(),
            2
        );
    }
    let fifth = LaneKey {
        number: 4,
        ..lambda
    };
    assert_eq!(
        receive(&mut b, &data(fifth, 100, 0, 0, b"x", 0), 0),
        [error_seen(&A, 100, 0, 4)]
    );
}

/// Seals `envelope` bytes with a correct tag.
fn tagged(envelope: &[u8]) -> Vec<u8> {
    let mut datagram = envelope.to_vec();
    datagram.extend_from_slice(&key().tag(&[envelope]).0);
    datagram
}

/// [PROD-11]: no reply to a datagram that fails steps 1 to 5 of [PROD-10],
/// to an ack or error with no lane, or to a broken ack. Each drop is
/// counted.
#[test]
fn no_reply_to_drops() {
    let mut b = machine(&B, 200);
    let lambda = lane(Namespace::LAMBDA);
    let mut bad_tag = data(lambda, 100, 0, 0, b"x", 0);
    *bad_tag.last_mut().unwrap() ^= 1;
    let mut other_system = raw(0, lambda, 0, &[0xa0]);
    other_system.truncate(other_system.len() - 16);
    other_system[5] ^= 1; // The first byte of the system ID.
    for datagram in [
        vec![0; 16],
        bad_tag,
        tagged(&[0x82, 0x00, 0x00]), // A control envelope is an array.
        raw(1, lambda, 0, &[0xa0]),
        tagged(&other_system),
        raw(0, lambda, 1, &[0xa0]),
        ack(lambda, 100, 0, &[]),
        error(lambda, 100, 1),
    ] {
        assert_eq!(receive(&mut b, &datagram, 0), []);
    }
    let one_each = DropCounters {
        short: 1,
        tag: 1,
        envelope: 1,
        version: 1,
        system: 1,
        body: 1,
    };
    assert_eq!(*b.drops(), one_each);
}

/// [PROD-19], [PROD-22], [PROD-24], [PROD-25], [PROD-27]: the window of 8
/// messages and 65 536 bytes, partial acks and the probe.
#[test]
fn window_partial_acks_and_probe() {
    let mut a = machine(&A, 100);
    let lambda = lane(Namespace::LAMBDA);
    for i in 0..10 {
        a.send(lambda, vec![i], ms(0)).unwrap();
    }
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    let mut expected = vec![Seen::Lookup(EB)];
    expected.extend((0..8).map(|sequence| data_seen(&B, 100, sequence, 0, 0)));
    assert_eq!(step(&mut a), expected);

    // Every fragment acked, `next` held back: progress, no new message.
    let all: Vec<(u64, u64)> = (0..8).map(|sequence| (sequence, 1)).collect();
    a.handle_datagram(B.addr, &ack(lambda, 100, 0, &all), ms(10));
    assert_eq!(step(&mut a), []);
    assert_eq!(a.next_deadline(), Some(ms(60)));
    // The same ack again is no progress, so the timer keeps its deadline.
    a.handle_datagram(B.addr, &ack(lambda, 100, 0, &all), ms(20));
    assert_eq!(a.next_deadline(), Some(ms(60)));
    // The timer sends only a probe: the last fragment of the oldest message.
    a.handle_timer(ms(60));
    assert_eq!(step(&mut a), [data_seen(&B, 100, 0, 0, 0)]);

    // An ack above the next sequence is ignored.
    a.handle_datagram(B.addr, &ack(lambda, 100, 9, &[]), ms(65));
    assert_eq!(step(&mut a), []);
    a.handle_datagram(B.addr, &ack(lambda, 100, 8, &[]), ms(70));
    let mut expected: Vec<Seen> = (0..8).map(Seen::Delivered).collect();
    expected.extend([data_seen(&B, 100, 8, 8, 0), data_seen(&B, 100, 9, 8, 0)]);
    assert_eq!(step(&mut a), expected);
    a.handle_datagram(B.addr, &ack(lambda, 100, 10, &[]), ms(75));
    assert_eq!(step(&mut a), [Seen::Delivered(8), Seen::Delivered(9)]);

    // Byte window: a second 40 000-byte message waits for the first.
    let bulk = LaneKey {
        number: 8,
        ..lambda
    };
    a.send(bulk, vec![0; 40_000], ms(80)).unwrap();
    a.send(bulk, vec![1; 40_000], ms(80)).unwrap();
    let first = step(&mut a);
    assert_eq!(first.len(), 40);
    assert!(first.iter().all(|seen| matches!(
        seen,
        Seen::Data {
            session: 101,
            sequence: 0,
            ..
        }
    )));
    // Fragments 1 to 39 acked: only fragment 0 is sent again.
    a.handle_datagram(B.addr, &ack(bulk, 101, 0, &[(0, (1 << 40) - 2)]), ms(85));
    a.handle_timer(ms(135));
    assert_eq!(step(&mut a), [data_seen(&B, 101, 0, 0, 0)]);
    a.handle_datagram(B.addr, &ack(bulk, 101, 1, &[]), ms(140));
    let second = step(&mut a);
    assert_eq!(second[0], Seen::Delivered(10));
    assert_eq!(second.len(), 41);
    assert!(second[1..].iter().all(|seen| matches!(
        seen,
        Seen::Data {
            sequence: 1,
            base: 1,
            ..
        }
    )));
}

/// [PROD-21] and [PROD-43]: rejects with no datagram; handles count every
/// send. [PROD-44]: one handler per pair.
#[test]
fn send_rejects_and_handles() {
    let mut config = Config::new(key(), SYSTEM, A.device);
    config.queue_limit = 1;
    let mut a = machine_with(config, &A, 100);
    let lambda = lane(Namespace::LAMBDA);

    assert_eq!(
        a.send(lambda, vec![0; 65_537], ms(0)),
        Err(SendError::TooLarge)
    );
    let from_b = LaneKey {
        source: EB,
        destination: EA,
        ..lambda
    };
    assert_eq!(a.send(from_b, vec![1], ms(0)), Err(SendError::NotActive));
    let reserved = lane(Namespace::RESERVED);
    assert_eq!(
        a.send(reserved, vec![2], ms(0)),
        Err(SendError::ReservedNamespace)
    );
    assert_eq!(a.send(lambda, vec![3], ms(0)), Ok(MessageHandle(3)));
    assert_eq!(a.send(lambda, vec![4], ms(0)), Err(SendError::QueueFull));
    assert_eq!(step(&mut a), [Seen::Lookup(EB)]);
    // The queue limit counts only messages that wait.
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(1));
    assert_eq!(a.send(lambda, vec![5], ms(1)), Ok(MessageHandle(5)));
    assert_eq!(
        step(&mut a),
        [data_seen(&B, 100, 0, 0, 0), data_seen(&B, 100, 1, 0, 0)]
    );

    assert_eq!(a.register_handler(EA, Namespace::LAMBDA), Ok(()));
    assert_eq!(
        a.register_handler(EA, Namespace::LAMBDA),
        Err(HandlerError::AlreadyRegistered)
    );
    assert_eq!(
        a.register_handler(EA, Namespace::RESERVED),
        Err(HandlerError::ReservedNamespace)
    );
}

/// [PROD-31] and [PROD-05]: an inactive source endpoint ends its lanes;
/// release fails everything and stops the machine.
#[test]
fn endpoint_moved_and_release() {
    let mut a = machine(&A, 100);
    a.set_endpoint_active(EA2, true);
    let from_a = lane(Namespace::LAMBDA);
    let from_a2 = LaneKey {
        source: EA2,
        ..from_a
    };
    let unresolved = LaneKey {
        destination: EC,
        ..from_a2
    };

    a.send(from_a, b"m0".to_vec(), ms(0)).unwrap();
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    a.send(from_a, b"m1".to_vec(), ms(0)).unwrap();
    a.send(from_a2, b"m2".to_vec(), ms(0)).unwrap();
    a.send(unresolved, b"m3".to_vec(), ms(0)).unwrap();
    a.send(unresolved, b"m4".to_vec(), ms(0)).unwrap();
    assert_eq!(
        step(&mut a),
        [
            Seen::Lookup(EB),
            data_seen(&B, 100, 0, 0, 0),
            data_seen(&B, 100, 1, 0, 0),
            data_seen(&B, 101, 0, 0, 0),
            Seen::Lookup(EC),
        ]
    );

    a.set_endpoint_active(EA, false);
    assert_eq!(
        step(&mut a),
        [
            Seen::Failed(0, FailureReason::EndpointMoved),
            Seen::Failed(1, FailureReason::EndpointMoved),
        ]
    );
    assert_eq!(
        a.send(from_a, b"m5".to_vec(), ms(1)),
        Err(SendError::NotActive)
    );

    // Lanes in lane order, messages in sequence order.
    a.release();
    assert_eq!(
        step(&mut a),
        [
            Seen::Failed(2, FailureReason::Released),
            Seen::Failed(3, FailureReason::Released),
            Seen::Failed(4, FailureReason::Released),
        ]
    );
    assert_eq!(
        a.send(from_a2, b"m6".to_vec(), ms(2)),
        Err(SendError::NotActive)
    );
    a.set_endpoint_active(EA2, true);
    a.handle_lookup(EC, LookupResult::Found(location(&B)), ms(2));
    a.handle_datagram(B.addr, &data(from_a.reverse(), 300, 0, 0, b"x", 0), ms(2));
    a.handle_timer(ms(10_000));
    assert_eq!(step(&mut a), []);
    assert_eq!(a.next_deadline(), None);
    assert_eq!(
        a.send(from_a2, b"m7".to_vec(), ms(3)),
        Err(SendError::NotActive)
    );
}

/// [PROD-32] lane idle timeout, [PROD-34] and [PROD-41] location idle
/// timeout.
#[test]
fn idle_timeouts() {
    let mut a = machine(&A, 100);
    let mut b = machine(&B, 200);
    b.register_handler(EB, Namespace::LAMBDA).unwrap();
    let lambda = lane(Namespace::LAMBDA);
    let mut log = Vec::new();

    a.send(lambda, b"m0".to_vec(), ms(0)).unwrap();
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(0));
    let d0 = datagrams(&drain(&mut a));
    let acks = feed(&mut b, A.addr, d0, ms(1), &mut log);
    feed(&mut a, B.addr, acks, ms(2), &mut log);

    // The location was last used at 0 ms, the lane last active at 2 ms.
    assert_eq!(a.next_deadline(), Some(ms(60_000)));
    a.handle_timer(ms(60_000));
    assert_eq!(a.next_deadline(), Some(ms(60_002)));
    a.handle_timer(ms(60_002));
    assert_eq!(a.next_deadline(), None);
    a.send(lambda, b"m1".to_vec(), ms(60_010)).unwrap();
    a.handle_lookup(EB, LookupResult::Found(location(&B)), ms(60_010));
    assert_eq!(
        step(&mut a),
        [Seen::Lookup(EB), data_seen(&B, 101, 0, 0, 0)]
    );

    // The receive lane goes 60 s after its last data. Session 100 is then
    // new again, so its next datagram starts at the base.
    assert_eq!(b.next_deadline(), Some(ms(60_001)));
    b.handle_timer(ms(60_001));
    assert_eq!(b.next_deadline(), None);
    let ready = Seen::Ready {
        lane: lambda,
        session: 100,
        sequence: 1,
        session_start: true,
        message: b"m9".to_vec(),
    };
    assert_eq!(
        receive(&mut b, &data(lambda, 100, 1, 1, b"m9", 0), 60_020),
        [ready, ack_seen(&A, 100, 1, &[(1, 1)])]
    );
}
