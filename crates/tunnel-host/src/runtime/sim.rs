//! The simulation runner: a deterministic scheduler in virtual time.
//!
//! One thread runs every driver of every simulated host. The scheduler
//! repeats:
//!
//! 1. Find the next event time: the earliest of the drivers' deadlines and
//!    the deliveries of datagrams in flight. A woken driver is due now.
//! 2. Move virtual time to it and deliver the datagrams due by then.
//! 3. Poll every due driver, in (host, worker) order, with its host's
//!    monotonic time. Polls can wake other drivers at the same instant;
//!    poll them too, until no driver is due. Too many rounds at one
//!    instant is a livelock: panic with the drivers' names.
//!
//! Nothing depends on the wall clock or thread timing, so a run with the
//! same seed and inputs gives the same result.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};
use std::time::Duration;

use tunnel_types::Instant;

use super::{Runtime, RuntimeError, Worker, WorkerId, WorkerSpec};
use crate::clock::Clock;
use crate::driver::Driver;
use crate::net::sim::{HostId, SimHost, SimNet};
use crate::random::{Random, SeededRandom};

/// The most polling rounds at one instant before the scheduler calls it a
/// livelock.
const MAX_ROUNDS: usize = 1_000;

/// The simulated world: virtual time, the [`SimNet`] and every driver.
pub struct Scheduler {
    net: SimNet,
    random: SeededRandom,
    /// Every worker, in (host, worker) order: the poll order.
    workers: BTreeMap<(HostId, WorkerId), Slot>,
    next_worker: u32,
}

/// One worker of the scheduler.
struct Slot {
    name: &'static str,
    ready: Arc<Ready>,
    /// The driver, once the worker started.
    running: Option<Running>,
}

struct Running {
    driver: Box<dyn Driver>,
    net: SimHost,
    /// The virtual time of the driver's deadline.
    due: Option<u64>,
}

/// The waker target of one worker: "poll me now".
#[derive(Debug, Default)]
struct Ready(AtomicBool);

impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let workers: Vec<_> = self
            .workers
            .iter()
            .map(|((host, worker), slot)| (host.0, worker.0, slot.name))
            .collect();
        f.debug_struct("Scheduler")
            .field("now", &self.now())
            .field("workers", &workers)
            .finish_non_exhaustive()
    }
}

impl Scheduler {
    /// An empty world at virtual time 0. `seed` seeds the network and every
    /// random source of [`Runtime::random`].
    pub fn new(seed: u64) -> Self {
        let mut random = SeededRandom::new(seed);
        Self {
            net: SimNet::new(random.next_u64()),
            random,
            workers: BTreeMap::new(),
            next_worker: 0,
        }
    }

    /// The simulated network: add hosts and set impairments with it.
    pub fn net(&self) -> &SimNet {
        &self.net
    }

    /// The virtual time.
    pub fn now(&self) -> Instant {
        self.net.now()
    }

    /// The runtime of one host, to assemble its drivers.
    pub fn host(&mut self, host: HostId) -> SimRuntime<'_> {
        SimRuntime {
            scheduler: self,
            host,
        }
    }

    /// Runs every event up to and including virtual time `until`, then
    /// sets the virtual time to `until`.
    pub fn run_until(&mut self, until: Instant) {
        while let Some(next) = self.next_event().filter(|&next| next <= until.as_nanos()) {
            self.run_at(next);
        }
        self.net.set_now(until.as_nanos());
    }

    /// Runs for `duration` of virtual time.
    pub fn run_for(&mut self, duration: Duration) {
        self.run_until(self.now().saturating_add(duration));
    }

    /// Runs the events of the next event time only, and returns that time;
    /// `None` when no event will ever come.
    pub fn step(&mut self) -> Option<Instant> {
        let next = self.next_event()?;
        self.run_at(next);
        Some(Instant::from_nanos(next))
    }

    /// The virtual time of the next event: now when a driver is woken, else
    /// the earliest delivery or deadline.
    fn next_event(&self) -> Option<u64> {
        let now = self.now().as_nanos();
        let mut running = self
            .workers
            .values()
            .filter_map(|slot| Some((slot, slot.running.as_ref()?)));
        if running
            .clone()
            .any(|(slot, _)| slot.ready.0.load(Ordering::Relaxed))
        {
            return Some(now);
        }
        let deadlines = running.by_ref().filter_map(|(_, run)| run.due);
        deadlines
            .chain(self.net.next_delivery())
            .min()
            .map(|next| next.max(now))
    }

    /// Moves virtual time to `at` and runs every round of that instant.
    ///
    /// # Panics
    ///
    /// On a livelock: drivers still due after [`MAX_ROUNDS`] rounds.
    fn run_at(&mut self, at: u64) {
        self.net.set_now(at);
        for _ in 0..MAX_ROUNDS {
            self.net.deliver_due();
            let due: Vec<(HostId, WorkerId)> = self
                .workers
                .iter()
                .filter(|(_, slot)| {
                    slot.running.as_ref().is_some_and(|run| {
                        // Clear the wake-up even when the deadline is due.
                        let woken = slot.ready.0.swap(false, Ordering::Relaxed);
                        woken || run.due.is_some_and(|due| due <= at)
                    })
                })
                .map(|(key, _)| *key)
                .collect();
            if due.is_empty() {
                return;
            }
            for key in due {
                let local = self.net.host_now(key.0);
                // A driver that an earlier poll of this round stopped is gone.
                let Some(run) = self
                    .workers
                    .get_mut(&key)
                    .and_then(|slot| slot.running.as_mut())
                else {
                    continue;
                };
                let deadline = run.driver.poll(local, &mut run.net);
                run.due = deadline.map(|deadline| self.net.virtual_at(key.0, deadline));
            }
        }
        let names: Vec<_> = self
            .workers
            .iter()
            .filter(|(_, slot)| {
                slot.ready.0.load(Ordering::Relaxed)
                    || slot
                        .running
                        .as_ref()
                        .and_then(|run| run.due)
                        .is_some_and(|due| due <= at)
            })
            .map(|((host, _), slot)| format!("{} on host {}", slot.name, host.0))
            .collect();
        panic!("livelock at virtual time {at} ns: {names:?} stay due");
    }
}

/// The [`Runtime`] of one simulated host.
#[derive(Debug)]
pub struct SimRuntime<'a> {
    scheduler: &'a mut Scheduler,
    host: HostId,
}

impl Runtime for SimRuntime<'_> {
    type Net = SimHost;

    fn clock(&self) -> Arc<dyn Clock> {
        self.scheduler.net.clock(self.host)
    }

    fn random(&mut self) -> Box<dyn Random> {
        Box::new(self.scheduler.random.fork())
    }

    fn worker(&mut self, spec: WorkerSpec) -> Result<Worker<SimHost>, RuntimeError> {
        let scheduler = &mut *self.scheduler;
        scheduler.next_worker += 1;
        let id = WorkerId(scheduler.next_worker);
        let ready = Arc::new(Ready::default());
        let waker = Waker::from(Arc::clone(&ready));
        let net = scheduler.net.view(self.host, waker.clone());
        scheduler.workers.insert(
            (self.host, id),
            Slot {
                name: spec.name,
                ready,
                running: None,
            },
        );
        Ok(Worker::new(id, spec, waker, net))
    }

    fn start(
        &mut self,
        worker: Worker<SimHost>,
        driver: Box<dyn Driver>,
    ) -> Result<(), RuntimeError> {
        let id = worker.id();
        let slot = self
            .scheduler
            .workers
            .get_mut(&(self.host, id))
            .filter(|slot| slot.running.is_none())
            .ok_or(RuntimeError::UnknownWorker(id))?;
        slot.running = Some(Running {
            driver,
            net: worker.net,
            due: None,
        });
        slot.ready.0.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn stop(&mut self, worker: WorkerId) {
        self.scheduler.workers.remove(&(self.host, worker));
    }
}
