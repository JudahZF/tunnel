//! Link state of the path interfaces ([AB-15], [AB-19]).
//!
//! Linux: the interface that owns the path's subnet route in
//! `/proc/net/route`, then its `/sys/class/net/<name>/operstate`. Other
//! systems report a configured interface as up.

use tunnel_types::Interface;

/// Finds and remembers the OS interface of one path.
#[derive(Clone, Debug, Default)]
pub(super) struct Link {
    /// The OS interface name, once found.
    #[cfg(target_os = "linux")]
    name: Option<String>,
}

impl Link {
    /// True unless the OS says that the link of `interface` is down. An
    /// interface that cannot be found counts as up: the device does not
    /// stop PTP on a guess.
    #[cfg(target_os = "linux")]
    pub(super) fn is_up(&mut self, interface: Interface) -> bool {
        if self.name.is_none() {
            self.name = route_interface(interface);
        }
        let Some(name) = &self.name else {
            return true;
        };
        std::fs::read_to_string(format!("/sys/class/net/{name}/operstate")).is_ok_and(|state| {
            !matches!(
                state.trim(),
                "down" | "lowerlayerdown" | "notpresent" | "dormant"
            )
        })
    }

    /// True: this system has no link state source here.
    #[cfg(not(target_os = "linux"))]
    #[expect(clippy::unused_self, reason = "Linux reads and caches the link here")]
    pub(super) fn is_up(&mut self, _interface: Interface) -> bool {
        true
    }
}

/// The name of the interface whose connected route is the subnet of
/// `interface`, from `/proc/net/route` (`Iface Destination Gateway Flags
/// RefCnt Use Metric Mask …`, addresses as hex words in memory order).
#[cfg(target_os = "linux")]
fn route_interface(interface: Interface) -> Option<String> {
    use std::net::Ipv4Addr;

    let mask = u32::MAX
        .checked_shl(32 - u32::from(interface.prefix.min(32)))
        .unwrap_or(0);
    let network = interface.network();
    let parse = |hex: &str| {
        u32::from_str_radix(hex, 16)
            .ok()
            .map(|word| Ipv4Addr::from(word.to_ne_bytes()))
    };
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    routes.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace();
        let name = fields.next()?;
        let destination = parse(fields.next()?)?;
        let route_mask = parse(fields.nth(5)?)?;
        (destination == network && route_mask == Ipv4Addr::from(mask)).then(|| name.to_owned())
    })
}
