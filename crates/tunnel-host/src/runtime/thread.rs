//! The production runner: one thread per driver.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Wake, Waker};
use std::thread::{self, JoinHandle, Thread};
use std::time::Duration;

use tunnel_types::Instant;

use super::priority::{self, Promotion};
use super::{Runtime, RuntimeError, Worker, WorkerId, WorkerSpec};
use crate::clock::{Clock, SystemClock};
use crate::driver::{Driver, DriverClass, Period};
use crate::net::Interfaces;
use crate::net::udp::UdpNet;
use crate::random::{OsRandom, Random};

/// A real-time thread sleeps until this long before its deadline, then
/// spins. Linux gives a real-time thread no timer slack, so its sleep ends
/// within tens of µs; a refused promotion leaves the default slack of
/// 50 µs. A longer spin would take most of a 125 µs or 250 µs cycle. The
/// high-resolution timer of Windows ends its waits within about 0.5 ms.
#[cfg(not(windows))]
const SPIN: Duration = Duration::from_micros(50);
#[cfg(windows)]
const SPIN: Duration = Duration::from_micros(500);

/// The longest single sleep of a real-time thread on Windows: its timer
/// does not see wake-ups, so the thread looks at its flags this often.
#[cfg(windows)]
const TIMER_SLICE: Duration = Duration::from_millis(5);

/// The period of the first real-time promotion. Media has no rate before
/// adoption; the default cycle at 48 kHz is the shortest period that the
/// thread must meet. The driver's own period replaces it ([PROF-35]).
const FIRST_PERIOD: Period = Period {
    frames: 12,
    rate: 48_000,
};

/// Runs each driver on its own thread with [`UdpNet`],
/// [`crate::clock::SystemClock`] and [`crate::random::OsRandom`].
///
/// A thread polls its driver, then sleeps until the deadline or a wake-up
/// (`std::thread::park_timeout`). A [`crate::driver::DriverClass::Realtime`]
/// thread asks for real-time priority with the mechanism of its OS
/// ([PROF-35]): `SCHED_FIFO` 80 or the highest permitted on Linux, a time
/// constraint with the driver's cycle period on macOS (again when the period
/// changes), MMCSS "Pro Audio" at critical priority on Windows. It reports
/// the result in its diagnostics, runs on after a refusal, and waits for its
/// deadline precisely: on Windows with a high-resolution waitable timer.
/// Dropping the runtime stops and joins every thread.
///
/// Memory is not locked (`mlockall`, [PROF-35] on Linux): with
/// `MCL_FUTURE`, every later allocation fails once the locked memory
/// reaches `RLIMIT_MEMLOCK`, which is small for unprivileged users.
#[derive(Debug)]
pub struct ThreadRuntime {
    interfaces: Interfaces,
    clock: Arc<SystemClock>,
    next: u32,
    /// Workers made and not started yet.
    waiting: BTreeMap<WorkerId, Arc<Signal>>,
    running: BTreeMap<WorkerId, (Arc<Signal>, JoinHandle<()>)>,
    diagnostics: Arc<Mutex<Vec<String>>>,
}

/// The wake-up and stop flags of one driver thread: its waker's target.
#[derive(Debug, Default)]
struct Signal {
    woken: AtomicBool,
    stop: AtomicBool,
    thread: OnceLock<Thread>,
}

impl Signal {
    /// Unparks the thread once it runs. A wake before that is kept in the
    /// flag, which the thread reads before it parks.
    fn unpark(&self) {
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.unpark();
    }
}

impl ThreadRuntime {
    /// A runtime whose drivers bind on `interfaces`.
    pub fn new(interfaces: Interfaces) -> Self {
        Self {
            interfaces,
            clock: Arc::new(SystemClock::new()),
            next: 0,
            waiting: BTreeMap::new(),
            running: BTreeMap::new(),
            diagnostics: Arc::default(),
        }
    }

    /// What the threads reported so far: the real-time priority that each
    /// real-time thread got, or the refusal ([PROF-35]).
    pub fn diagnostics(&self) -> Vec<String> {
        self.diagnostics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Runtime for ThreadRuntime {
    type Net = UdpNet;

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock) as Arc<dyn Clock>
    }

    fn random(&mut self) -> Box<dyn Random> {
        Box::new(OsRandom)
    }

    fn worker(&mut self, spec: WorkerSpec) -> Result<Worker<UdpNet>, RuntimeError> {
        self.next += 1;
        let id = WorkerId(self.next);
        let signal = Arc::new(Signal::default());
        let waker = Waker::from(Arc::clone(&signal));
        let net = UdpNet::new(self.clock(), self.interfaces, waker.clone());
        self.waiting.insert(id, signal);
        Ok(Worker::new(id, spec, waker, net))
    }

    fn start(
        &mut self,
        worker: Worker<UdpNet>,
        driver: Box<dyn Driver>,
    ) -> Result<(), RuntimeError> {
        let id = worker.id();
        let spec = worker.spec();
        let signal = self
            .waiting
            .remove(&id)
            .ok_or(RuntimeError::UnknownWorker(id))?;
        let run = Run {
            spec,
            driver,
            net: worker.net,
            clock: Arc::clone(&self.clock),
            signal: Arc::clone(&signal),
            diagnostics: Arc::clone(&self.diagnostics),
        };
        let thread = thread::Builder::new()
            .name(spec.name.to_owned())
            .spawn(move || run.run())
            .map_err(RuntimeError::Spawn)?;
        self.running.insert(id, (signal, thread));
        Ok(())
    }

    fn stop(&mut self, worker: WorkerId) {
        self.waiting.remove(&worker);
        if let Some((signal, thread)) = self.running.remove(&worker) {
            signal.stop.store(true, Ordering::Release);
            signal.unpark();
            // A driver that panicked has stopped already.
            let _ = thread.join();
        }
    }
}

impl Drop for ThreadRuntime {
    fn drop(&mut self) {
        let workers: Vec<_> = self.running.keys().copied().collect();
        for (signal, _) in self.running.values() {
            signal.stop.store(true, Ordering::Release);
            signal.unpark();
        }
        for worker in workers {
            self.stop(worker);
        }
    }
}

/// What a driver thread owns.
struct Run {
    spec: WorkerSpec,
    driver: Box<dyn Driver>,
    net: UdpNet,
    clock: Arc<SystemClock>,
    signal: Arc<Signal>,
    diagnostics: Arc<Mutex<Vec<String>>>,
}

impl Run {
    fn run(mut self) {
        let _ = self.signal.thread.set(thread::current());
        let realtime = self.spec.class == DriverClass::Realtime;
        let mut _promotion = realtime.then(|| self.promote(FIRST_PERIOD)).flatten();
        let timer = Timer::new(realtime, &self.diagnostics);
        let mut period = None;
        while !self.signal.stop.load(Ordering::Acquire) {
            self.signal.woken.store(false, Ordering::Release);
            let deadline = self.driver.poll(self.clock.now(), &mut self.net);
            // macOS schedules by period: promote again with the driver's.
            if cfg!(target_os = "macos") && realtime && self.driver.period() != period {
                period = self.driver.period();
                if let Some(period) = period {
                    _promotion = self.promote(period);
                }
            }
            self.wait(deadline, &timer);
        }
    }

    /// Asks for real-time priority ([PROF-35]). The result goes to the
    /// diagnostics; after a refusal the thread runs on at normal priority.
    fn promote(&self, period: Period) -> Option<Promotion> {
        let name = self.spec.name;
        let (message, promotion) = match priority::promote(priority::NETWORK, period) {
            Ok(promotion) => (
                format!("{name}: real-time priority: {}", promotion.granted),
                Some(promotion),
            ),
            Err(error) => {
                let message = format!("{name}: real-time priority refused: {error}");
                eprintln!("tunnel: {message}");
                (message, None)
            }
        };
        self.diagnostics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message);
        promotion
    }

    /// Waits until the deadline, a wake-up or a stop. A real-time thread
    /// sleeps until [`SPIN`] before the deadline and spins the rest, so it
    /// starts its cycle on time (09 section 4.6).
    fn wait(&self, deadline: Option<Instant>, timer: &Timer) {
        let signal = &self.signal;
        let interrupted =
            || signal.woken.load(Ordering::Acquire) || signal.stop.load(Ordering::Acquire);
        let Some(deadline) = deadline else {
            if !interrupted() {
                thread::park();
            }
            return;
        };
        loop {
            if interrupted() {
                return;
            }
            let left = deadline.saturating_since(self.clock.now());
            match self.spec.class {
                _ if left.is_zero() => return,
                DriverClass::Normal => {
                    thread::park_timeout(left);
                    return;
                }
                DriverClass::Realtime if left > SPIN => timer.sleep(left.saturating_sub(SPIN)),
                DriverClass::Realtime => std::hint::spin_loop(),
            }
        }
    }
}

/// How a real-time thread sleeps before it spins.
///
/// `park_timeout` wakes on a wake-up. On Windows it rounds up to whole
/// milliseconds and then to the system timer period (15.6 ms by default),
/// so a real-time thread there sleeps on a high-resolution waitable timer
/// in slices of [`TIMER_SLICE`] ([PROF-35]). Without that timer (before
/// Windows 10 1803) it spins.
#[derive(Debug)]
struct Timer {
    #[cfg(windows)]
    high_resolution: Option<tunnel_os::windows::HighResolutionTimer>,
}

impl Timer {
    fn new(realtime: bool, diagnostics: &Mutex<Vec<String>>) -> Self {
        #[cfg(windows)]
        {
            let high_resolution = realtime
                .then(tunnel_os::windows::HighResolutionTimer::new)
                .transpose()
                .unwrap_or_else(|error| {
                    diagnostics
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(format!(
                            "no high-resolution timer, the thread spins: {error}"
                        ));
                    None
                });
            Self { high_resolution }
        }
        #[cfg(not(windows))]
        {
            let _ = (realtime, diagnostics);
            Self {}
        }
    }

    /// Sleeps up to `duration`, or less: the caller looks at the time and
    /// its flags again.
    #[cfg_attr(
        not(windows),
        expect(clippy::unused_self, reason = "the timer is Windows only")
    )]
    fn sleep(&self, duration: Duration) {
        #[cfg(windows)]
        {
            if let Some(timer) = &self.high_resolution
                && timer.sleep(duration.min(TIMER_SLICE)).is_ok()
            {
                return;
            }
            std::hint::spin_loop();
        }
        #[cfg(not(windows))]
        thread::park_timeout(duration);
    }
}
