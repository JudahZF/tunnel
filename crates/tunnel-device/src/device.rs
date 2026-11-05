//! The production device.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, TryLockError};
use std::thread::JoinHandle;

use tunnel_host::audio::AudioApp;
use tunnel_host::clock::Clock;
use tunnel_host::media::packet::PacketBackend;
use tunnel_host::media::types::MediaStats;
use tunnel_host::net::NetError;
use tunnel_host::product::port::ProductPort;
use tunnel_host::ptp_clock::PtpClock;
use tunnel_host::runtime::thread::ThreadRuntime;
use tunnel_host::runtime::{Runtime, RuntimeError, WorkerId};
use tunnel_host::store::{FileStore, Store, StoreError, StoreKey};
use tunnel_types::{
    ClockState, DeviceId, Epoch, Grandmaster, GroupId, LinkState, ProtectState, SampleRate, Side,
    SystemId, TableVersion,
};

use crate::assembly::{Class, assemble};
use crate::client::{Client, ClientConfig, ClientError, ClientIdentity, Credentials};
use crate::config::DeviceConfig;
use crate::control::{StatusCell, read_cell};
use crate::discovery::{Discovery, DiscoveryError, MdnsDiscovery};

/// The adoption state of a device (06).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Adoption {
    /// Not in a system ([DISC-07]).
    Unadopted,
    /// In a system.
    Adopted {
        /// The system ID.
        system: SystemId,
        /// The system rate.
        sample_rate: SampleRate,
        /// The PTP domain.
        ptp_domain: u8,
    },
}

/// A snapshot of a device's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceStatus {
    /// The device ID.
    pub device: DeviceId,
    /// The adoption state.
    pub adoption: Adoption,
    /// The clock state; `None` while no clock state machine runs.
    pub clock: Option<ClockState>,
    /// The offset of the last PTP Status interval, local time minus master
    /// time in ns ([TIME-30]); `None` before the first one.
    pub clock_offset_ns: Option<i32>,
    /// The current grandmaster G ([ROUTE-09]).
    pub grandmaster: Option<Grandmaster>,
    /// True while the device has authority: it is the master ([ROUTE-14]).
    pub master: bool,
    /// `E_acc` ([ROUTE-08]).
    pub accepted_epoch: Epoch,
    /// The committed table version.
    pub table_version: TableVersion,
    /// True while the master has the device registered (`StatusAck` key 0,
    /// [ROUTE-64]).
    pub registered: bool,
    /// The link state of each path ([AB-15]).
    pub links: LinkState,
    /// The last media telemetry report.
    pub media: Option<MediaStats>,
    /// The state of each protected group with RX halves on this device:
    /// its side, whether it is armed, and the split-mix alarm (03 AB-33,
    /// AB-34). An app shows the alarm to the operator.
    pub protection: Vec<ProtectState>,
}

/// A device error.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// A port cannot be bound: the device does not start ([PROF-29]). The
    /// error names the address, the port and the reason.
    #[error(transparent)]
    Net(#[from] NetError),
    /// The state directory cannot be used.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A thread cannot start.
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    /// mDNS cannot start.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// The client cannot start.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The operation needs an adopted device.
    #[error("the device is not adopted")]
    NotAdopted,
    /// The hardware class cannot start: a configuration that does not fit
    /// the PL build, or a PL block that does not open.
    #[error("hardware class: {0}")]
    Hardware(String),
}

/// An accepted `ProtectSwitch` for a protected group whose main or backup
/// source endpoint this device hosts (03 AB-32): the master moved the group
/// to `side` on every receiver. Tunnel changes nothing on the sender; the
/// app decides, for example a backup engine that now accepts edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProtectSwitch {
    /// The group.
    pub group: GroupId,
    /// The side that the receivers play from their next group slot.
    pub side: Side,
}

/// One Tunnel device on this host, on real sockets and threads.
pub struct Device {
    id: DeviceId,
    runtime: ThreadRuntime,
    workers: Vec<WorkerId>,
    status: StatusCell,
    port: Option<ProductPort>,
    switches: Option<Receiver<ProtectSwitch>>,
    clock: PtpClock,
    store: Arc<FileStore>,
    /// The path A address, for the mDNS of clients.
    interface: Ipv4Addr,
    /// The MAC service of a hardware-class device.
    mac_service: Option<MacThread>,
}

/// The MAC service thread of a hardware-class device: stopped and joined
/// when the device goes.
struct MacThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Drop for MacThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(Err(error))) => eprintln!("tunnel-mac: the MAC service stopped: {error}"),
            Some(Err(_)) => eprintln!("tunnel-mac: the MAC service panicked"),
            _ => {}
        }
    }
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("id", &self.id)
            .field("interface", &self.interface)
            .finish_non_exhaustive()
    }
}

impl Device {
    /// Starts a device: opens the state directory, loads or makes the
    /// device ID ([DISC-08]), restores the stored state ([ROUTE-32]), binds
    /// every port ([PROF-29]), advertises mDNS ([DISC-01]) and starts the
    /// threads. `app` runs on the network thread.
    ///
    /// # Errors
    ///
    /// [`DeviceError::Net`] for a port that cannot be bound, and the other
    /// [`DeviceError`]s of the parts.
    pub fn start(
        config: DeviceConfig,
        state_dir: &Path,
        app: Box<dyn AudioApp>,
    ) -> Result<Self, DeviceError> {
        Self::start_with(config, state_dir, app, Class::Host(None))
    }

    /// As [`Device::start`], with a native packet RX backend
    /// (`tunnel_host::media::packet`). `backend.control` chooses the owner
    /// of each complete table at Stage, before the final `StageAck`, and
    /// arms it at Commit; `backend.packet` takes the datagrams of the
    /// tables that it owns on the network thread, before the CPU receiver.
    /// `app` runs while the CPU owns the current table. The device's
    /// endpoints, capabilities and every other worker are the same as
    /// with [`Device::start`].
    ///
    /// # Errors
    ///
    /// As [`Device::start`].
    pub fn start_with_packet_rx(
        config: DeviceConfig,
        state_dir: &Path,
        app: Box<dyn AudioApp>,
        backend: PacketBackend,
    ) -> Result<Self, DeviceError> {
        Self::start_with(config, state_dir, app, Class::Host(Some(backend)))
    }

    fn start_with(
        config: DeviceConfig,
        state_dir: &Path,
        app: Box<dyn AudioApp>,
        class: Class,
    ) -> Result<Self, DeviceError> {
        let store = Arc::new(FileStore::open(state_dir).map_err(|source| StoreError::Io {
            key: StoreKey::DeviceId,
            source,
        })?);
        let interface = config.interfaces.a.address;
        let mut runtime = ThreadRuntime::new(config.interfaces);
        let discovery = MdnsDiscovery::new(interface)?;
        let shared: Arc<dyn Store> = store.clone();
        let parts = assemble(
            &mut runtime,
            config,
            shared,
            Box::new(discovery),
            app,
            class,
        )?;
        Ok(Self {
            id: parts.device,
            runtime,
            workers: parts.workers,
            status: parts.status,
            port: Some(parts.port),
            switches: Some(parts.switches),
            clock: parts.clock,
            store,
            interface,
            mac_service: None,
        })
    }

    /// Starts a hardware-class device on the Qubit 2 board
    /// (`crate::hardware`): opens the PL blocks by their UIO names
    /// (`tunnel_host::board`), runs the MAC bridge and the PHY bring-up of
    /// both ports in their own thread, and starts the device with the
    /// hardware time base and the PL media engine. `config` must declare
    /// the engine's rate and packet time and cover its channels
    /// ([`DeviceConfig::hardware`]). The CPU app is silent: media stays in
    /// the PL. Not run on hardware yet.
    ///
    /// # Errors
    ///
    /// [`DeviceError::Hardware`] for a PL block that does not open or a
    /// configuration that does not fit it, and the errors of
    /// [`Device::start`].
    #[cfg(target_os = "linux")]
    pub fn start_hardware(
        config: DeviceConfig,
        state_dir: &Path,
        board: &tunnel_host::board::BoardConfig,
    ) -> Result<Self, DeviceError> {
        use tunnel_host::board::{Board, ProcArp};
        use tunnel_host::clock::SystemClock;
        use tunnel_host::mac::timestamps::HardwareTimestamps;
        use tunnel_host::ptp::hardware::HardwareTime;

        use crate::hardware::{Boundary, HardwareParts, layout};

        let hardware = |error: &dyn std::fmt::Display| DeviceError::Hardware(error.to_string());
        let timestamps = HardwareTimestamps::new();
        let Board {
            clock,
            engine,
            counters,
            service,
        } = Board::open(board, &timestamps).map_err(|e| hardware(&e))?;
        let layout = layout(&config, engine.shape())?;
        let neighbors = ProcArp {
            interface: board.taps[0].clone().unwrap_or_default(),
        };
        let parts = HardwareParts {
            time: HardwareTime {
                timestamps,
                clock: Box::new(clock),
            },
            media: tunnel_host::pl::backend::backend(engine, counters, layout, Box::new(neighbors)),
            boundary: Boundary::Board,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("tunnel-mac".into())
            .spawn({
                let stop = Arc::clone(&stop);
                move || service.run(&SystemClock::new(), &stop)
            })
            .map_err(|e| hardware(&e))?;
        let mac = MacThread {
            stop,
            thread: Some(thread),
        };
        let silent = Box::new(tunnel_host::audio::apps::Silence);
        let mut device = Self::start_with(config, state_dir, silent, Class::Hardware(parts))?;
        device.mac_service = Some(mac);
        Ok(device)
    }

    /// The device ID.
    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// The device's state now.
    pub fn status(&self) -> DeviceStatus {
        read_cell(&self.status).status
    }

    /// A best-effort snapshot without waiting for the status mutex.
    ///
    /// Returns `None` while the mutex is held. Recovers a
    /// poisoned guard as [`Self::status`] does. Cloning the snapshot can
    /// allocate; this method does not promise bounded real-time execution.
    pub fn try_status(&self) -> Option<DeviceStatus> {
        try_status_cell(&self.status)
    }

    /// A reader of the device's software PTP clock: PTP time as a mapping
    /// from [`Device::host_clock`] ([PROF-34]). An app with its own audio
    /// clock follows media time with it ([PROF-42]).
    pub fn ptp_clock(&self) -> PtpClock {
        self.clock.clone()
    }

    /// The host's monotonic clock, which the PTP mapping is from.
    pub fn host_clock(&self) -> Arc<dyn Clock> {
        self.runtime.clock()
    }

    /// The app's port to the product channel. `Some` once.
    pub fn take_product_port(&mut self) -> Option<ProductPort> {
        self.port.take()
    }

    /// The switches of the protected groups that this device sends (03
    /// AB-32), in the order the device accepted them: one per
    /// `ProtectSwitch` from the master for a group whose main or backup
    /// endpoint is active here. `Some` once. The control thread sends on
    /// it and never waits; read it from any thread that is not the network
    /// thread.
    pub fn take_protect_switches(&mut self) -> Option<Receiver<ProtectSwitch>> {
        self.switches.take()
    }

    /// A client that acts as this device: its device ID and system key
    /// ([CTL-12], [DISC-36]). It starts with the master that the device
    /// knows, and finds a new one by mDNS.
    ///
    /// # Errors
    ///
    /// [`DeviceError::NotAdopted`], and the errors of starting the client.
    pub fn client(&mut self) -> Result<Client, DeviceError> {
        let credentials = Credentials::from_store(&*self.store)?.ok_or(DeviceError::NotAdopted)?;
        let config = ClientConfig {
            identity: ClientIdentity::Device(self.id),
            credentials: Some(credentials),
            master: read_cell(&self.status).master,
        };
        // Without mDNS the client still reaches the master it was given.
        let discovery = MdnsDiscovery::new(self.interface)
            .ok()
            .map(|discovery| Box::new(discovery) as Box<dyn Discovery>);
        Ok(Client::start(&mut self.runtime, config, discovery)?)
    }

    /// Stops the device: withdraws mDNS, stops every thread and requests a
    /// stop of every socket reader. The stored state stays. Socket readers
    /// are detached: each one closes its socket when it sees the stop, up to
    /// the 200 ms read timeout (a batched reader at its next grid tick) after
    /// this returns. A new device on the same ports must retry its bind.
    pub fn shutdown(mut self) {
        for worker in self.workers.drain(..) {
            self.runtime.stop(worker);
        }
        self.mac_service = None;
    }
}

fn try_status_cell(cell: &StatusCell) -> Option<DeviceStatus> {
    let published = match cell.try_lock() {
        Ok(published) => published,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    Some(published.status.clone())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use tunnel_types::{DeviceCounters, FlowId, PacketTime, RxStats};

    use super::*;
    use crate::control::Published;

    #[test]
    fn try_status_cell_skips_contention_and_keeps_snapshot_and_poison_semantics() {
        let status = DeviceStatus {
            device: DeviceId([1; 8]),
            adoption: Adoption::Adopted {
                system: SystemId([2; 16]),
                sample_rate: SampleRate::Hz96000,
                ptp_domain: 3,
            },
            clock: Some(ClockState::Locked),
            clock_offset_ns: Some(-1_500),
            grandmaster: None,
            master: true,
            accepted_epoch: Epoch(4),
            table_version: TableVersion::default(),
            registered: true,
            links: LinkState {
                a: true,
                b: Some(false),
            },
            media: Some(MediaStats {
                rx: vec![RxStats {
                    flow: FlowId::new(5).unwrap(),
                    received: 100,
                    late: 2,
                    lost: 3,
                    duplicate: 4,
                    margin_us: Some(-5),
                    more: None,
                }],
                counters: DeviceCounters {
                    invalid: 6,
                    ..DeviceCounters::default()
                },
                cycle: Some(PacketTime::N12),
                max_lateness: Duration::from_micros(7),
                send_errors: 8,
                garbage_overruns: 9,
                packet: None,
                arrival_offset: None,
            }),
            protection: Vec::new(),
        };
        let cell = Arc::new(Mutex::new(Published {
            status,
            master: None,
        }));
        let expected = read_cell(&cell).status;
        let mut snapshot = try_status_cell(&cell).unwrap();
        assert_eq!(snapshot, expected);
        snapshot.media.as_mut().unwrap().rx[0].received = 999;
        assert_eq!(try_status_cell(&cell), Some(expected));
        {
            let mut held = cell.lock().unwrap();
            held.status.adoption = Adoption::Unadopted;
            held.status.media.as_mut().unwrap().rx[0].lost = 42;
            assert_eq!(try_status_cell(&cell), None);
        }
        assert_eq!(try_status_cell(&cell), Some(read_cell(&cell).status));
        let poisoned = std::panic::catch_unwind(|| {
            let mut held = cell.lock().unwrap();
            held.status.accepted_epoch = Epoch(10);
            panic!("poison the held status guard");
        });
        assert!(poisoned.is_err());
        assert!(cell.is_poisoned());
        let recovered = try_status_cell(&cell).unwrap();
        assert_eq!(recovered, read_cell(&cell).status);
        assert_eq!(recovered.accepted_epoch, Epoch(10));
        assert_eq!(recovered.adoption, Adoption::Unadopted);
        assert_eq!(recovered.media.unwrap().rx[0].lost, 42);
    }
}
