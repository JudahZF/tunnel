//! The open PTP profile (`tunnel_ptp::Profile::Open`) on the PTP driver and
//! the simulated network: a host-class follower with Tunnel's servo follows
//! a plain IEEE 1588 master on domain 0. The scripted master sends Announce
//! every 2 s with no TLV and a two-step Sync at its Sync interval, and
//! answers each `Delay_Req` with a multicast `Delay_Resp`. An open master
//! (`tunnel_ptp::OpenMaster`) on the driver does the same.

mod common;

use std::net::SocketAddrV4;
use std::time::Duration;

use common::{Device, address, clock_config, device_id, host_clock, stored};
use tunnel_host::driver::{Driver, DriverClass};
use tunnel_host::net::sim::{HostClock, HostId, HostSpec, Impairment};
use tunnel_host::net::{BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Net, SocketId};
use tunnel_host::ptp::messages::{PtpCommand, PtpEvent, PtpStatus};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_ptp::{
    Announce, Body, ClockConfig, ClockDataSet, ClockQuality, Flags, Header, Message, MessageType,
    OpenMaster, PortIdentity, Profile,
};
use tunnel_types::constants::{
    DSCP_PTP_DEFAULT, PTP_EVENT_PORT, PTP_GENERAL_PORT, PTP_MULTICAST_GROUP,
    PTP_MULTICAST_TTL_DEFAULT,
};
use tunnel_types::{ClockRole, ClockState, DeviceId, Instant, Interface, Path, PtpTimestamp};

/// Host-class bound A ([TIME-32]).
const BOUND_NS: i128 = 100_000;
/// The AES67 default domain.
const DOMAIN: u8 = 0;
/// The master's PTP time at its host's monotonic time 0: TAI, in ns.
const TAI_AT_ZERO: u64 = 1_790_000_037 * 1_000_000_000;
const EVENT: SocketAddrV4 = SocketAddrV4::new(PTP_MULTICAST_GROUP, PTP_EVENT_PORT);
const GENERAL: SocketAddrV4 = SocketAddrV4::new(PTP_MULTICAST_GROUP, PTP_GENERAL_PORT);

/// A LAN with 50 µs latency and up to 30 µs of jitter per datagram.
const JITTERY: Impairment = Impairment {
    latency: Duration::from_micros(50),
    jitter: Duration::from_micros(30),
    ..Impairment::LAN
};

/// What the scripted master announces.
#[derive(Clone, Copy, Debug)]
struct Master {
    /// Its sourcePortIdentity: the grandmaster's own port, or the port of a
    /// boundary clock.
    port: PortIdentity,
    /// grandmasterIdentity.
    grandmaster: DeviceId,
    /// stepsRemoved: 0 from the grandmaster, 1 from a boundary clock.
    steps_removed: u16,
    /// logSyncInterval: the Sync interval and the logMessageInterval of
    /// Sync and `Follow_Up`.
    log_sync: i8,
    /// The logMessageInterval of its `Delay_Resp`: logMinDelayReqInterval.
    log_min_delay_req: i8,
}

impl Master {
    /// A grandmaster on its own port.
    fn grandmaster(log_sync: i8, log_min_delay_req: i8) -> Self {
        Self {
            port: PortIdentity {
                clock: device_id(1),
                port: 1,
            },
            grandmaster: device_id(1),
            steps_removed: 0,
            log_sync,
            log_min_delay_req,
        }
    }
}

/// A plain IEEE 1588 master on one host. Its PTP time is [`TAI_AT_ZERO`]
/// plus the host's monotonic clock.
struct MasterDriver {
    master: Master,
    event: SocketId,
    general: SocketId,
    next_announce: Instant,
    next_sync: Instant,
    announce_sequence: u16,
    sync_sequence: u16,
}

/// Returns 2^`log` s.
fn interval(log: i8) -> Duration {
    let second = Duration::from_secs(1);
    if log < 0 {
        second / (1_u32 << -log)
    } else {
        second * (1_u32 << log)
    }
}

fn ptp(at: Instant) -> PtpTimestamp {
    PtpTimestamp::from_nanos(u128::from(TAI_AT_ZERO + at.as_nanos())).unwrap()
}

impl Driver for MasterDriver {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        let Master {
            port,
            grandmaster,
            steps_removed,
            log_sync,
            log_min_delay_req,
        } = self.master;
        let mut buf = [0; MAX_DATAGRAM];
        while let Ok(Some(received)) = net.recv(self.event, &mut buf) {
            let Ok(Message {
                header,
                body: Body::DelayReq { .. },
            }) = Message::decode(&buf[..received.len])
            else {
                continue;
            };
            let mut response =
                Header::new(MessageType::DelayResp, DOMAIN, port, header.sequence_id);
            response.correction = header.correction;
            response.log_message_interval = log_min_delay_req;
            let body = Body::DelayResp {
                receive_timestamp: ptp(received.at),
                requesting_port: header.source,
            };
            let message = Message {
                header: response,
                body,
            };
            let _ = net.send(self.general, GENERAL, &message.encode());
        }
        if now >= self.next_announce {
            self.next_announce = now.saturating_add(Duration::from_secs(2));
            self.announce_sequence = self.announce_sequence.wrapping_add(1);
            let mut header =
                Header::new(MessageType::Announce, DOMAIN, port, self.announce_sequence);
            header.log_message_interval = 1;
            let announce = Announce {
                origin_timestamp: ptp(now),
                current_utc_offset: 37,
                grandmaster: ClockDataSet {
                    priority1: 128,
                    quality: ClockQuality {
                        clock_class: 6,
                        clock_accuracy: 0x21,
                        offset_scaled_log_variance: 0x4E5D,
                    },
                    priority2: 128,
                    identity: grandmaster,
                },
                steps_removed,
                time_source: 0x20,
            };
            let message = Message {
                header,
                body: Body::Announce(announce),
            };
            let _ = net.send(self.general, GENERAL, &message.encode());
        }
        if now >= self.next_sync {
            self.next_sync = now.saturating_add(interval(log_sync));
            self.sync_sequence = self.sync_sequence.wrapping_add(1);
            let mut header = Header::new(MessageType::Sync, DOMAIN, port, self.sync_sequence);
            header.flags = Flags::TWO_STEP;
            header.log_message_interval = log_sync;
            let sync = Message {
                header,
                body: Body::Sync {
                    origin_timestamp: ptp(now),
                },
            };
            if let Ok(sent) = net.send(self.event, EVENT, &sync.encode()) {
                let mut header =
                    Header::new(MessageType::FollowUp, DOMAIN, port, self.sync_sequence);
                header.log_message_interval = log_sync;
                let follow_up = Message {
                    header,
                    body: Body::FollowUp {
                        precise_origin_timestamp: ptp(sent),
                    },
                };
                let _ = net.send(self.general, GENERAL, &follow_up.encode());
            }
        }
        Some(self.next_sync.min(self.next_announce))
    }
}

/// Adds host 1 (192.168.1.1/24) with `clock`, running `master`.
fn add_master(scheduler: &mut Scheduler, clock: HostClock, master: Master) -> HostId {
    let host = scheduler.net().add_host(HostSpec {
        name: "master".into(),
        interfaces: Interfaces {
            a: Interface {
                address: address(1),
                prefix: 24,
            },
            b: None,
        },
        clock,
    });
    let mut runtime = scheduler.host(host);
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "master",
            class: DriverClass::Normal,
        })
        .unwrap();
    let mut bind = |port| {
        worker
            .net
            .bind(&BindSpec {
                at: BindAt::Path(Path::A),
                port,
                dscp: DSCP_PTP_DEFAULT,
                multicast_ttl: PTP_MULTICAST_TTL_DEFAULT,
                dont_fragment: false,
                wake: true,
                precise: true,
                batch: None,
            })
            .unwrap()
    };
    let event = bind(PTP_EVENT_PORT);
    let general = bind(PTP_GENERAL_PORT);
    worker.net.join(event, PTP_MULTICAST_GROUP).unwrap();
    let driver = MasterDriver {
        master,
        event,
        general,
        next_announce: Instant::ZERO,
        next_sync: Instant::ZERO,
        announce_sequence: 0,
        sync_sequence: 0,
    };
    runtime.start(worker, Box::new(driver)).unwrap();
    host
}

/// Adds device `n` and starts it as an open-profile clock on [`DOMAIN`]:
/// a follower, or with `master` settings a clock that may be master.
fn add_open(
    scheduler: &mut Scheduler,
    n: u8,
    clock: HostClock,
    master: Option<OpenMaster>,
) -> Device {
    let device = Device::add(scheduler, n, clock, None);
    device.command(PtpCommand::Start {
        config: ClockConfig {
            profile: Profile::Open { master },
            domain: DOMAIN,
            ..clock_config(n)
        },
        stored: stored(ClockRole::PRIORITY1_NOT_MASTER_CAPABLE),
    });
    device
}

/// Adds device 2 and starts it as an open-profile follower on [`DOMAIN`].
fn add_follower(scheduler: &mut Scheduler) -> Device {
    add_open(scheduler, 2, host_clock(77_000, -100_000), None)
}

fn status(scheduler: &mut Scheduler, device: &mut Device) -> PtpStatus {
    device.command(PtpCommand::TakeStatus);
    scheduler.run_for(Duration::from_millis(1));
    device
        .events()
        .into_iter()
        .find_map(|event| match event {
            PtpEvent::Status(status) => status,
            _ => None,
        })
        .expect("a status")
}

/// The send times of the follower's datagrams that the capture holds, with
/// their destination and message type.
fn follower_sent(scheduler: &Scheduler) -> Vec<(Instant, SocketAddrV4, MessageType)> {
    scheduler
        .net()
        .take_capture()
        .into_iter()
        .filter(|packet| *packet.from.ip() == address(2))
        .map(|packet| {
            let message = Message::decode(&packet.bytes).unwrap();
            (packet.sent, packet.to, message.message_type())
        })
        .collect()
}

/// [TIME-32] and [TIME-54] in the open profile, against two common masters
/// on a LAN with 30 µs of jitter, both with Announce every 2 s: linuxptp
/// ptp4l with its defaults (Sync 1 s, logMinDelayReqInterval 0), and an
/// AES67 media-profile master (Sync and `Delay_Req` 125 ms). A follower
/// 129 ppm off the master locks before the deadline, then stays Locked and
/// within the host-class bound for 5 minutes. Status reports the
/// grandmaster. The follower sends only `Delay_Req`, all to the PTP group,
/// as the master expects.
#[test]
fn open_follower_locks_to_common_grandmasters() {
    // logSyncInterval, logMinDelayReqInterval, the lock deadline.
    let masters = [
        ("ptp4l defaults", 0, 0, Duration::from_mins(5)),
        ("AES67 media profile", -3, -3, Duration::from_mins(1)),
    ];
    for (name, log_sync, log_min_delay_req, deadline) in masters {
        // With the Tunnel lock count of 8 Syncs, this seed's ptp4l follower
        // locked 168 µs off (`OPEN_LOCK_COUNT`).
        let mut scheduler = Scheduler::new(3);
        scheduler.net().set_default(JITTERY);
        scheduler.net().set_capture(true);
        let master = Master::grandmaster(log_sync, log_min_delay_req);
        let master_host = add_master(&mut scheduler, host_clock(5_999, 29_000), master);
        let mut follower = add_follower(&mut scheduler);

        let end = Instant::ZERO.saturating_add(deadline + Duration::from_mins(5));
        let mut state = ClockState::Listening;
        let mut locked_at = None;
        while scheduler.now() < end {
            scheduler.run_for(Duration::from_millis(100));
            for event in follower.events() {
                if let PtpEvent::State(new) = event {
                    assert_ne!(state, ClockState::Locked, "{name}: {new:?}");
                    state = new;
                }
            }
            if state == ClockState::Locked {
                locked_at.get_or_insert(scheduler.now());
                let master_ns = TAI_AT_ZERO + scheduler.net().clock(master_host).now().as_nanos();
                let offset = follower.ptp_nanos(&scheduler) - i128::from(master_ns);
                assert!(offset.abs() < BOUND_NS, "{name}: offset {offset} ns");
            }
        }
        let locked_at = locked_at.unwrap_or(Instant::MAX);
        assert!(
            locked_at <= Instant::ZERO.saturating_add(deadline),
            "{name}: locked at {locked_at:?}"
        );

        // A new Status interval of the offset ([TIME-30]), with Syncs in it.
        status(&mut scheduler, &mut follower);
        scheduler.run_for(Duration::from_secs(2));
        let status = status(&mut scheduler, &mut follower);
        assert_eq!(status.state, ClockState::Locked);
        assert_eq!(status.grandmaster, Some(device_id(1)));
        assert!(i128::from(status.offset_ns).abs() < BOUND_NS);
        let sent = follower_sent(&scheduler);
        assert!(sent.len() > 200);
        assert!(
            sent.iter()
                .all(|&(_, to, message_type)| to == EVENT && message_type == MessageType::DelayReq)
        );
    }
}

/// The open profile behind a boundary clock that asks for one `Delay_Req`
/// per second: the follower takes the boundary clock's Sync, reports the
/// grandmaster behind it, and spaces its `Delay_Req` messages 1 s to 2 s
/// apart once the first `Delay_Resp` arrived.
#[test]
fn open_follower_behind_a_boundary_clock_respects_its_delay_req_interval() {
    let mut scheduler = Scheduler::new(22);
    scheduler.net().set_capture(true);
    let boundary_clock = Master {
        port: PortIdentity {
            clock: device_id(9),
            port: 3,
        },
        steps_removed: 1,
        ..Master::grandmaster(-3, 0)
    };
    add_master(&mut scheduler, HostClock::default(), boundary_clock);
    let mut follower = add_follower(&mut scheduler);

    scheduler.run_for(Duration::from_secs(30));
    let status = status(&mut scheduler, &mut follower);
    assert_ne!(status.state, ClockState::Listening);
    assert_eq!(status.grandmaster, Some(device_id(1)));
    let times: Vec<Instant> = follower_sent(&scheduler)
        .into_iter()
        .filter(|&(sent, ..)| sent >= Instant::from_nanos(5_000_000_000))
        .map(|(sent, ..)| sent)
        .collect();
    assert!(times.len() >= 10);
    for pair in times.windows(2) {
        let gap = pair[1].saturating_since(pair[0]);
        assert!(
            (Duration::from_secs(1)..=Duration::from_secs(2)).contains(&gap),
            "gap {gap:?}"
        );
    }
}

/// An open master with the default settings (AES67 media profile
/// intervals) and an open follower on the PTP driver, on a LAN with 30 µs
/// of jitter. The master listens 6 s, sets its clock from the real-time
/// clock and is master from then on with no further step: its mapping is
/// a valid media timeline. The follower, 129 ppm off, locks within a
/// minute and stays within the host-class bound of the master's clock for
/// 5 minutes. Status of the master has no offset and no parent.
#[test]
fn open_master_and_follower_lock() {
    let mut scheduler = Scheduler::new(5);
    scheduler.net().set_default(JITTERY);
    let mut master = add_open(
        &mut scheduler,
        1,
        host_clock(5_999, 29_000),
        Some(OpenMaster::default()),
    );
    let mut follower = add_follower(&mut scheduler);

    let deadline = Instant::ZERO.saturating_add(Duration::from_mins(1));
    let end = deadline.saturating_add(Duration::from_mins(5));
    let mut state = ClockState::Listening;
    let mut locked_at = None;
    while scheduler.now() < end {
        scheduler.run_for(Duration::from_millis(100));
        for event in follower.events() {
            if let PtpEvent::State(new) = event {
                assert_ne!(state, ClockState::Locked, "{new:?}");
                state = new;
            }
        }
        if state == ClockState::Locked {
            locked_at.get_or_insert(scheduler.now());
            let offset = follower.ptp_nanos(&scheduler) - master.ptp_nanos(&scheduler);
            assert!(offset.abs() < BOUND_NS, "offset {offset} ns");
        }
    }
    let locked_at = locked_at.unwrap_or(Instant::MAX);
    assert!(locked_at <= deadline, "locked at {locked_at:?}");

    assert_eq!(master.events(), [PtpEvent::State(ClockState::Master)]);
    let mapping = master.clock.mapping();
    assert!(mapping.valid);
    assert_eq!(mapping.steps, 1);
    let master_status = status(&mut scheduler, &mut master);
    assert_eq!(master_status.state, ClockState::Master);
    assert_eq!(master_status.offset_ns, 0);
    assert_eq!(master_status.grandmaster, None);
    let follower_status = status(&mut scheduler, &mut follower);
    assert_eq!(follower_status.grandmaster, Some(device_id(1)));
}
