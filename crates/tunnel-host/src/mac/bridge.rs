//! Moves non-media frames between one MAC port and Linux, and publishes the
//! hardware timestamps of PTP event frames.
//!
//! Choice: a TAP interface, not a raw-socket bridge. The PL MAC has no
//! kernel netdev, so a raw socket would have nothing to attach to; Tunnel
//! would then need its own ARP, IGMP ([TIME-12]) and IPv4. A TAP gives
//! Linux a netdev for the MAC: the kernel does ARP, IGMP and ICMP, and the
//! existing UDP sockets (PTP, control, discovery, product channel) work on
//! it unchanged. The TAP carrier follows the PHY link, so the PTP driver's
//! link check (operstate) sees it.
//!
//! Order per pass: TX records, RX records into the matcher, held frames to
//! Linux, frames from Linux to the MAC, TX records again. Each RX
//! timestamp is published before its frame goes to Linux, so the PTP
//! driver finds it when its socket has the datagram. TX records go first
//! because the clock machine drops a `Delay_Resp` that arrives before the
//! t3 of its `Delay_Req`: the `Delay_Req` record is queued microseconds
//! after its FCS, long before the answer's frame can arrive, so it is
//! published before the answer reaches Linux.

use std::io;

use super::device::{MAX_FRAME, MIN_FRAME, MacError, MacPort};
use super::registers::Registers;
use super::timestamps::HardwareTimestamps;

/// Frames moved per direction in one [`Bridge::poll`], so that one
/// direction cannot starve the other.
pub const FRAMES_PER_POLL: usize = 16;

/// The Linux side: a TAP queue on the board, a fake in tests.
pub trait LinuxSide {
    /// One frame from Linux, or `None` when none waits.
    ///
    /// # Errors
    ///
    /// The OS error.
    fn recv(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>>;
    /// One frame to Linux.
    ///
    /// # Errors
    ///
    /// The OS error.
    fn send(&mut self, frame: &[u8]) -> io::Result<()>;
    /// The interface carrier.
    ///
    /// # Errors
    ///
    /// The OS error.
    fn set_carrier(&mut self, up: bool) -> io::Result<()>;
}

#[cfg(target_os = "linux")]
impl LinuxSide for tunnel_os::tap::Tap {
    fn recv(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        Self::recv(self, buffer)
    }
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        Self::send(self, frame)
    }
    fn set_carrier(&mut self, up: bool) -> io::Result<()> {
        Self::set_carrier(self, up)
    }
}

/// What the bridge did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeCounts {
    /// Frames from the MAC given to Linux.
    pub to_linux: u64,
    /// Frames from the MAC that Linux refused (its queue full).
    pub to_linux_dropped: u64,
    /// Frames from Linux given to the MAC.
    pub to_mac: u64,
    /// Frames from Linux shorter than 14 or longer than 1518 bytes.
    pub from_linux_bad_length: u64,
    /// Impossible RX lengths reported by the frame port.
    pub rx_length_errors: u64,
}

/// The bridge of one MAC port.
#[derive(Debug)]
pub struct Bridge<M, P, L> {
    mac: MacPort<M, P>,
    linux: L,
    timestamps: HardwareTimestamps,
    rx_buffer: Vec<u8>,
    tx_buffer: Vec<u8>,
    /// A frame from Linux that waits for the TX buffer.
    tx_waiting: Option<usize>,
    counts: BridgeCounts,
}

impl<M: Registers, P: Registers, L: LinuxSide> Bridge<M, P, L> {
    /// A bridge that publishes into `timestamps`. The carrier starts off.
    ///
    /// # Errors
    ///
    /// The OS error of the carrier.
    pub fn new(
        mac: MacPort<M, P>,
        mut linux: L,
        timestamps: HardwareTimestamps,
    ) -> io::Result<Self> {
        linux.set_carrier(false)?;
        Ok(Self {
            mac,
            linux,
            timestamps,
            rx_buffer: vec![0; MAX_FRAME],
            // A TAP may hand over more than the MAC sends; such a frame is
            // counted, not cut.
            tx_buffer: vec![0; 2 * MAX_FRAME],
            tx_waiting: None,
            counts: BridgeCounts::default(),
        })
    }

    /// One pass. Returns true when it moved a frame or a record.
    ///
    /// # Errors
    ///
    /// An OS error of the Linux side other than a full queue.
    pub fn poll(&mut self) -> io::Result<bool> {
        let mut moved = self.publish_tx_records();
        self.mac.drain_rx_records();
        for _ in 0..FRAMES_PER_POLL {
            let received = match self.mac.receive(&mut self.rx_buffer) {
                Ok(Some(received)) => received,
                Err(MacError::RxLength(_)) => {
                    self.counts.rx_length_errors += 1;
                    continue;
                }
                Ok(None) | Err(_) => break,
            };
            moved = true;
            if let Some(matched) = received.timestamp {
                self.timestamps.publish_rx(matched);
            }
            match self.linux.send(&self.rx_buffer[..received.len]) {
                Ok(()) => self.counts.to_linux += 1,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.counts.to_linux_dropped += 1;
                }
                Err(error) => return Err(error),
            }
        }
        for _ in 0..FRAMES_PER_POLL {
            let len = match self.tx_waiting {
                Some(len) => len,
                None => match self.linux.recv(&mut self.tx_buffer)? {
                    Some(len) => len,
                    None => break,
                },
            };
            if !(MIN_FRAME..=MAX_FRAME).contains(&len) {
                self.counts.from_linux_bad_length += 1;
                self.tx_waiting = None;
                continue;
            }
            // The length is checked, so only a busy buffer stops the send.
            if self.mac.send(&self.tx_buffer[..len]) == Ok(true) {
                self.counts.to_mac += 1;
                self.tx_waiting = None;
                moved = true;
            } else {
                self.tx_waiting = Some(len);
                break;
            }
        }
        moved |= self.publish_tx_records();
        Ok(moved)
    }

    fn publish_tx_records(&mut self) -> bool {
        let mut published = false;
        let timestamps = &self.timestamps;
        self.mac.drain_tx_records(|matched| {
            timestamps.publish_tx(matched);
            published = true;
        });
        published
    }

    /// A PHY link change ([`super::phy::Event`]): the carrier, and on a new
    /// link the RX latency with its SFD variation.
    ///
    /// # Errors
    ///
    /// The OS error of the carrier.
    pub fn set_link(&mut self, up: bool, sfd_variation_ns: u32) -> io::Result<()> {
        if up {
            self.mac.set_link_sfd_variation(sfd_variation_ns);
        }
        self.linux.set_carrier(up)
    }

    /// The counters.
    pub fn counts(&self) -> BridgeCounts {
        self.counts
    }

    /// The MAC port, for its counters.
    pub fn mac(&mut self) -> &mut MacPort<M, P> {
        &mut self.mac
    }

    /// The Linux side.
    pub fn linux(&self) -> &L {
        &self.linux
    }
}

/// The board service: both MAC ports and the shared MDIO bus in one
/// thread. MDIO commands block for at most about 100 µs each; a PTP
/// frame that waits meanwhile keeps its hardware timestamp.
#[cfg(target_os = "linux")]
pub mod board {
    use std::io;
    use std::os::fd::AsFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tunnel_os::tap::Tap;
    use tunnel_os::uio::{Device, Map, wait_readable};

    use super::Bridge;
    use crate::clock::Clock;
    use crate::mac::mdio::{Mdio, MdioError, PhySlot};
    use crate::mac::phy::{BringUp, Event};

    /// The longest wait without an interrupt.
    pub const IDLE_WAIT: Duration = Duration::from_millis(10);

    /// One MAC port on the board.
    #[derive(Debug)]
    pub struct Port {
        /// Its bridge; map 0 of `device` is the MAC, map 1 the frame port.
        pub bridge: Bridge<Map, Map, Tap>,
        /// The UIO device of the frame port interrupt.
        pub device: Device,
        /// Its PHY on the MDIO bus.
        pub slot: PhySlot,
        /// Its PHY bring-up.
        pub phy: BringUp,
    }

    /// Runs until `stop`. PHY events also go to `report`.
    ///
    /// # Errors
    ///
    /// An OS error, or an MDIO error (the bus does not work).
    pub fn run(
        ports: &mut [Port],
        mdio: &mut Mdio<Map>,
        clock: &dyn Clock,
        stop: &AtomicBool,
        mut report: impl FnMut(usize, Event),
    ) -> io::Result<()> {
        let mut phy_due = clock.now();
        while !stop.load(Ordering::Relaxed) {
            let now = clock.now();
            if now >= phy_due {
                phy_due = now.saturating_add(IDLE_WAIT);
                for (n, port) in ports.iter_mut().enumerate() {
                    let due = mdio
                        .run(port.slot, &mut port.phy, now)
                        .map_err(|error: MdioError| io::Error::other(error))?;
                    phy_due = phy_due.min(due);
                    while let Some(event) = port.phy.poll_event() {
                        match event {
                            Event::LinkUp {
                                sfd_variation_ns, ..
                            } => {
                                port.bridge.set_link(true, sfd_variation_ns)?;
                            }
                            Event::LinkDown => port.bridge.set_link(false, 0)?,
                            _ => {}
                        }
                        report(n, event);
                    }
                }
            }
            let mut moved = false;
            for port in ports.iter_mut() {
                moved |= port.bridge.poll()?;
            }
            if moved {
                continue;
            }
            for port in ports.iter() {
                port.device.enable_interrupt()?;
            }
            let wait = phy_due.saturating_since(clock.now()).min(IDLE_WAIT);
            let fds: Vec<_> = ports
                .iter()
                .flat_map(|port| [port.device.as_fd(), port.bridge.linux().as_fd()])
                .collect();
            let ready = wait_readable(&fds, wait)?;
            for (n, port) in ports.iter().enumerate() {
                // The UIO descriptor blocks: read it only when it is readable.
                if ready & (1 << (2 * n)) != 0 {
                    port.device.take_interrupt()?;
                }
            }
        }
        Ok(())
    }
}
