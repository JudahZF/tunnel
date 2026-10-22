//! The PS control of the PL media engine on a hardware-class device
//! (Qubit 2, 09 section 5.1): the media path in the PL is the MAC media
//! lane, `tunnel_net_rx`, `tunnel_media_engine` and `tunnel_net_tx`
//! (`fpga/INTERFACE.md`). The PS programs its flow and its network
//! settings through one register block, the media control ABI 1.0
//! ("TMC1", `fpga/board/README.md`, "Hardware-class PS contract"); [`regs`]
//! has its offsets.
//!
//! - [`plan`]: which committed tables the engine can run, and the
//!   settings for each.
//! - [`PlEngine`]: the register driver.
//! - [`backend`]: the engine as the device's packet backend
//!   ([`crate::media::packet`]): the checked participant in Stage and
//!   Commit, and the owner of every RX and TX flow.
//! - [`model`]: a model of the block and of the engine at the datagram
//!   level, for the simulation.
//!
//! The engine has compile-time parameters ([`PlShape`]) and one flow ID for
//! receive and send: it runs one RX flow or one TX flow, or both of one
//! flow ID. The device declares only that ([`plan`]).

pub mod backend;
pub mod model;
pub mod plan;

use std::net::Ipv4Addr;

use tunnel_types::{FlowId, Generation, MediaTime, PacketTime, SampleRate};

use crate::mac::registers::Registers;
use plan::{Program, RxProgram, TxProgram};

/// Register offsets and values of the media control block (ABI 1.0).
pub mod regs {
    /// "TMC1".
    pub const ID_VALUE: u32 = 0x544d_4331;
    /// ABI major version 1 in `[31:16]`.
    pub const ABI_MAJOR: u32 = 1;
    /// Signature.
    pub const ID: u32 = 0x000;
    /// ABI version.
    pub const ABI: u32 = 0x004;
    /// `[15:0]` channels C, `[23:16]` packet samples N.
    pub const SHAPE: u32 = 0x008;
    /// Latency samples L.
    pub const LATENCY: u32 = 0x00c;
    /// Sample rate in Hz.
    pub const RATE: u32 = 0x010;
    /// Fixed internal time D in ns (PROF-12).
    pub const INTERNAL_DELAY: u32 = 0x014;
    /// Status.
    pub const STATUS: u32 = 0x018;
    /// Control: `[0]` RX enable, `[1]` TX enable.
    pub const CONTROL: u32 = 0x01c;
    /// Write a `COMMAND_*` value.
    pub const COMMAND: u32 = 0x020;
    /// RX: local MAC `[31:0]`.
    pub const RX_MAC_LOW: u32 = 0x040;
    /// RX: local MAC `[47:32]`.
    pub const RX_MAC_HIGH: u32 = 0x044;
    /// RX: local IPv4 address.
    pub const RX_IP: u32 = 0x048;
    /// RX: media UDP port.
    pub const RX_PORT: u32 = 0x04c;
    /// RX: `RX_*` flags, `[27:16]` VLAN ID.
    pub const RX_FLAGS: u32 = 0x050;
    /// RX: multicast group.
    pub const RX_GROUP: u32 = 0x054;
    /// TX: source MAC `[31:0]`.
    pub const TX_SRC_MAC_LOW: u32 = 0x060;
    /// TX: source MAC `[47:32]`.
    pub const TX_SRC_MAC_HIGH: u32 = 0x064;
    /// TX: destination MAC `[31:0]`.
    pub const TX_DST_MAC_LOW: u32 = 0x068;
    /// TX: destination MAC `[47:32]`.
    pub const TX_DST_MAC_HIGH: u32 = 0x06c;
    /// TX: source IPv4 address.
    pub const TX_SRC_IP: u32 = 0x070;
    /// TX: destination IPv4 address.
    pub const TX_DST_IP: u32 = 0x074;
    /// TX: `[31:16]` destination port, `[15:0]` source port.
    pub const TX_PORTS: u32 = 0x078;
    /// TX: `[5:0]` DSCP, `TX_*` flags, `[31:16]` VLAN TCI.
    pub const TX_FLAGS: u32 = 0x07c;
    /// TX: epoch (opaque to the PL).
    pub const TX_EPOCH: u32 = 0x080;
    /// Flow ID (nonzero).
    pub const FLOW_ID: u32 = 0x090;
    /// Layout generation `[15:0]`.
    pub const FLOW_GENERATION: u32 = 0x094;
    /// Activation media time `[31:0]` (a multiple of 24).
    pub const FLOW_ACTIVATE_LOW: u32 = 0x098;
    /// Activation media time `[63:32]`.
    pub const FLOW_ACTIVATE_HIGH: u32 = 0x09c;
    /// The first counter; [`super::PlCounters`] has the order.
    pub const COUNTERS: u32 = 0x100;
    /// Counter words.
    pub const COUNTER_WORDS: usize = 12;

    /// Status: RX settings apply pending.
    pub const RX_PENDING: u32 = 1 << 0;
    /// Status: TX settings apply pending.
    pub const TX_PENDING: u32 = 1 << 1;
    /// Status: flow apply pending.
    pub const FLOW_PENDING: u32 = 1 << 2;
    /// Status: the last RX apply was refused.
    pub const RX_ERROR: u32 = 1 << 3;
    /// Status: the last TX apply was refused.
    pub const TX_ERROR: u32 = 1 << 4;
    /// Status: the last flow apply was refused.
    pub const FLOW_ERROR: u32 = 1 << 5;
    /// Status: a flow is armed.
    pub const ARMED: u32 = 1 << 6;
    /// Status: the PTP clock's time is valid.
    pub const TIME_VALID: u32 = 1 << 7;

    /// Control: the media lane and presentation run.
    pub const RX_ENABLE: u32 = 1 << 0;
    /// Control: the source frames and `tunnel_net_tx` run.
    pub const TX_ENABLE: u32 = 1 << 1;

    /// Command: reset the engine (flow, buffers, counters); the applied
    /// settings stay.
    pub const COMMAND_RESET: u32 = 1;
    /// Command: apply the RX settings.
    pub const COMMAND_APPLY_RX: u32 = 2;
    /// Command: apply the TX settings.
    pub const COMMAND_APPLY_TX: u32 = 3;
    /// Command: apply the flow.
    pub const COMMAND_APPLY_FLOW: u32 = 4;

    /// RX flag: accept unicast to the local address.
    pub const RX_UNICAST: u32 = 1 << 0;
    /// RX flag: accept the group.
    pub const RX_MULTICAST: u32 = 1 << 1;
    /// RX flag: accept untagged frames.
    pub const RX_UNTAGGED: u32 = 1 << 2;
    /// RX flag: accept tagged frames of the VLAN ID.
    pub const RX_TAGGED: u32 = 1 << 3;

    /// TX flag: the destination is a multicast group.
    pub const TX_MULTICAST: u32 = 1 << 8;
    /// TX flag: the destination MAC is resolved.
    pub const TX_RESOLVED: u32 = 1 << 9;
    /// TX flag: send UDP checksum zero.
    pub const TX_UDP_ZERO: u32 = 1 << 10;
    /// TX flag: send tagged frames.
    pub const TX_TAGGED: u32 = 1 << 11;
}

/// Status polls before an apply counts as stuck. An apply is a single
/// configuration handshake: a few fabric cycles.
pub const MAX_POLLS: u32 = 10_000;

/// The compile-time parameters of the PL engine (`fpga/INTERFACE.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlShape {
    /// Channels C of its one flow.
    pub channels: u16,
    /// Packet time N.
    pub packet_time: PacketTime,
    /// Declared latency L in samples.
    pub latency: u32,
    /// The sample rate.
    pub rate: SampleRate,
    /// The fixed internal time D in ns ([PROF-12]).
    pub internal_delay_ns: u32,
}

/// The engine's counters (32-bit, wrap). Cumulative since its last reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlCounters {
    /// Packets accepted.
    pub received: u32,
    /// Duplicate packets.
    pub duplicate: u32,
    /// Late packets.
    pub late: u32,
    /// Packets lost ([TIME-47]).
    pub lost: u32,
    /// Invalid datagrams.
    pub invalid: u32,
    /// Datagrams of another flow.
    pub unknown_flow: u32,
    /// Datagrams of a wrong generation.
    pub wrong_generation: u32,
    /// Datagrams on the wrong path.
    pub path_mismatch: u32,
    /// Packets sent.
    pub sent: u32,
    /// Packets that `tunnel_net_tx` refused.
    pub tx_errors: u32,
    /// Frames presented with missing samples.
    pub missing: u32,
    /// Source frames taken.
    pub source_frames: u32,
}

impl PlCounters {
    fn from_words(words: [u32; regs::COUNTER_WORDS]) -> Self {
        let [
            received,
            duplicate,
            late,
            lost,
            invalid,
            unknown_flow,
            wrong_generation,
            path_mismatch,
            sent,
            tx_errors,
            missing,
            source_frames,
        ] = words;
        Self {
            received,
            duplicate,
            late,
            lost,
            invalid,
            unknown_flow,
            wrong_generation,
            path_mismatch,
            sent,
            tx_errors,
            missing,
            source_frames,
        }
    }

    /// Reads every counter of the block.
    pub fn read(registers: &mut impl Registers) -> Self {
        let mut words = [0; regs::COUNTER_WORDS];
        for (word, offset) in words.iter_mut().zip((regs::COUNTERS..).step_by(4)) {
            *word = registers.read(offset);
        }
        Self::from_words(words)
    }
}

/// An error of the media control block.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlError {
    /// The aperture is not the media control ABI 1.
    #[error("not the PL media control ABI 1: id {id:#010x}, abi {abi:#010x}")]
    Identity {
        /// Register 0x000.
        id: u32,
        /// Register 0x004.
        abi: u32,
    },
    /// The shape registers name no valid shape.
    #[error("the PL engine reports an invalid shape: {0:#010x}")]
    Shape(u32),
    /// An apply did not finish.
    #[error("the PL engine did not finish an apply")]
    Stuck,
    /// The engine refused an apply: the status error bit.
    #[error("the PL engine refused the {0} settings")]
    Refused(&'static str),
}

/// The local network identity of the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Local {
    /// The MAC address of the PL MAC (the TAP's address).
    pub mac: [u8; 6],
    /// The IPv4 address.
    pub address: Ipv4Addr,
    /// The media UDP port.
    pub media_port: u16,
}

/// What the engine runs now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Active {
    flow: Option<(FlowId, Generation)>,
    rx: Option<RxProgram>,
    tx: Option<TxProgram>,
}

/// The engine's register driver. It applies only what changed.
#[derive(Debug)]
pub struct PlEngine<R> {
    registers: R,
    shape: PlShape,
    local: Local,
    active: Active,
}

const fn mac_words(mac: [u8; 6]) -> [u32; 2] {
    [
        u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]),
        u32::from_be_bytes([0, 0, mac[0], mac[1]]),
    ]
}

impl<R: Registers> PlEngine<R> {
    /// Checks the identity, reads the shape, resets the engine and turns
    /// RX and TX off.
    ///
    /// # Errors
    ///
    /// [`PlError::Identity`], [`PlError::Shape`], or the reset's error.
    pub fn open(mut registers: R, local: Local) -> Result<Self, PlError> {
        let id = registers.read(regs::ID);
        let abi = registers.read(regs::ABI);
        if id != regs::ID_VALUE || abi >> 16 != regs::ABI_MAJOR {
            return Err(PlError::Identity { id, abi });
        }
        let shape = Self::read_shape(&mut registers)?;
        let mut engine = Self {
            registers,
            shape,
            local,
            active: Active::default(),
        };
        engine.stop()?;
        Ok(engine)
    }

    fn read_shape(registers: &mut R) -> Result<PlShape, PlError> {
        let word = registers.read(regs::SHAPE);
        let channels = u16::try_from(word & 0xffff).unwrap_or(0);
        let samples = u8::try_from((word >> 16) & 0xff).unwrap_or(0);
        let shape = PacketTime::from_samples(samples)
            .zip(SampleRate::from_hz(registers.read(regs::RATE)))
            .map(|(packet_time, rate)| PlShape {
                channels,
                packet_time,
                latency: registers.read(regs::LATENCY),
                rate,
                internal_delay_ns: registers.read(regs::INTERNAL_DELAY),
            })
            .filter(|shape| (1..=shape.packet_time.max_channels()).contains(&shape.channels));
        shape.ok_or(PlError::Shape(word))
    }

    /// The compile-time shape.
    pub fn shape(&self) -> PlShape {
        self.shape
    }

    /// The local identity.
    pub fn local(&self) -> Local {
        self.local
    }

    /// Runs `program` from media time `at` (a multiple of 24): a new flow
    /// ID resets the engine first, a new generation of the same flow
    /// switches at `at`, and changed settings apply now.
    ///
    /// # Errors
    ///
    /// [`PlError::Stuck`] or [`PlError::Refused`]; RX and TX are then off.
    pub fn program(&mut self, program: &Program, at: MediaTime) -> Result<(), PlError> {
        let result = self.apply(program, at);
        if result.is_err() {
            self.registers.write(regs::CONTROL, 0);
            self.active = Active::default();
        }
        result
    }

    fn apply(&mut self, program: &Program, at: MediaTime) -> Result<(), PlError> {
        if let Some(rx) = program.rx
            && self.active.rx != Some(rx)
        {
            self.write_rx(rx);
            self.command(
                regs::COMMAND_APPLY_RX,
                regs::RX_PENDING,
                regs::RX_ERROR,
                "RX",
            )?;
            self.active.rx = Some(rx);
        }
        if let Some(tx) = program.tx
            && self.active.tx != Some(tx)
        {
            self.write_tx(&tx);
            self.command(
                regs::COMMAND_APPLY_TX,
                regs::TX_PENDING,
                regs::TX_ERROR,
                "TX",
            )?;
            self.active.tx = Some(tx);
        }
        if program.flow != self.active.flow {
            let new_id = program.flow.map(|(id, _)| id) != self.active.flow.map(|(id, _)| id);
            if new_id {
                self.registers.write(regs::CONTROL, 0);
                self.registers.write(regs::COMMAND, regs::COMMAND_RESET);
                self.active.flow = None;
            }
            if let Some((id, generation)) = program.flow {
                let [low, high] =
                    [at.0 & 0xffff_ffff, at.0 >> 32].map(|half| u32::try_from(half).unwrap_or(0));
                self.registers.write(regs::FLOW_ID, id.get());
                self.registers
                    .write(regs::FLOW_GENERATION, u32::from(generation.0));
                self.registers.write(regs::FLOW_ACTIVATE_LOW, low);
                self.registers.write(regs::FLOW_ACTIVATE_HIGH, high);
                self.command(
                    regs::COMMAND_APPLY_FLOW,
                    regs::FLOW_PENDING,
                    regs::FLOW_ERROR,
                    "flow",
                )?;
            }
            self.active.flow = program.flow;
        }
        let mut control = 0;
        if program.rx.is_some() {
            control |= regs::RX_ENABLE;
        }
        if program.tx.is_some() {
            control |= regs::TX_ENABLE;
        }
        self.registers.write(regs::CONTROL, control);
        Ok(())
    }

    /// Turns RX and TX off and resets the engine.
    ///
    /// # Errors
    ///
    /// None today; kept for the board's apply checks.
    pub fn stop(&mut self) -> Result<(), PlError> {
        self.registers.write(regs::CONTROL, 0);
        self.registers.write(regs::COMMAND, regs::COMMAND_RESET);
        self.active = Active::default();
        Ok(())
    }

    /// The counters.
    pub fn counters(&mut self) -> PlCounters {
        PlCounters::read(&mut self.registers)
    }

    fn write_rx(&mut self, rx: RxProgram) {
        let [low, high] = mac_words(self.local.mac);
        let mut flags = regs::RX_UNTAGGED | regs::RX_UNICAST;
        if rx.group.is_some() {
            flags |= regs::RX_MULTICAST;
        }
        self.registers.write(regs::RX_MAC_LOW, low);
        self.registers.write(regs::RX_MAC_HIGH, high);
        self.registers
            .write(regs::RX_IP, u32::from(self.local.address));
        self.registers
            .write(regs::RX_PORT, u32::from(self.local.media_port));
        self.registers.write(regs::RX_FLAGS, flags);
        self.registers
            .write(regs::RX_GROUP, rx.group.map_or(0, u32::from));
    }

    fn write_tx(&mut self, tx: &TxProgram) {
        let [src_low, src_high] = mac_words(self.local.mac);
        let [dst_low, dst_high] = mac_words(tx.mac);
        let mut flags = u32::from(tx.dscp.get()) | regs::TX_RESOLVED;
        if tx.destination.ip().is_multicast() {
            flags |= regs::TX_MULTICAST;
        }
        self.registers.write(regs::TX_SRC_MAC_LOW, src_low);
        self.registers.write(regs::TX_SRC_MAC_HIGH, src_high);
        self.registers.write(regs::TX_DST_MAC_LOW, dst_low);
        self.registers.write(regs::TX_DST_MAC_HIGH, dst_high);
        self.registers
            .write(regs::TX_SRC_IP, u32::from(self.local.address));
        self.registers
            .write(regs::TX_DST_IP, u32::from(*tx.destination.ip()));
        self.registers.write(
            regs::TX_PORTS,
            (u32::from(tx.destination.port()) << 16) | u32::from(self.local.media_port),
        );
        self.registers.write(regs::TX_FLAGS, flags);
        self.registers.write(regs::TX_EPOCH, tx.epoch);
    }

    /// Writes an apply command and waits until `pending` clears; then
    /// `error` must be clear.
    fn command(
        &mut self,
        command: u32,
        pending: u32,
        error: u32,
        what: &'static str,
    ) -> Result<(), PlError> {
        self.registers.write(regs::COMMAND, command);
        for _ in 0..MAX_POLLS {
            let status = self.registers.read(regs::STATUS);
            if status & pending == 0 {
                return if status & error == 0 {
                    Ok(())
                } else {
                    Err(PlError::Refused(what))
                };
            }
        }
        Err(PlError::Stuck)
    }
}
