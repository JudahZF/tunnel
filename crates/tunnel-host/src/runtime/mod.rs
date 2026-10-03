//! Runners. The two runners are in the submodules [`thread`] and [`sim`].
//!
//! A [`Runtime`] is where the drivers of one host run. tunnel-device
//! assembles a device once, generic over `Runtime`, and the same code runs:
//!
//! - in production on [`thread::ThreadRuntime`]: one thread per driver,
//!   [`crate::net::udp::UdpNet`] and [`crate::clock::SystemClock`];
//! - in simulation on [`sim::SimRuntime`], the view of one simulated host
//!   in a [`sim::Scheduler`]: one thread for all drivers of all hosts,
//!   virtual time, and [`crate::net::sim::SimNet`].
//!
//! Assembly takes two steps, because drivers need each other's wakers:
//!
//! 1. [`Runtime::worker`] for each driver: a [`Worker`] with the waker of
//!    the driver and its network view.
//! 2. Make the channels ([`crate::link::channel`]) with those wakers, make
//!    each driver on its worker's network view, then [`Runtime::start`]
//!    each worker with its driver.

pub(crate) mod priority;
pub mod sim;
pub mod thread;

use std::io;
use std::sync::Arc;
use std::task::Waker;

use crate::clock::Clock;
use crate::driver::{Driver, DriverClass};
use crate::net::{Net, NetError};
use crate::random::Random;

/// Names one worker of a runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkerId(pub u32);

/// What a worker runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorkerSpec {
    /// A short name for diagnostics, and the production thread name, for
    /// example `"tunnel-ptp"`.
    pub name: &'static str,
    /// How production runs its thread.
    pub class: DriverClass,
}

/// A place for one driver, before it starts: its waker and its network
/// view. Bind the driver's sockets on `net`, give `waker` to the channels
/// that send to the driver, then pass the worker to [`Runtime::start`].
#[derive(Debug)]
pub struct Worker<N> {
    /// Wakes the driver: its next poll comes at once.
    pub waker: Waker,
    /// The driver's network view.
    pub net: N,
    id: WorkerId,
    spec: WorkerSpec,
}

impl<N> Worker<N> {
    /// A worker. Only runtimes make workers.
    pub const fn new(id: WorkerId, spec: WorkerSpec, waker: Waker, net: N) -> Self {
        Self {
            waker,
            net,
            id,
            spec,
        }
    }

    /// The worker's ID, for [`Runtime::stop`].
    pub const fn id(&self) -> WorkerId {
        self.id
    }

    /// What the worker runs.
    pub const fn spec(&self) -> WorkerSpec {
        self.spec
    }
}

/// A runtime error.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// The network view cannot be made.
    #[error(transparent)]
    Net(#[from] NetError),
    /// The OS cannot start a thread.
    #[error("cannot start a thread: {0}")]
    Spawn(#[source] io::Error),
    /// The worker does not belong to this runtime, or it started already.
    #[error("unknown worker {0:?}")]
    UnknownWorker(WorkerId),
}

/// Where the drivers of one host run.
pub trait Runtime {
    /// The network view of a driver.
    type Net: Net + 'static;

    /// The host's clock.
    fn clock(&self) -> Arc<dyn Clock>;

    /// A new random source. Production gives the OS generator; the
    /// simulation gives a seeded stream that differs per call, so runs
    /// repeat.
    fn random(&mut self) -> Box<dyn Random>;

    /// A place for one driver.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::Net`] when the network view cannot be made.
    fn worker(&mut self, spec: WorkerSpec) -> Result<Worker<Self::Net>, RuntimeError>;

    /// Starts `driver` on `worker`. It must be the driver that bound its
    /// sockets on `worker.net`. Its first poll comes at once.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::Spawn`] when production cannot start the thread, and
    /// [`RuntimeError::UnknownWorker`].
    fn start(
        &mut self,
        worker: Worker<Self::Net>,
        driver: Box<dyn Driver>,
    ) -> Result<(), RuntimeError>;

    /// Stops a worker: no more polls, then the driver and its network view
    /// are dropped, which closes its sockets. A simulated power-off stops
    /// every worker of a host. Does nothing for an unknown worker.
    fn stop(&mut self, worker: WorkerId);
}
