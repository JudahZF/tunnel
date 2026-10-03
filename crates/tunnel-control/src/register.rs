//! Where a device sends Register (06-discovery-and-adoption.md section 5).

use alloc::vec::Vec;
use core::net::SocketAddrV4;
use core::time::Duration;

use tunnel_types::{ControlAddresses, Interface};

/// The wait before a new Register after one fails with no response
/// ([DISC-32]).
pub const REGISTER_RETRY: Duration = Duration::from_secs(1);

/// The destinations of Register in the order of [DISC-14].
///
/// - With a current grandmaster, `announced` holds the control addresses of
///   its Announce TLV (`Grandmaster::control`). The result is one address:
///   the first one in the subnet of the path A interface `path_a`, else the
///   first one.
/// - With no grandmaster (`announced` is `None`), the result is the stored
///   last master address ([DISC-13]), then each configured master address
///   ([DISC-12]) in list order, without repeats.
///
/// The caller sends Register to the first destination. When Register gets
/// `NOT_MASTER` with key 3, it sends to that address next ([DISC-15]). When
/// Register fails, it sends a new one [`REGISTER_RETRY`] later, to the next
/// destination ([DISC-32]).
pub fn register_destinations(
    announced: Option<ControlAddresses>,
    path_a: &Interface,
    last_master: Option<SocketAddrV4>,
    configured: &[SocketAddrV4],
) -> Vec<SocketAddrV4> {
    if let Some(announced) = announced {
        let chosen = announced
            .iter()
            .find(|addr| path_a.contains(*addr.ip()))
            .unwrap_or(announced.a);
        return Vec::from([chosen]);
    }
    let mut destinations: Vec<SocketAddrV4> = Vec::with_capacity(1 + configured.len());
    for &addr in last_master.iter().chain(configured) {
        if !destinations.contains(&addr) {
            destinations.push(addr);
        }
    }
    destinations
}

#[cfg(test)]
mod tests {
    use core::net::Ipv4Addr;

    use super::*;

    fn addr(c: u8, d: u8) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(10, 0, c, d), 5141)
    }

    /// [DISC-14]: the announced address in the path A subnet wins; else the
    /// first announced one; with no grandmaster, the last master then the
    /// configured list.
    #[test]
    fn destination_order() {
        let path_a = Interface {
            address: Ipv4Addr::new(10, 0, 2, 7),
            prefix: 24,
        };
        let announced = ControlAddresses {
            a: addr(1, 1),
            b: Some(addr(2, 1)),
        };
        assert_eq!(
            register_destinations(Some(announced), &path_a, Some(addr(9, 9)), &[]),
            [addr(2, 1)]
        );
        let path_a_only = ControlAddresses {
            b: None,
            ..announced
        };
        assert_eq!(
            register_destinations(Some(path_a_only), &path_a, None, &[]),
            [addr(1, 1)]
        );
        assert_eq!(
            register_destinations(None, &path_a, Some(addr(3, 1)), &[addr(4, 1), addr(3, 1)]),
            [addr(3, 1), addr(4, 1)]
        );
        assert_eq!(register_destinations(None, &path_a, None, &[]), []);
    }
}
