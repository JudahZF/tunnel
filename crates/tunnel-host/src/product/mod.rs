//! The product channel: the tunnel-product state machine on the product
//! socket. [`messages`] and [`port`] are the seams to the control driver
//! and the app; [`driver`] runs the channel.

pub mod driver;
pub mod messages;
pub mod port;
