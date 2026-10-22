//! One MAC port: `tunnel_mac` registers (timestamp queues, counters,
//! latency) and its `tunnel_mac_frame_port` (frames to and from the PS),
//! with the matchers.

use tunnel_types::Path;

use super::matcher::{MatchCounts, Matched, RxMatcher, TxMatcher};
use super::record::{RECORD_WORDS, TimestampRecord};
use super::registers::{Registers, mac, port};

/// The largest frame on either stream, without FCS.
pub const MAX_FRAME: usize = 1518;
/// The smallest frame that the MAC sends (it pads to 60).
pub const MIN_FRAME: usize = 14;

/// How the driver sets the MAC up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacSettings {
    /// The MAC's path (record bit 197, `media_rx_path`).
    pub path: Path,
    /// Baseline RX latency in ns: PHY and board, MDI to the FPGA pin
    /// (`fpga/mac/CALIBRATION.md`). The driver adds each link's SFD
    /// variation.
    pub rx_latency_ns: u16,
    /// TX latency in ns: the FPGA pin to the MDI.
    pub tx_latency_ns: u16,
    /// The media UDP port when the media lane is on.
    pub media_port: Option<u16>,
}

/// Errors of the MAC port.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MacError {
    /// An aperture is not the expected block and ABI.
    #[error("{block}: id {id:#010x}, abi {abi:#010x} is not ABI 1.0")]
    Identity {
        /// "`tunnel_mac`" or "`tunnel_mac_frame_port`".
        block: &'static str,
        /// Register 0x000.
        id: u32,
        /// Register 0x004.
        abi: u32,
    },
    /// The media port is one the MAC refuses (0, 319, 320).
    #[error("media port {0} is not allowed")]
    MediaPort(u16),
    /// A frame to send is shorter than 14 or longer than 1518 bytes.
    #[error("frame of {0} bytes cannot be sent")]
    Length(usize),
    /// The frame port reported an RX length above the window.
    #[error("frame port reported {0} bytes")]
    RxLength(u32),
}

/// The MAC's own counters of lost records (`INTERFACE.md`, 0x02c..0x038).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueCounts {
    /// RX records lost: queue full.
    pub rx_lost: u32,
    /// RX records flushed by a timeline change.
    pub rx_flushed: u32,
    /// TX records lost.
    pub tx_lost: u32,
    /// TX records flushed.
    pub tx_flushed: u32,
}

/// One received frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    /// Bytes in the caller's buffer.
    pub len: usize,
    /// The frame index (RX cookie).
    pub index: u32,
    /// The hardware timestamp of an event frame.
    pub timestamp: Option<Matched>,
}

/// One MAC port on two apertures.
#[derive(Debug)]
pub struct MacPort<M, P> {
    mac: M,
    port: P,
    settings: MacSettings,
    rx: RxMatcher,
    tx: TxMatcher,
}

fn identity(registers: &mut impl Registers, block: &'static str, id: u32) -> Result<(), MacError> {
    let found = registers.read(0x000);
    let abi = registers.read(0x004);
    if found == id && abi == 0x0001_0000 {
        Ok(())
    } else {
        Err(MacError::Identity {
            block,
            id: found,
            abi,
        })
    }
}

impl<M: Registers, P: Registers> MacPort<M, P> {
    /// Checks both blocks, writes the latency and media port, and enables
    /// RX, TX, both timestamp queues and the frame port interrupts.
    ///
    /// # Errors
    ///
    /// [`MacError::Identity`] or [`MacError::MediaPort`].
    pub fn open(mut mac: M, mut port: P, settings: MacSettings) -> Result<Self, MacError> {
        identity(&mut mac, "tunnel_mac", mac::ID_VALUE)?;
        identity(&mut port, "tunnel_mac_frame_port", port::ID_VALUE)?;
        if let Some(media) = settings.media_port
            && matches!(media, 0 | 319 | 320)
        {
            return Err(MacError::MediaPort(media));
        }
        mac.write(mac::RX_LATENCY, u32::from(settings.rx_latency_ns));
        mac.write(mac::TX_LATENCY, u32::from(settings.tx_latency_ns));
        let mut control = mac::RX_ENABLE
            | mac::TX_ENABLE
            | mac::RX_TIMESTAMPS
            | mac::TX_TIMESTAMPS
            | mac::IRQ_ENABLE;
        if let Some(media) = settings.media_port {
            mac.write(mac::MEDIA_PORT, u32::from(media));
            control |= mac::MEDIA_ENABLE;
        }
        if settings.path == Path::B {
            control |= mac::PATH_B;
        }
        mac.write(mac::CONTROL, control);
        port.write(port::CONTROL, port::IRQ_RX | port::IRQ_MAC);
        Ok(Self {
            mac,
            port,
            settings,
            rx: RxMatcher::new(settings.path),
            tx: TxMatcher::new(settings.path),
        })
    }

    /// Sets the RX latency register to the baseline plus this link's SFD
    /// variation ([`super::phy::Event::LinkUp`]).
    pub fn set_link_sfd_variation(&mut self, sfd_variation_ns: u32) {
        let total = u32::from(self.settings.rx_latency_ns)
            .saturating_add(sfd_variation_ns)
            .min(0xffff);
        self.mac.write(mac::RX_LATENCY, total);
    }

    /// Moves every queued RX record into the matcher. Call it before
    /// [`MacPort::receive`]: a frame's record is queued before the frame
    /// can be read.
    pub fn drain_rx_records(&mut self) {
        while self.mac.read(mac::STATUS) & mac::RX_READY != 0 {
            let record = self.head(mac::RX_HEAD, mac::RX_POP);
            self.rx.record(record);
        }
    }

    /// The held RX frame, if any, into `buffer` (at least [`MAX_FRAME`]
    /// bytes), matched with its record. The frame is released.
    ///
    /// # Errors
    ///
    /// [`MacError::RxLength`] when the port reports an impossible length;
    /// the frame is released.
    pub fn receive(&mut self, buffer: &mut [u8]) -> Result<Option<Received>, MacError> {
        if self.port.read(port::STATUS) & port::RX_HELD == 0 {
            return Ok(None);
        }
        let length = self.port.read(port::RX_LENGTH);
        let index = self.port.read(port::RX_INDEX);
        let len = length as usize;
        if len > MAX_FRAME || len > buffer.len() {
            self.port.write(port::RX_RELEASE, 1);
            return Err(MacError::RxLength(length));
        }
        for (word, chunk) in (0_u32..).zip(buffer[..len].chunks_mut(4)) {
            let bytes = self.port.read(port::RX_WINDOW + 4 * word).to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        self.port.write(port::RX_RELEASE, 1);
        let timestamp = self.rx.frame(index, &buffer[..len]);
        Ok(Some(Received {
            len,
            index,
            timestamp,
        }))
    }

    /// Sends `frame` (no FCS) when the TX buffer is free. Returns false
    /// when it is busy; call again.
    ///
    /// # Errors
    ///
    /// [`MacError::Length`] outside 14..=1518 bytes.
    pub fn send(&mut self, frame: &[u8]) -> Result<bool, MacError> {
        if !(MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
            return Err(MacError::Length(frame.len()));
        }
        if self.port.read(port::STATUS) & port::TX_BUSY != 0 {
            return Ok(false);
        }
        for (word, chunk) in (0_u32..).zip(frame.chunks(4)) {
            let mut bytes = [0; 4];
            bytes[..chunk.len()].copy_from_slice(chunk);
            self.port
                .write(port::TX_WINDOW + 4 * word, u32::from_le_bytes(bytes));
        }
        let index = self.port.read(port::TX_INDEX);
        // The length fits: at most 1518.
        #[allow(clippy::cast_possible_truncation, reason = "checked above")]
        self.port.write(port::TX_SEND, frame.len() as u32);
        self.tx.frame(index, frame);
        Ok(true)
    }

    /// Matches every queued TX record and gives each timestamp to `out`.
    pub fn drain_tx_records(&mut self, mut out: impl FnMut(Matched)) {
        while self.mac.read(mac::STATUS) & mac::TX_READY != 0 {
            let record = self.head(mac::TX_HEAD, mac::TX_POP);
            if let Some(matched) = self.tx.record(&record) {
                out(matched);
            }
        }
    }

    /// The matchers' counters: RX, TX.
    pub fn match_counts(&self) -> (MatchCounts, MatchCounts) {
        (self.rx.counts(), self.tx.counts())
    }

    /// The MAC's queue counters.
    pub fn queue_counts(&mut self) -> QueueCounts {
        QueueCounts {
            rx_lost: self.mac.read(mac::RX_LOST),
            rx_flushed: self.mac.read(mac::RX_FLUSHED),
            tx_lost: self.mac.read(mac::TX_LOST),
            tx_flushed: self.mac.read(mac::TX_FLUSHED),
        }
    }

    /// The settings.
    pub fn settings(&self) -> MacSettings {
        self.settings
    }

    fn head(&mut self, head: u32, pop: u32) -> TimestampRecord {
        let mut words = [0; RECORD_WORDS];
        for (word, offset) in words.iter_mut().zip((head..).step_by(4)) {
            *word = self.mac.read(offset);
        }
        self.mac.write(pop, 1);
        TimestampRecord::decode(&words)
    }
}
