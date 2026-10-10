//! The driver model: the seam between tunnel-host and tunnel-device.
//!
//! Every runtime component is a [`Driver`]: a poll-style wrapper around
//! sans-IO state machines. A runner calls [`Driver::poll`] with the current
//! monotonic time and the driver's network view, and the driver returns its
//! next deadline. The same driver code runs in two ways:
//!
//! - production: one thread per driver, real UDP sockets and the system
//!   clock (`runtime::ThreadRuntime`);
//! - simulation: one thread for every driver of every simulated device, in
//!   virtual time, over the simulated network (`runtime::Scheduler`).

use tunnel_types::Instant;

use crate::net::Net;

/// One runtime component.
///
/// A driver owns its state machines and the sockets that it bound on its
/// network view at construction. A runner keeps the driver and that view
/// together, and calls [`Driver::poll`]:
///
/// - at the deadline that the last poll returned, or later;
/// - earlier, when the driver's waker was woken: a datagram arrived on a
///   socket that was bound with `wake: true`, or another component sent it
///   a message through a [`crate::link::Mailbox`].
///
/// A driver must not assume that a poll means that its deadline has come,
/// or that a wake-up has a cause: it checks its inputs and its timers each
/// time. It must never block.
pub trait Driver: Send {
    /// Does every piece of work that is due at `now`: reads each datagram
    /// that waits on its sockets until [`Net::recv`] gives `None`, reads its
    /// inboxes, runs the timers that are due, and sends what its state
    /// machines give.
    ///
    /// `now` is the host's monotonic time ([`crate::clock::Clock::now`]).
    /// `net` is the network view that the driver bound its sockets on.
    ///
    /// Returns the next deadline. `None` means: no timer, wait for a
    /// wake-up only.
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant>;

    /// The period of the driver's work, for an OS that schedules real-time
    /// threads by period: macOS `THREAD_TIME_CONSTRAINT_POLICY` wants the
    /// cycle time ([PROF-35]). The production runner promotes a
    /// [`DriverClass::Realtime`] thread again when it changes. `None`: no
    /// period.
    fn period(&self) -> Option<Period> {
        None
    }
}

/// The period of a real-time driver: `frames` samples at `rate` Hz.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Period {
    /// Samples per cycle: B ([PROF-38]).
    pub frames: u32,
    /// The sample rate in Hz.
    pub rate: u32,
}

/// How a production runner runs the thread of a driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DriverClass {
    /// A normal thread that sleeps until its deadline or a wake-up.
    Normal,
    /// The network thread that drives the host cycle (09 section 4.6): real
    /// time priority ([PROF-35]) and a precise wait for the deadline. The
    /// simulation treats it like any other driver.
    Realtime,
    /// The PTP driver. It reads the send timestamp of a Sync or `Delay_Req`
    /// just before the send, so a preemption between the two moves t1 or
    /// t3. On Linux it asks for `SCHED_FIFO` at
    /// [`crate::runtime::priority::PTP`], above the network thread, and
    /// sleeps like a normal thread: it never spins. Elsewhere, and in the
    /// simulation, it runs as [`DriverClass::Normal`].
    Timing,
}
