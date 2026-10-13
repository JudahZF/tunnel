//! PTP: the clock state machine of tunnel-ptp on the PTP sockets.
//! [`messages`] is the seam to the control driver; [`driver`] runs the
//! machine; [`hardware`] is the hardware-class time base and [`fabric`]
//! its board clock.

pub mod driver;
pub mod fabric;
pub mod hardware;
pub mod messages;
