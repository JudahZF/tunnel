//! A simulated device without a control plane: the PTP driver, and
//! optionally the media driver, on one simulated host. Tests play the
//! control driver through the channel ends.

#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use tunnel_host::audio::AudioApp;
use tunnel_host::config::Ports;
use tunnel_host::driver::DriverClass;
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::types::MediaConfig;
use tunnel_host::net::Interfaces;
use tunnel_host::net::sim::{HostClock, HostId, HostSpec};
use tunnel_host::ptp::driver::{PtpDriver, PtpSetup};
use tunnel_host::ptp::hardware::TimeBase;
use tunnel_host::ptp::messages::{self, PtpCommand, PtpControlEnds, PtpEvent};
use tunnel_host::ptp_clock::{ClockMapping, PtpClock, PtpClockWriter};
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_host::store::MemoryStore;
use tunnel_ptp::{ClockConfig, Profile, StoredClock};
use tunnel_types::{
    ClockRole, ControlAddresses, DeviceId, EndpointDecl, Epoch, Interface, LatencyClass, SystemId,
    SystemKey,
};

pub const SYSTEM: SystemId = SystemId([0x3b; 16]);

pub fn key() -> SystemKey {
    SystemKey::from_bytes([0x42; 32])
}

pub fn address(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(192, 168, 1, n)
}

pub fn device_id(n: u8) -> DeviceId {
    DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, n])
}

/// The clock configuration of host-class device `n`.
pub fn clock_config(n: u8) -> ClockConfig {
    ClockConfig {
        device_id: device_id(n),
        profile: tunnel_profile(n, true),
        domain: 84,
        latency_class: LatencyClass::Host,
        transparent_clocks: false,
        utc_offset: Some(37),
        seed: u64::from(n),
    }
}

/// The Tunnel profile of device `n`.
pub fn tunnel_profile(n: u8, master_capable: bool) -> Profile {
    Profile::Tunnel {
        system_id: SYSTEM,
        key: key(),
        master_capable,
        control: ControlAddresses {
            a: SocketAddrV4::new(address(n), Ports::default().control),
            b: None,
        },
    }
}

pub fn stored(priority1: u8) -> StoredClock {
    StoredClock {
        role: ClockRole {
            priority1,
            priority2: ClockRole::PRIORITY2_DEFAULT,
        },
        epoch: Epoch(0),
    }
}

/// One simulated device: its host, its PTP clock and the control driver's
/// ends.
pub struct Device {
    pub n: u8,
    pub host: HostId,
    pub clock: PtpClock,
    pub ptp: PtpControlEnds,
    pub store: MemoryStore,
    pub media: Option<MediaHandle>,
}

impl Device {
    /// Adds host `n` (192.168.1.n/24) with `clock`, and starts its PTP
    /// driver and, with `media`, its media driver.
    pub fn add(
        scheduler: &mut Scheduler,
        n: u8,
        clock: HostClock,
        media: Option<(Vec<EndpointDecl>, Box<dyn AudioApp>)>,
    ) -> Self {
        let host = scheduler.net().add_host(HostSpec {
            name: format!("device {n}"),
            interfaces: Interfaces {
                a: Interface {
                    address: address(n),
                    prefix: 24,
                },
                b: None,
            },
            clock,
        });
        let store = MemoryStore::new();
        let mut runtime = scheduler.host(host);
        let mut ptp_worker = runtime
            .worker(WorkerSpec {
                name: "tunnel-ptp",
                class: DriverClass::Normal,
            })
            .unwrap();
        let (ptp, ends) = messages::wire(ptp_worker.waker.clone(), Waker::noop().clone());
        let writer = PtpClockWriter::new();
        let reader = writer.reader();
        let driver = PtpDriver::new(
            &mut ptp_worker.net,
            PtpSetup {
                ports: Ports::default(),
                ends,
                clock: writer,
                host_clock: runtime.clock(),
                store: Arc::new(store.clone()),
                time: TimeBase::Software,
            },
        )
        .unwrap();
        runtime.start(ptp_worker, Box::new(driver)).unwrap();

        let media = media.map(|(endpoints, app)| {
            let mut worker = runtime
                .worker(WorkerSpec {
                    name: "tunnel-media",
                    class: DriverClass::Realtime,
                })
                .unwrap();
            let config = MediaConfig {
                port: Ports::default().media,
                endpoints,
                max_tx_flows: 8,
                max_rx_flows: 8,
                cut_waker: None,
            };
            let (driver, handle) = MediaDriver::new(
                &mut worker.net,
                worker.waker.clone(),
                config,
                reader.clone(),
                app,
            )
            .unwrap();
            runtime.start(worker, Box::new(driver)).unwrap();
            handle
        });

        Self {
            n,
            host,
            clock: reader,
            ptp,
            store,
            media,
        }
    }

    pub fn command(&self, command: PtpCommand) {
        assert!(self.ptp.commands.send(command));
    }

    /// Every PTP event since the last call.
    pub fn events(&mut self) -> Vec<PtpEvent> {
        std::iter::from_fn(|| self.ptp.events.try_recv()).collect()
    }

    /// The device's PTP time now, in nanoseconds.
    pub fn ptp_nanos(&self, scheduler: &Scheduler) -> i128 {
        let now = scheduler.net().clock(self.host).now();
        let mapping: ClockMapping = self.clock.mapping();
        i128::try_from(mapping.ptp(now).unwrap().as_nanos()).unwrap()
    }
}

/// A host clock with an offset and a drift.
pub fn host_clock(offset_ms: u64, drift_ppb: i32) -> HostClock {
    HostClock {
        offset: Duration::from_millis(offset_ms),
        drift_ppb,
        ..HostClock::default()
    }
}
