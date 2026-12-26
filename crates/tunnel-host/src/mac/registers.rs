//! Register maps of the MAC (`fpga/mac/INTERFACE.md`), the frame port
//! (`fpga/mac/README.md`, "PS frame port") and the MDIO master
//! (`fpga/mdio/README.md`), and the trait that reads and writes them.

/// 32-bit register access at a byte offset of one aperture.
///
/// On the board this is a UIO map ([`tunnel_os::uio::Map`]); in tests a
/// model or a co-simulation. UIO cannot report an AXI SLVERR, so drivers
/// only issue accesses that the RTL accepts.
pub trait Registers {
    /// Reads the register at `offset`.
    fn read(&mut self, offset: u32) -> u32;
    /// Writes `value` to the register at `offset`.
    fn write(&mut self, offset: u32, value: u32);
}

#[cfg(target_os = "linux")]
impl Registers for tunnel_os::uio::Map {
    fn read(&mut self, offset: u32) -> u32 {
        self.read32(offset as usize)
    }

    fn write(&mut self, offset: u32, value: u32) {
        self.write32(offset as usize, value);
    }
}

/// `tunnel_mac` (ABI 1.0).
#[allow(missing_docs, reason = "the names are those of the register map")]
pub mod mac {
    /// "TMAC".
    pub const ID_VALUE: u32 = 0x544d_4143;
    pub const ABI_VALUE: u32 = 0x0001_0000;
    pub const ID: u32 = 0x000;
    pub const ABI: u32 = 0x004;
    pub const RX_PIPELINE: u32 = 0x008;
    pub const TX_PIPELINE: u32 = 0x00c;
    pub const CONTROL: u32 = 0x010;
    pub const MEDIA_PORT: u32 = 0x014;
    /// RX latency in ns.
    pub const RX_LATENCY: u32 = 0x018;
    /// TX latency in ns.
    pub const TX_LATENCY: u32 = 0x01c;
    pub const STATUS: u32 = 0x020;
    /// RX records lost (queue full).
    pub const RX_LOST: u32 = 0x02c;
    pub const RX_FLUSHED: u32 = 0x030;
    /// TX records lost (queue full).
    pub const TX_LOST: u32 = 0x034;
    pub const TX_FLUSHED: u32 = 0x038;
    /// `[31:24]` `TS_DEPTH`.
    pub const SHAPE: u32 = 0x03c;
    pub const RX_HEAD: u32 = 0x100;
    pub const RX_POP: u32 = 0x130;
    pub const TX_HEAD: u32 = 0x140;
    pub const TX_POP: u32 = 0x170;

    pub const RX_ENABLE: u32 = 1 << 0;
    pub const TX_ENABLE: u32 = 1 << 1;
    pub const MEDIA_ENABLE: u32 = 1 << 2;
    pub const RX_TIMESTAMPS: u32 = 1 << 3;
    pub const TX_TIMESTAMPS: u32 = 1 << 4;
    pub const PATH_B: u32 = 1 << 5;
    pub const IRQ_ENABLE: u32 = 1 << 6;

    pub const RX_READY: u32 = 1 << 0;
    pub const TX_READY: u32 = 1 << 1;

    /// RX counters at 0x040..0x068 and TX counters at 0x080..0x094.
    pub const RX_COUNTERS: u32 = 0x040;
    pub const TX_COUNTERS: u32 = 0x080;
}

/// `tunnel_mac_frame_port` (ABI 1.0).
#[allow(missing_docs, reason = "the names are those of the register map")]
pub mod port {
    /// "TMFP".
    pub const ID_VALUE: u32 = 0x544d_4650;
    pub const ABI_VALUE: u32 = 0x0001_0000;
    pub const ID: u32 = 0x000;
    pub const ABI: u32 = 0x004;
    /// Control: `[0]` IRQ on a held RX frame, `[1]` IRQ on the MAC IRQ.
    pub const CONTROL: u32 = 0x008;
    /// Status: `[0]` RX frame held, `[1]` TX busy, `[2]` MAC IRQ.
    pub const STATUS: u32 = 0x00c;
    /// Length of the held RX frame, 0 when none.
    pub const RX_LENGTH: u32 = 0x010;
    /// Frame index of the held RX frame (the MAC RX cookie).
    pub const RX_INDEX: u32 = 0x014;
    /// Write 1: release the held RX frame.
    pub const RX_RELEASE: u32 = 0x018;
    /// Write a length (14..=1518): send the TX buffer.
    pub const TX_SEND: u32 = 0x01c;
    /// Frame index of the next frame sent (the MAC TX cookie).
    pub const TX_INDEX: u32 = 0x020;
    /// RX buffer, word n = bytes 4n..4n+3, little-endian.
    pub const RX_WINDOW: u32 = 0x400;
    pub const TX_WINDOW: u32 = 0xa00;
    /// Bytes in each window.
    pub const WINDOW_BYTES: usize = 1536;

    /// Control bit: interrupt on a held RX frame.
    pub const IRQ_RX: u32 = 1 << 0;
    /// Control bit: pass the MAC timestamp interrupt.
    pub const IRQ_MAC: u32 = 1 << 1;
    /// Status bit: an RX frame is held.
    pub const RX_HELD: u32 = 1 << 0;
    pub const TX_BUSY: u32 = 1 << 1;
}

/// `tunnel_mdio` (ABI 1.0).
#[allow(missing_docs, reason = "the names are those of the register map")]
pub mod mdio {
    /// "TMDI".
    pub const ID_VALUE: u32 = 0x544d_4449;
    pub const ABI_VALUE: u32 = 0x0001_0000;
    pub const ID: u32 = 0x000;
    pub const ABI: u32 = 0x004;
    /// `[31:16]` PHYS, `[15:0]` minimum divider.
    pub const SHAPE: u32 = 0x008;
    pub const DIVIDER: u32 = 0x00c;
    pub const PHY_RESET: u32 = 0x010;
    pub const STATUS: u32 = 0x014;
    pub const COMMAND: u32 = 0x018;
    pub const EXT_ADDRESS: u32 = 0x01c;
    pub const RESULT: u32 = 0x020;

    pub const BUSY: u32 = 1 << 0;
    /// Status bit: no response to the last read.
    pub const NO_RESPONSE: u32 = 1 << 2;
}
