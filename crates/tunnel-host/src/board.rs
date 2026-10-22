//! The Qubit 2 board: the hardware-class PL blocks by their UIO names
//! (`fpga/board/README.md`, "Hardware-class PS contract"). Linux only;
//! not run on hardware yet.
//!
//! [`Board::open`] checks every block's identity before its first write:
//! the media control block (its shape gives the system rate), the clock
//! bridge, the MDIO master, and each MAC port with its frame port and its
//! TAP interface. [`MacService::run`] is the MAC bridge and the PHY
//! bring-up of both ports in one thread (`mac::bridge::board`).

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::AtomicBool;

use tunnel_os::tap::Tap;
use tunnel_os::uio::{Device, Map, UioPaths};
use tunnel_types::Path;

use crate::clock::Clock;
use crate::mac::bridge::Bridge;
use crate::mac::bridge::board::{Port, run};
use crate::mac::device::{MacError, MacPort, MacSettings};
use crate::mac::mdio::{Mdio, MdioError, PhySlot};
use crate::mac::phy::BringUp;
use crate::mac::timestamps::HardwareTimestamps;
use crate::pl::plan::Neighbors;
use crate::pl::{Local, PlEngine, PlError};
use crate::ptp::fabric::{BridgeClock, BridgeError};

/// Each block's register aperture.
pub const APERTURE: usize = 0x1000;

/// The UIO names of the blocks: the device tree's `generic-uio` nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UioNames {
    /// The MAC ports of paths A and B: map 0 `tunnel_mac`, map 1
    /// `tunnel_mac_frame_port`, the frame port's interrupt.
    pub mac: [String; 2],
    /// `tunnel_mdio`, map 0.
    pub mdio: String,
    /// `tunnel_clock_axi`, map 0.
    pub clock: String,
    /// The media control block, map 0.
    pub media: String,
}

impl Default for UioNames {
    /// `tunnel-mac-a`, `tunnel-mac-b`, `tunnel-mdio`, `tunnel-clock` and
    /// `tunnel-media`.
    fn default() -> Self {
        Self {
            mac: ["tunnel-mac-a".into(), "tunnel-mac-b".into()],
            mdio: "tunnel-mdio".into(),
            clock: "tunnel-clock".into(),
            media: "tunnel-media".into(),
        }
    }
}

/// What the board service opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardConfig {
    /// Where the UIO devices are.
    pub uio: UioPaths,
    /// Their names.
    pub names: UioNames,
    /// The TAP interface of path A, and of path B when that port runs
    /// (`ip tuntap add mode tap user tunnel name tunnel-a`).
    pub taps: [Option<String>; 2],
    /// The PHY of each port on the MDIO bus.
    pub phys: [PhySlot; 2],
    /// Baseline RX latency in ns of each port (`fpga/mac/CALIBRATION.md`).
    pub rx_latency_ns: [u16; 2],
    /// TX latency in ns of each port.
    pub tx_latency_ns: [u16; 2],
    /// The PL engine's MAC, IPv4 address and media port: those of path A's
    /// TAP and of the device's configuration.
    pub local: Local,
}

/// A block that does not open.
#[derive(Debug, thiserror::Error)]
pub enum BoardError {
    /// A UIO device, map or TAP.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A MAC port.
    #[error(transparent)]
    Mac(#[from] MacError),
    /// The MDIO master.
    #[error(transparent)]
    Mdio(#[from] MdioError),
    /// The clock bridge.
    #[error(transparent)]
    Clock(#[from] BridgeError),
    /// The media control block.
    #[error(transparent)]
    Media(#[from] PlError),
}

/// The MAC ports and the MDIO bus: one thread runs them.
#[derive(Debug)]
pub struct MacService {
    ports: Vec<Port>,
    mdio: Mdio<Map>,
}

impl MacService {
    /// Moves frames and timestamps and brings the PHYs up until `stop`.
    ///
    /// # Errors
    ///
    /// An OS error, or an MDIO error.
    pub fn run(mut self, clock: &dyn Clock, stop: &AtomicBool) -> io::Result<()> {
        run(
            &mut self.ports,
            &mut self.mdio,
            clock,
            stop,
            |port, event| {
                eprintln!("tunnel-mac: port {port}: {event:?}");
            },
        )
    }
}

/// The opened PL blocks.
#[derive(Debug)]
pub struct Board {
    /// The fabric clock.
    pub clock: BridgeClock<Map>,
    /// The media engine (control mapping).
    pub engine: PlEngine<Map>,
    /// A second mapping of the media control block, for the counters on
    /// the network thread.
    pub counters: Map,
    /// The MAC bridge and PHY bring-up.
    pub service: MacService,
}

impl Board {
    /// Opens every block; the MAC bridges publish into `timestamps`.
    ///
    /// # Errors
    ///
    /// The first block that is missing or not the expected ABI.
    pub fn open(config: &BoardConfig, timestamps: &HardwareTimestamps) -> Result<Self, BoardError> {
        let media = Device::open(&config.uio, &config.names.media)?;
        let engine = PlEngine::open(media.map(0, APERTURE)?, config.local)?;
        let counters = media.map(0, APERTURE)?;
        let clock = Device::open(&config.uio, &config.names.clock)?;
        let clock = BridgeClock::open(clock.map(0, APERTURE)?, engine.shape().rate)?;
        let mdio = Device::open(&config.uio, &config.names.mdio)?;
        let mdio = Mdio::open(mdio.map(0, APERTURE)?)?;
        let mut ports = Vec::new();
        for (n, path) in [Path::A, Path::B].into_iter().enumerate() {
            let Some(tap) = &config.taps[n] else {
                continue;
            };
            let device = Device::open(&config.uio, &config.names.mac[n])?;
            let settings = MacSettings {
                path,
                rx_latency_ns: config.rx_latency_ns[n],
                tx_latency_ns: config.tx_latency_ns[n],
                // The engine's media lane is on path A only.
                media_port: (path == Path::A).then_some(config.local.media_port),
            };
            let mac = MacPort::open(device.map(0, APERTURE)?, device.map(1, APERTURE)?, settings)?;
            let bridge = Bridge::new(mac, Tap::open(tap)?, timestamps.clone())?;
            ports.push(Port {
                bridge,
                device,
                slot: config.phys[n],
                phy: BringUp::new(),
            });
        }
        Ok(Self {
            clock,
            engine,
            counters,
            service: MacService { ports, mdio },
        })
    }
}

/// The kernel's neighbor table (`/proc/net/arp`) for unicast media
/// destinations. It does not trigger a resolution: control and PTP
/// traffic with the receiver normally has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcArp {
    /// The interface: path A's TAP.
    pub interface: String,
}

impl Neighbors for ProcArp {
    fn mac(&mut self, address: Ipv4Addr) -> Option<[u8; 6]> {
        let table = fs::read_to_string("/proc/net/arp").ok()?;
        parse_arp(&table, &self.interface, address)
    }
}

/// The complete entry (flags 0x2) of `address` on `interface` in an
/// `/proc/net/arp` table.
fn parse_arp(table: &str, interface: &str, address: Ipv4Addr) -> Option<[u8; 6]> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [ip, _, flags, mac, _, device] = fields.as_slice() else {
            return None;
        };
        let complete = u32::from_str_radix(flags.trim_start_matches("0x"), 16).ok()? & 0x2 != 0;
        if *device != interface || ip.parse::<Ipv4Addr>().ok()? != address || !complete {
            return None;
        }
        let mut bytes = [0; 6];
        let mut parts = mac.split(':');
        for byte in &mut bytes {
            *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
        }
        Some(bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a complete entry on the TAP gives a MAC address.
    #[test]
    fn reads_complete_entries_of_the_interface() {
        let table = "IP address       HW type     Flags       HW address            Mask     Device\n\
                     10.0.0.2         0x1         0x2         02:00:0a:00:00:02     *        tunnel-a\n\
                     10.0.0.3         0x1         0x0         00:00:00:00:00:00     *        tunnel-a\n\
                     10.0.0.4         0x1         0x2         02:00:0a:00:00:04     *        eth0\n";
        let at = |last| Ipv4Addr::new(10, 0, 0, last);
        assert_eq!(
            parse_arp(table, "tunnel-a", at(2)),
            Some([2, 0, 10, 0, 0, 2])
        );
        assert_eq!(parse_arp(table, "tunnel-a", at(3)), None);
        assert_eq!(parse_arp(table, "tunnel-a", at(4)), None);
    }
}
