//! The current grandmaster G (05-authority-and-routing.md, ROUTE-09) and
//! the control addresses of its Tunnel Announce TLV (02-timing.md section
//! 6.1).

use core::net::SocketAddrV4;

use crate::id::{DeviceId, Epoch};

/// The control addresses of a Tunnel Announce TLV: entry 0 is path A, entry
/// 1, if present, is path B ([AB-17]). The type allows only 1 or 2 entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ControlAddresses {
    /// The control socket address on path A.
    pub a: SocketAddrV4,
    /// The control socket address on path B, for an A/B device.
    pub b: Option<SocketAddrV4>,
}

impl ControlAddresses {
    /// Returns n, the number of addresses: 1 or 2.
    pub const fn count(&self) -> u8 {
        if self.b.is_some() { 2 } else { 1 }
    }

    /// Returns the addresses in TLV order.
    pub fn iter(&self) -> impl Iterator<Item = SocketAddrV4> {
        core::iter::once(self.a).chain(self.b)
    }
}

/// The current grandmaster G of [ROUTE-09]: the parent that BMCA selects
/// over valid Tunnel Announce messages of the system, with the values of
/// its last valid Announce.
///
/// The PTP clock state machine makes it. The routing state machine of a
/// device takes it to set the accepted epoch and the accepted master
/// ([ROUTE-09], [ROUTE-10]). The control layer takes it for the authority
/// checks of [CTL-29] and the Register destination of [DISC-14].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Grandmaster {
    /// G's device ID: its PTP clockIdentity.
    pub device: DeviceId,
    /// `e`: the epoch in G's last valid Announce TLV.
    pub epoch: Epoch,
    /// The established flag of that TLV: false while G is claiming. A
    /// claiming G is not a master.
    pub established: bool,
    /// The control addresses of that TLV.
    pub control: ControlAddresses,
}
