//! Tunnel device: the control plane and the public API of the host
//! library.
//!
//! - [`Device`]: one Tunnel device on this host (09 section 5.3), on real
//!   sockets and threads. It runs the control driver
//!   ([`control::ControlDriver`]: device agent and master runtime) with the
//!   data plane drivers of tunnel-host.
//! - [`Client`]: requests to the master: create a system, adopt, release,
//!   routes, queries, handover, backup, system config and telemetry.
//! - [`SimSystem`]: many simulated devices on a simulated network, in
//!   virtual time, for tests of adoption, routing, handover and master
//!   loss without root or a real network.
//!
//! A device is assembled once, generic over `tunnel_host::runtime::Runtime`,
//! so production and simulation run the same code. The design is in
//! `docs/architecture.md`.
//!
//! The control driver runs the sans-IO state machines of tunnel-control
//! (envelope, request tracker, duplicate cache, adoption) and
//! tunnel-routing (device routing always, the routing master while the PTP
//! driver reports authority). Every device can act as a client of its
//! master with its own device ID and system key ([CTL-12], [DISC-36]).
//!
//! # A simulated system in a few lines
//!
//! ```
//! use std::time::Duration;
//! use tunnel_device::{SimDeviceSpec, SimSystem};
//! use tunnel_types::{ClockState, Path, SampleRate};
//!
//! let mut sim = SimSystem::new(1);
//! let a = sim.add_device(SimDeviceSpec::host("a", [10, 0, 0, 1]))?;
//! let b = sim.add_device(SimDeviceSpec::host("b", [10, 0, 0, 2]))?;
//! sim.create_system(a, SampleRate::Hz48000)?;
//! sim.adopt(a, b)?;
//! sim.run_for(Duration::from_secs(5));
//! assert_eq!(sim.status(b).clock, Some(ClockState::Locked));
//! assert!(sim.status(b).registered);
//!
//! // Master loss with no backup: b claims and becomes master (05 section
//! // 5.4).
//! sim.net().set_link_up(sim.host(a), Path::A, false);
//! assert!(sim.run_until(Duration::from_secs(5), |sim| sim.status(b).master));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod assembly;
pub mod client;
pub mod config;
pub mod control;
pub mod device;
pub mod discovery;
pub mod hardware;
pub mod sim;

pub use client::{Client, ClientConfig, ClientError, ClientIdentity, Credentials, Pending};
pub use config::DeviceConfig;
pub use device::{Adoption, Device, DeviceError, DeviceStatus, ProtectSwitch};
pub use discovery::{
    Discovery, DiscoveryError, DiscoveryEvent, MdnsDiscovery, ServiceInstance, SimDiscovery,
    SimDiscoveryHub,
};
pub use hardware::{SimHardware, SimPl};
pub use sim::{DeviceIndex, SimDeviceSpec, SimSystem};
