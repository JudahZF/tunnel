//! The PS side of the hardware-class Ethernet boundary on Qubit 2: the PL
//! MAC with PTP timestamps (`fpga/mac`), its PS frame port and the MDIO
//! master for the DP83867 PHYs (`fpga/mdio`).
//!
//! - [`registers`]: the three register maps and the [`registers::Registers`]
//!   access trait (UIO on the board, a model or a co-simulation in tests).
//! - [`record`]: decode of the MAC's 374-bit timestamp record.
//! - [`frame`]: the PTP event rule of `tunnel_mac_parse`, on a whole frame.
//! - [`matcher`]: sans-IO matching of records with frames, by cookie and
//!   then by the PTP fields. Every record or frame that does not match is
//!   counted.
//! - [`timestamps`]: the table between the frame bridge and the PTP driver
//!   ([`crate::ptp::hardware`]).
//! - [`device`]: one MAC port: timestamp queues, frame port, counters.
//! - [`bridge`]: moves non-media frames between the MAC and a Linux TAP
//!   interface, and feeds the matcher.
//! - [`phy`] and [`mdio`]: the sans-IO DP83867 bring-up and its MDIO
//!   backend.
//! - [`model`]: the MAC's PTP timestamps at a PTP driver's net, for the
//!   simulation.
//!
//! The host class does not use this module.

pub mod bridge;
pub mod device;
pub mod frame;
pub mod matcher;
pub mod mdio;
pub mod model;
pub mod phy;
pub mod record;
pub mod registers;
pub mod timestamps;
