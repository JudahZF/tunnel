//! The simulated system: many devices on one simulated network, in virtual
//! time.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use tunnel_host::audio::AudioApp;
use tunnel_host::audio::apps::Silence;
use tunnel_host::clock::Clock;
use tunnel_host::media::packet::PacketBackend;
use tunnel_host::net::Interfaces;
use tunnel_host::net::sim::{HostClock, HostId, HostSpec, SimNet};
use tunnel_host::product::port::ProductPort;
use tunnel_host::ptp_clock::PtpClock;
use tunnel_host::runtime::sim::Scheduler;
use tunnel_host::runtime::{Runtime, WorkerId};
use tunnel_host::store::MemoryStore;
use tunnel_types::{DeviceId, ErrorCode, Instant, Interface, SampleRate, SystemId};

use crate::assembly::{Class, assemble};
use crate::client::{Client, ClientConfig, ClientError, ClientIdentity, Credentials, Pending};
use crate::config::DeviceConfig;
use crate::control::{StatusCell, read_cell};
use crate::device::ProtectSwitch;
use crate::device::{DeviceError, DeviceStatus};
use crate::discovery::SimDiscoveryHub;
use crate::hardware::{SimHardware, SimPl};

/// The step of [`SimSystem::run_until`] between two checks.
const CHECK_STEP: Duration = Duration::from_millis(10);

/// The step of [`SimSystem::wait`] between two checks.
const WAIT_STEP: Duration = Duration::from_millis(1);

/// How long [`SimSystem::create_system`] waits.
const CREATE_LIMIT: Duration = Duration::from_secs(5);

/// How long [`SimSystem::adopt`] waits: adoption is a long request.
const ADOPT_LIMIT: Duration = Duration::from_secs(15);

/// How long [`SimSystem::adopt`] waits before it asks again after `BUSY`.
const BUSY_RETRY: Duration = Duration::from_millis(500);

/// Names a device of a [`SimSystem`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceIndex(pub usize);

/// One simulated device.
pub struct SimDeviceSpec {
    /// Its configuration.
    pub config: DeviceConfig,
    /// Its host clock against virtual time.
    pub clock: HostClock,
    /// Its app.
    pub app: Box<dyn AudioApp>,
}

impl SimDeviceSpec {
    /// A host library device ([`DeviceConfig::host`]) with path A address
    /// `address` in a /24, the default ports, an exact clock and a silent
    /// app.
    pub fn host(name: &str, address: [u8; 4]) -> Self {
        let interfaces = Interfaces {
            a: Interface {
                address: address.into(),
                prefix: 24,
            },
            b: None,
        };
        Self {
            config: DeviceConfig::host(name, interfaces),
            clock: HostClock::default(),
            app: Box::new(Silence),
        }
    }
}

/// One device of the simulated system.
struct SimDevice {
    host: HostId,
    config: DeviceConfig,
    store: MemoryStore,
    id: DeviceId,
    /// Empty while the power is off.
    workers: Vec<WorkerId>,
    status: StatusCell,
    port: Option<ProductPort>,
    switches: Option<Receiver<ProtectSwitch>>,
    /// The PL models of a hardware-class device.
    pl: Option<SimPl>,
    /// The host's clock and the device's software PTP clock.
    host_clock: Arc<dyn Clock>,
    clock: PtpClock,
}

/// Many simulated devices on one simulated network, in virtual time. Each
/// device has its own host, clock, store and discovery member, and runs
/// the same assembly as a production [`crate::Device`].
pub struct SimSystem {
    scheduler: Scheduler,
    hub: SimDiscoveryHub,
    devices: Vec<SimDevice>,
}

impl SimSystem {
    /// An empty system at virtual time 0. The same seed and the same calls
    /// give the same run.
    pub fn new(seed: u64) -> Self {
        Self {
            scheduler: Scheduler::new(seed),
            hub: SimDiscoveryHub::new(),
            devices: Vec::new(),
        }
    }

    /// The simulated network: impairments, filters, captures.
    pub fn net(&self) -> &SimNet {
        self.scheduler.net()
    }

    /// The virtual time.
    pub fn now(&self) -> Instant {
        self.scheduler.now()
    }

    /// Adds a host and starts a device on it.
    ///
    /// # Errors
    ///
    /// The [`DeviceError`] of the assembly.
    pub fn add_device(&mut self, spec: SimDeviceSpec) -> Result<DeviceIndex, DeviceError> {
        self.add_device_with(spec, None)
    }

    /// As [`SimSystem::add_device`], with a packet backend, as
    /// [`crate::Device::start_with_packet_rx`] starts it. A power cycle
    /// restarts the device without it.
    ///
    /// # Errors
    ///
    /// The [`DeviceError`] of the assembly.
    pub fn add_device_with_packet_rx(
        &mut self,
        spec: SimDeviceSpec,
        backend: PacketBackend,
    ) -> Result<DeviceIndex, DeviceError> {
        self.add_device_with(spec, Some(backend))
    }

    /// Adds a hardware-class device (`crate::hardware`): its PTP driver
    /// uses the MAC timestamp model and steers the fabric clock model
    /// through the board clock driver, and its committed flows program
    /// the PL media engine model through the board engine driver. The
    /// configuration should come from [`DeviceConfig::hardware`] with
    /// `hardware.shape`. [`SimSystem::pl`] gives the models.
    ///
    /// # Errors
    ///
    /// [`DeviceError::Hardware`] when the configuration does not fit the
    /// engine, and the other [`DeviceError`]s of the assembly.
    pub fn add_hardware_device(
        &mut self,
        spec: SimDeviceSpec,
        hardware: SimHardware,
    ) -> Result<DeviceIndex, DeviceError> {
        let host = self.add_host(&spec);
        let pl = SimPl::new(self.scheduler.host(host).clock(), &spec.config, hardware);
        self.start(host, spec, Some(pl), None)
    }

    fn add_device_with(
        &mut self,
        spec: SimDeviceSpec,
        backend: Option<PacketBackend>,
    ) -> Result<DeviceIndex, DeviceError> {
        let host = self.add_host(&spec);
        self.start(host, spec, None, backend)
    }

    fn add_host(&self, spec: &SimDeviceSpec) -> HostId {
        self.scheduler.net().add_host(HostSpec {
            name: spec.config.info.name.clone(),
            interfaces: spec.config.interfaces,
            clock: spec.clock,
        })
    }

    fn start(
        &mut self,
        host: HostId,
        spec: SimDeviceSpec,
        pl: Option<SimPl>,
        backend: Option<PacketBackend>,
    ) -> Result<DeviceIndex, DeviceError> {
        let SimDeviceSpec { config, app, .. } = spec;
        let class = match &pl {
            Some(pl) => Class::Hardware(pl.parts(&config)?),
            None => Class::Host(backend),
        };
        let store = MemoryStore::new();
        let parts = assemble(
            &mut self.scheduler.host(host),
            config.clone(),
            Arc::new(store.clone()),
            Box::new(self.hub.join()),
            app,
            class,
        )?;
        self.devices.push(SimDevice {
            host,
            config,
            store,
            id: parts.device,
            workers: parts.workers,
            status: parts.status,
            port: Some(parts.port),
            switches: Some(parts.switches),
            pl,
            host_clock: self.scheduler.host(host).clock(),
            clock: parts.clock,
        });
        Ok(DeviceIndex(self.devices.len() - 1))
    }

    /// The PL models of a hardware-class device; `None` for the host class.
    pub fn pl(&self, device: DeviceIndex) -> Option<&SimPl> {
        self.devices[device.0].pl.as_ref()
    }

    /// A device's PTP time now in ns: its fabric clock on the hardware
    /// class, its software PTP clock on the host class. `None` before it
    /// has a time.
    pub fn ptp_now_ns(&self, device: DeviceIndex) -> Option<i128> {
        let entry = &self.devices[device.0];
        if let Some(pl) = &entry.pl {
            return pl.fabric.now_ns();
        }
        let ptp = entry.clock.mapping().ptp(entry.host_clock.now())?;
        i128::try_from(ptp.as_nanos()).ok()
    }

    /// A device's state now.
    ///
    /// # Panics
    ///
    /// For an index that [`SimSystem::add_device`] did not return; the same
    /// holds for every method that takes a [`DeviceIndex`].
    pub fn status(&self, device: DeviceIndex) -> DeviceStatus {
        read_cell(&self.devices[device.0].status).status
    }

    /// A device's host, for impairments.
    pub fn host(&self, device: DeviceIndex) -> HostId {
        self.devices[device.0].host
    }

    /// A device's store, to read or damage it ([PROF-24] tests).
    pub fn store(&self, device: DeviceIndex) -> &MemoryStore {
        &self.devices[device.0].store
    }

    /// The app's port to a device's product channel. `Some` once per power
    /// on.
    pub fn take_product_port(&mut self, device: DeviceIndex) -> Option<ProductPort> {
        self.devices[device.0].port.take()
    }

    /// A device's protected-group switches, as
    /// [`crate::Device::take_protect_switches`]. `Some` once per power on.
    pub fn take_protect_switches(
        &mut self,
        device: DeviceIndex,
    ) -> Option<Receiver<ProtectSwitch>> {
        self.devices[device.0].switches.take()
    }

    /// Cuts a device's power: stops every driver; the store stays.
    pub fn power_off(&mut self, device: DeviceIndex) {
        let entry = &mut self.devices[device.0];
        let mut runtime = self.scheduler.host(entry.host);
        for worker in entry.workers.drain(..) {
            runtime.stop(worker);
        }
        entry.port = None;
    }

    /// Powers a device on again with `app`: the same host, config and store
    /// ([ROUTE-32]); a hardware-class device keeps its PL models (its
    /// assembly resets the engine) and gets no packet backend of its own.
    ///
    /// # Errors
    ///
    /// The [`DeviceError`] of the assembly.
    pub fn power_on(
        &mut self,
        device: DeviceIndex,
        app: Box<dyn AudioApp>,
    ) -> Result<(), DeviceError> {
        self.power_off(device);
        let entry = &mut self.devices[device.0];
        let class = match &entry.pl {
            Some(pl) => Class::Hardware(pl.parts(&entry.config)?),
            None => Class::Host(None),
        };
        let parts = assemble(
            &mut self.scheduler.host(entry.host),
            entry.config.clone(),
            Arc::new(entry.store.clone()),
            Box::new(self.hub.join()),
            app,
            class,
        )?;
        entry.workers = parts.workers;
        entry.status = parts.status;
        entry.port = Some(parts.port);
        entry.switches = Some(parts.switches);
        entry.clock = parts.clock;
        Ok(())
    }

    /// A client on the host of device `on`.
    ///
    /// # Errors
    ///
    /// The errors of [`Client::start`].
    pub fn client(&mut self, on: DeviceIndex, config: ClientConfig) -> Result<Client, ClientError> {
        let host = self.devices[on.0].host;
        Client::start(
            &mut self.scheduler.host(host),
            config,
            Some(Box::new(self.hub.join())),
        )
    }

    /// A client that acts as `device`: its device ID and system key. It
    /// starts with the master that the device knows, and finds a new one by
    /// the simulated mDNS.
    ///
    /// # Errors
    ///
    /// [`DeviceError::NotAdopted`], and the errors of starting the client.
    pub fn device_client(&mut self, device: DeviceIndex) -> Result<Client, DeviceError> {
        let entry = &self.devices[device.0];
        let credentials = Credentials::from_store(&entry.store)?.ok_or(DeviceError::NotAdopted)?;
        let config = ClientConfig {
            identity: ClientIdentity::Device(entry.id),
            credentials: Some(credentials),
            master: read_cell(&entry.status).master,
        };
        Ok(self.client(device, config)?)
    }

    /// Runs for `duration` of virtual time.
    pub fn run_for(&mut self, duration: Duration) {
        self.scheduler.run_for(duration);
    }

    /// Runs until `done` is true, for at most `limit` of virtual time.
    /// Returns whether `done` became true. `done` is checked every 10 ms of
    /// virtual time.
    pub fn run_until(&mut self, limit: Duration, mut done: impl FnMut(&Self) -> bool) -> bool {
        let end = self.now().saturating_add(limit);
        loop {
            if done(self) {
                return true;
            }
            let now = self.now();
            if now >= end {
                return false;
            }
            self.scheduler
                .run_for(end.saturating_since(now).min(CHECK_STEP));
        }
    }

    /// Runs until the reply of `pending` comes, for at most `limit` of
    /// virtual time.
    ///
    /// # Errors
    ///
    /// The request's error, or [`ClientError::Timeout`].
    pub fn wait<T>(&mut self, mut pending: Pending<T>, limit: Duration) -> Result<T, ClientError> {
        let end = self.now().saturating_add(limit);
        loop {
            if let Some(reply) = pending.try_take() {
                return reply;
            }
            let now = self.now();
            if now >= end {
                return Err(ClientError::Timeout);
            }
            self.scheduler
                .run_for(end.saturating_since(now).min(WAIT_STEP));
        }
    }

    /// Creates a system on `device` with `CreateSystem` over its loopback
    /// ([DISC-09]), and runs until the reply.
    ///
    /// # Errors
    ///
    /// The request's [`ClientError`].
    pub fn create_system(
        &mut self,
        device: DeviceIndex,
        rate: SampleRate,
    ) -> Result<SystemId, ClientError> {
        let port = self.devices[device.0].config.ports.control;
        let client = self.client(
            device,
            ClientConfig {
                identity: ClientIdentity::Random,
                credentials: None,
                master: None,
            },
        )?;
        let pending =
            client.create_system(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port), rate, None);
        self.wait(pending, CREATE_LIMIT)
    }

    /// Adopts `device` into the system of `master` with an `AdoptRequest`
    /// from `master` acting as a client, and runs until the reply.
    ///
    /// `AdoptRequest` takes its turn in the master's queue ([ROUTE-03]).
    /// While the master answers `BUSY` (for example during its rebuild
    /// after a new system starts, [ROUTE-24]), this asks again every
    /// 500 ms, for at most 15 s.
    ///
    /// # Errors
    ///
    /// The request's [`ClientError`]; [`ClientError::NoCredentials`] when
    /// `master` is not adopted.
    pub fn adopt(&mut self, master: DeviceIndex, device: DeviceIndex) -> Result<(), ClientError> {
        let client = self.device_client(master).map_err(|error| match error {
            DeviceError::Client(error) => error,
            _ => ClientError::NoCredentials,
        })?;
        let target = &self.devices[device.0];
        let id = target.id;
        let address = SocketAddrV4::new(
            target.config.interfaces.a.address,
            target.config.ports.control,
        );
        let end = self.now().saturating_add(ADOPT_LIMIT);
        loop {
            let pending = client.adopt(id, address);
            match self.wait(pending, ADOPT_LIMIT) {
                Err(ClientError::Rejected(error))
                    if error.code.effective() == ErrorCode::Busy && self.now() < end =>
                {
                    self.run_for(BUSY_RETRY);
                }
                result => return result,
            }
        }
    }
}
