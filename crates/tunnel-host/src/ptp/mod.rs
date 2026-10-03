//! PTP: the clock state machine of tunnel-ptp on the PTP sockets.
//! [`messages`] is the seam to the control driver; [`driver`] runs the
//! machine.

pub mod driver;
pub mod messages;
