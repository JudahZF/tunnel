//! The MDIO backend of [`super::phy::BringUp`]: `tunnel_mdio`
//! (`fpga/mdio/README.md`) through [`Registers`].
//!
//! One MDIO block serves both data PHYs at different PHY addresses. Each
//! request runs to completion: a basic frame takes 26 µs and an extended
//! access 104 µs at the reset divider (2.5 MHz MDC).

use tunnel_types::Instant;

use super::phy::{BringUp, Register, Reply, Request, Step};
use super::registers::{Registers, mdio};

/// Status polls before a command counts as stuck. A poll is one bus read
/// (at least about 100 ns), so this is far above the 104 µs of an
/// extended access.
pub const MAX_POLLS: u32 = 100_000;

/// One PHY on the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhySlot {
    /// Its PHY address (straps).
    pub address: u8,
    /// Its bit in the PHY reset register (0 = PHY A, 1 = PHY B on Qubit 2).
    pub reset_bit: u8,
}

/// An MDIO error. The bring-up cannot go on.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MdioError {
    /// The aperture is not `tunnel_mdio` ABI 1.0.
    #[error("not tunnel_mdio ABI 1.0: id {id:#010x}, abi {abi:#010x}")]
    Identity {
        /// Register 0x000.
        id: u32,
        /// Register 0x004.
        abi: u32,
    },
    /// A command did not finish.
    #[error("MDIO command did not finish")]
    Stuck,
    /// The address or reset bit is outside the block.
    #[error("PHY address {address} or reset bit {reset_bit} out of range")]
    Slot {
        /// PHY address.
        address: u8,
        /// Reset bit.
        reset_bit: u8,
    },
}

/// The MDIO block.
#[derive(Debug)]
pub struct Mdio<R> {
    registers: R,
    phys: u32,
}

impl<R: Registers> Mdio<R> {
    /// Checks the block's identity. It keeps the reset divider.
    ///
    /// # Errors
    ///
    /// [`MdioError::Identity`] for another block or ABI.
    pub fn open(mut registers: R) -> Result<Self, MdioError> {
        let id = registers.read(mdio::ID);
        let abi = registers.read(mdio::ABI);
        if id != mdio::ID_VALUE || abi != mdio::ABI_VALUE {
            return Err(MdioError::Identity { id, abi });
        }
        let phys = registers.read(mdio::SHAPE) >> 16;
        Ok(Self { registers, phys })
    }

    /// Does one request for `slot`.
    ///
    /// # Errors
    ///
    /// [`MdioError::Stuck`] or [`MdioError::Slot`].
    pub fn execute(&mut self, slot: PhySlot, request: Request) -> Result<Reply, MdioError> {
        if slot.address > 31 || u32::from(slot.reset_bit) >= self.phys {
            return Err(MdioError::Slot {
                address: slot.address,
                reset_bit: slot.reset_bit,
            });
        }
        let phy = u32::from(slot.address) << 21;
        match request {
            Request::Reset(hold) => {
                let bit = 1 << slot.reset_bit;
                let resets = self.registers.read(mdio::PHY_RESET);
                let resets = if hold { resets | bit } else { resets & !bit };
                self.registers.write(mdio::PHY_RESET, resets);
                Ok(Reply::Done)
            }
            Request::Read(register) => {
                self.command(phy, register, None)?;
                if self.registers.read(mdio::STATUS) & mdio::NO_RESPONSE != 0 {
                    return Ok(Reply::NoResponse);
                }
                // RESULT holds 16 bits.
                #[allow(clippy::cast_possible_truncation, reason = "RESULT is [15:0]")]
                Ok(Reply::Value(self.registers.read(mdio::RESULT) as u16))
            }
            Request::Write(register, value) => {
                self.command(phy, register, Some(value))?;
                Ok(Reply::Done)
            }
        }
    }

    /// Runs `machine` until it waits, and returns the time to call again.
    ///
    /// # Errors
    ///
    /// As [`Mdio::execute`].
    pub fn run(
        &mut self,
        slot: PhySlot,
        machine: &mut BringUp,
        now: Instant,
    ) -> Result<Instant, MdioError> {
        loop {
            match machine.poll(now) {
                Step::WaitUntil(at) => return Ok(at),
                Step::Request(request) => {
                    let reply = self.execute(slot, request)?;
                    machine.complete(now, reply);
                }
            }
        }
    }

    /// Issues one read (`value` none) or write and waits for it. An
    /// extended access writes its address first.
    fn command(
        &mut self,
        phy: u32,
        register: Register,
        value: Option<u16>,
    ) -> Result<(), MdioError> {
        let write = u32::from(value.is_some());
        let operation = match register {
            Register::Basic(reg) => (write << 26) | (u32::from(reg & 0x1f) << 16),
            Register::Extended(address) => {
                self.registers.write(mdio::EXT_ADDRESS, u32::from(address));
                (2 | write) << 26
            }
        };
        self.registers.write(
            mdio::COMMAND,
            phy | operation | u32::from(value.unwrap_or(0)),
        );
        for _ in 0..MAX_POLLS {
            if self.registers.read(mdio::STATUS) & mdio::BUSY == 0 {
                return Ok(());
            }
        }
        Err(MdioError::Stuck)
    }
}
