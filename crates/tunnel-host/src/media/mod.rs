//! Media: the host cycle of 09 section 4.6 on the network thread.
//! [`types`] and [`handle::MediaHandle`] are the seam to the control
//! driver; [`driver::MediaDriver`] runs the cycle.

pub mod driver;
pub mod handle;
pub mod types;
