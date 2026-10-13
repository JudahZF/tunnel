//! Tunnel host runtime: the std layer under the host library.
//!
//! The sans-IO crates of tunnel-core take events and return actions. This
//! crate gives them time, sockets, threads and storage, and runs the data
//! plane. tunnel-device adds the control plane and the public Device and
//! Client API on top. The design is in `docs/architecture.md`.
//!
//! # Drivers
//!
//! Every runtime component is a [`driver::Driver`]: `poll(now, net)` does
//! the work that is due and returns the next deadline. The same drivers run
//! in production ([`runtime::thread::ThreadRuntime`], one thread each,
//! [`net::udp::UdpNet`]) and in simulation ([`runtime::sim::Scheduler`],
//! virtual time, [`net::sim::SimNet`]).
//!
//! The data plane drivers are here:
//!
//! - [`ptp::driver::PtpDriver`]: the clock state machine on the PTP
//!   sockets; it disciplines the software PTP clock ([`ptp_clock`]).
//! - [`media::driver::MediaDriver`]: the host cycle (09 section 4.6) on the
//!   real-time network thread, with the app's [`audio::AudioApp`], and an
//!   optional native packet RX backend ([`media::packet`]).
//! - [`product::driver::ProductDriver`]: the product channel.
//!
//! The hardware class (Qubit 2) adds [`mac`]: the PS driver of the PL MAC
//! (timestamp queues, frame port, TAP bridge) and the PHY bring-up. Its
//! timestamps reach the PTP driver through [`ptp::hardware`], which steers
//! the PL clock through [`ptp::fabric`]; [`pl`] programs the PL media
//! engine. Each has a model for the simulation.
//!
//! # Real time
//!
//! The media driver's cycle never allocates, frees, locks or blocks
//! ([PROF-36]). The control thread builds each change with tunnel-media's
//! two-phase API and hands it over through wait-free rings
//! ([`media::handle::MediaHandle`]); what the cycle stops using comes back
//! the same way and is freed there. The PTP clock is read lock-free
//! ([`ptp_clock::PtpClock`]).
//!
//! # Seams with tunnel-device
//!
//! The control driver of tunnel-device uses these modules: [`driver`],
//! [`clock`], [`ptp_clock`], [`net`] (the trait and its types), [`config`],
//! [`store`], [`records`], [`random`], [`link`], [`runtime`] (the trait),
//! [`ptp::messages`], [`product::messages`], [`product::port`],
//! [`media::types`], [`media::handle`], [`media::packet`] and [`audio`]
//! (the API).

pub mod audio;
#[cfg(target_os = "linux")]
pub mod board;
pub mod clock;
pub mod config;
pub mod driver;
pub mod link;
pub mod mac;
pub mod media;
pub mod net;
pub mod pl;
pub mod product;
pub mod ptp;
pub mod ptp_clock;
pub mod random;
pub mod records;
pub mod runtime;
pub mod store;
