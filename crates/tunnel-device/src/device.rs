//! The production device.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;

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
    ClockState, DeviceId, Epoch, Grandmaster, LinkState, SampleRate, SystemId, TableVersion,
};

use crate::assembly::assemble_with;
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
}

/// One Tunnel device on this host, on real sockets and threads.
pub struct Device {
    id: DeviceId,
    runtime: ThreadRuntime,
    workers: Vec<WorkerId>,
    status: StatusCell,
    port: Option<ProductPort>,
    clock: PtpClock,
    store: Arc<FileStore>,
    /// The path A address, for the mDNS of clients.
    interface: Ipv4Addr,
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
        Self::start_with(config, state_dir, app, None)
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
        Self::start_with(config, state_dir, app, Some(backend))
    }

    fn start_with(
        config: DeviceConfig,
        state_dir: &Path,
        app: Box<dyn AudioApp>,
        backend: Option<PacketBackend>,
    ) -> Result<Self, DeviceError> {
        let store = Arc::new(FileStore::open(state_dir).map_err(|source| StoreError::Io {
            key: StoreKey::DeviceId,
            source,
        })?);
        let interface = config.interfaces.a.address;
        let mut runtime = ThreadRuntime::new(config.interfaces);
        let discovery = MdnsDiscovery::new(interface)?;
        let shared: Arc<dyn Store> = store.clone();
        let parts = assemble_with(
            &mut runtime,
            config,
            shared,
            Box::new(discovery),
            app,
            backend,
        )?;
        Ok(Self {
            id: parts.device,
            runtime,
            workers: parts.workers,
            status: parts.status,
            port: Some(parts.port),
            clock: parts.clock,
            store,
            interface,
        })
    }

    /// The device ID.
    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// The device's state now.
    pub fn status(&self) -> DeviceStatus {
        read_cell(&self.status).status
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

    /// Stops the device: withdraws mDNS, stops every thread and closes every
    /// socket. The stored state stays.
    pub fn shutdown(mut self) {
        for worker in self.workers.drain(..) {
            self.runtime.stop(worker);
        }
    }
}
