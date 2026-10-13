//! PTP: the clock state machine of tunnel-ptp on the PTP sockets.
//! [`messages`] is the seam to the control driver; [`driver`] runs the
//! machine; [`hardware`] is the hardware-class time base.

pub mod driver;
pub mod hardware;
pub mod messages;
