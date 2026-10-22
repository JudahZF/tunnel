//! The board [`FabricClock`]: `tunnel_disciplined_clock` through its PS
//! register bridge `tunnel_clock_axi` (`fpga/clock/ps`). The register map
//! is in `fpga/clock/README.md`, "PS register interface"; [`regs`] has its
//! offsets.
//!
//! Each command stages all twelve words, issues them, waits for the held
//! response and pops it. UIO cannot report an AXI SLVERR, so the driver
//! only writes what the bridge accepts in its state, and checks the status
//! after each action. [`model`] is a register model of the bridge for the
//! simulation.
//!
//! The clock's epoch field stays 0: the PS does not copy Tunnel epochs into
//! the fabric clock, so an epoch change does not flush the MAC timestamp
//! queues, and MAC records carry epoch 0.

pub mod model;

use tunnel_types::{ClockState, PtpTimestamp, SampleRate};

use super::hardware::{FabricAction, FabricClock, FabricClockError};
use crate::mac::registers::Registers;

/// Register offsets and values of the bridge (ABI 1.0).
pub mod regs {
    /// "TCK1".
    pub const ID_VALUE: u32 = 0x5443_4b31;
    /// ABI major version 1 in `[31:16]`.
    pub const ABI_MAJOR: u32 = 1;
    /// Signature.
    pub const ID: u32 = 0x000;
    /// ABI version.
    pub const ABI: u32 = 0x004;
    /// Capabilities.
    pub const CAPS: u32 = 0x008;
    /// The reference clock in Hz (`REF_HZ`).
    pub const REF_HZ: u32 = 0x00c;
    /// Status.
    pub const STATUS: u32 = 0x010;
    /// The held response's error code `[3:0]`.
    pub const RESPONSE: u32 = 0x014;
    /// Commands accepted since reset.
    pub const COMMANDS: u32 = 0x018;
    /// Timeline flushes since reset.
    pub const FLUSHES: u32 = 0x01c;
    /// Write an `ACTION_*` value.
    pub const ACTION: u32 = 0x040;
    /// Staging word n at `STAGE + 4n`, n = 0..11.
    pub const STAGE: u32 = 0x080;
    /// Held snapshot word n at `SNAPSHOT + 4n`, n = 0..14.
    pub const SNAPSHOT: u32 = 0x100;
    /// PPS control: `[0]` enable.
    pub const PPS_CONTROL: u32 = 0x140;
    /// PPS width in ns, 1..=999,999,999.
    pub const PPS_WIDTH: u32 = 0x144;
    /// PPS rising edges since reset.
    pub const PPS_COUNT: u32 = 0x148;
    /// The last rising edge: seconds `[31:0]`.
    pub const PPS_SECONDS_LOW: u32 = 0x14c;
    /// The last rising edge: seconds `[47:32]`.
    pub const PPS_SECONDS_HIGH: u32 = 0x150;
    /// The last rising edge: nanoseconds.
    pub const PPS_NANOSECONDS: u32 = 0x154;
    /// The last rising edge: fraction (2^-32 ns).
    pub const PPS_FRACTION: u32 = 0x158;

    /// Capability: commands.
    pub const CAP_COMMAND: u32 = 1 << 0;
    /// Capability: snapshots.
    pub const CAP_SNAPSHOT: u32 = 1 << 1;
    /// Capability: PS event queues (the test bench only).
    pub const CAP_EVENTS: u32 = 1 << 2;
    /// Capability: the PPS output and its registers.
    pub const CAP_PPS: u32 = 1 << 3;

    /// Status: a command is issued and not accepted yet.
    pub const COMMAND_PENDING: u32 = 1 << 0;
    /// Status: a response is held.
    pub const RESPONSE_VALID: u32 = 1 << 1;
    /// Status: a snapshot is held.
    pub const SNAPSHOT_VALID: u32 = 1 << 2;
    /// Status: local time is initialized.
    pub const INITIALIZED: u32 = 1 << 5;
    /// Status: system time is valid.
    pub const TIME_VALID: u32 = 1 << 6;
    /// Status: media time is valid.
    pub const MEDIA_VALID: u32 = 1 << 7;
    /// Status: the clock rate is 96 kHz.
    pub const RATE_96K: u32 = 1 << 12;
    /// Status: the clock state code is `[15:13]`.
    pub const STATE_SHIFT: u32 = 13;

    /// Action: issue the staged command.
    pub const ACTION_ISSUE: u32 = 1;
    /// Action: pop the held response.
    pub const ACTION_POP_RESPONSE: u32 = 2;
    /// Action: request a snapshot.
    pub const ACTION_SNAPSHOT: u32 = 3;
    /// Action: pop the held snapshot.
    pub const ACTION_POP_SNAPSHOT: u32 = 4;

    /// Command SEED.
    pub const OP_SEED: u32 = 0;
    /// Command STEP.
    pub const OP_STEP: u32 = 1;
    /// Command FREQUENCY.
    pub const OP_FREQUENCY: u32 = 2;
    /// Command STATE.
    pub const OP_STATE: u32 = 3;
    /// State code "off".
    pub const STATE_OFF: u32 = 6;
    /// Staging word 11: `[2:0]` state, `[3]` `time_valid`, `[4]` 96 kHz.
    pub const STAGE_VALID: u32 = 1 << 3;
    /// Staging word 11: 96 kHz.
    pub const STAGE_RATE_96K: u32 = 1 << 4;
}

/// Status polls before the bridge counts as stuck. A poll is one bus read
/// (at least about 100 ns on the Zynq GP port); the slowest command (SEED,
/// STEP) takes 513 reference cycles, 4.1 µs at 125 MHz.
pub const MAX_POLLS: u32 = 100_000;

/// The ID of a clock state in the command contract.
pub const fn state_code(state: ClockState) -> u32 {
    match state {
        ClockState::Listening => 0,
        ClockState::Acquiring => 1,
        ClockState::Locked => 2,
        ClockState::Holdover => 3,
        ClockState::Claiming => 4,
        ClockState::Master => 5,
    }
}

/// An error of the bridge, apart from a refused command.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BridgeError {
    /// The aperture is not the clock bridge ABI 1 with commands and
    /// snapshots.
    #[error("not the clock bridge ABI 1: id {id:#010x}, abi {abi:#010x}, caps {caps:#x}")]
    Identity {
        /// Register 0x000.
        id: u32,
        /// Register 0x004.
        abi: u32,
        /// Register 0x008.
        caps: u32,
    },
    /// The bridge has no PPS output.
    #[error("the clock bridge has no PPS output")]
    NoPps,
    /// A PPS width outside 1..=999,999,999 ns.
    #[error("PPS width {0} ns is outside 1..=999999999")]
    PpsWidth(u32),
    /// An action did not complete.
    #[error("the clock bridge did not answer")]
    NoResponse,
}

/// A coherent reading of the clock (`tunnel_disciplined_clock` snapshot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// PTP seconds (48 bits).
    pub seconds: u64,
    /// Nanoseconds within the second.
    pub nanoseconds: u32,
    /// Fraction of a nanosecond in 2^-32 ns.
    pub fraction: u32,
    /// Media time: the index of the last sample edge (`media_time`).
    pub media: u64,
    /// The timeline: it changes at each seed, step, epoch change and entry
    /// to off.
    pub timeline: u64,
    /// The epoch of the last SEED or STATE.
    pub epoch: u32,
    /// The state code (0..5 as [`ClockState`], 6 off).
    pub state: u32,
    /// System time valid.
    pub time_valid: bool,
    /// Media time valid.
    pub media_valid: bool,
    /// The applied frequency adjustment in ppt.
    pub frequency_ppt: i64,
}

impl Snapshot {
    fn decode(words: &[u32; 15]) -> Self {
        let wide = |low: usize| u64::from(words[low]) | (u64::from(words[low + 1]) << 32);
        Self {
            seconds: u64::from(words[0]) | (u64::from(words[1] & 0xffff) << 32),
            nanoseconds: words[2],
            fraction: words[3],
            media: wide(4),
            timeline: wide(6),
            epoch: words[8],
            state: words[9] & 0x7,
            time_valid: words[9] & (1 << 3) != 0,
            media_valid: words[9] & (1 << 4) != 0,
            frequency_ppt: i64::from_ne_bytes(wide(10).to_ne_bytes()),
        }
    }

    /// The PTP time of the reading.
    pub fn time(&self) -> Option<PtpTimestamp> {
        PtpTimestamp::new(self.seconds, self.nanoseconds).ok()
    }
}

/// The last PPS rising edge: the clock reading at that edge
/// (`fpga/clock/rtl/tunnel_clock_pps.sv`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PpsEdge {
    /// Rising edges since reset (wraps).
    pub count: u32,
    /// The local PTP time of the edge.
    pub time: PtpTimestamp,
    /// Fraction of a nanosecond in 2^-32 ns.
    pub fraction: u32,
}

/// The fabric clock through its register bridge.
#[derive(Debug)]
pub struct BridgeClock<R> {
    registers: R,
    rate: SampleRate,
    caps: u32,
    reference_hz: u32,
}

impl<R: Registers> BridgeClock<R> {
    /// Checks the bridge's identity and drops a response or snapshot that
    /// an earlier owner left held. `rate` is the system rate that SEED
    /// gives the clock: a hardware-class device has one (its PL build).
    ///
    /// # Errors
    ///
    /// [`BridgeError::Identity`], or [`BridgeError::NoResponse`] when a
    /// pending command never completes.
    pub fn open(mut registers: R, rate: SampleRate) -> Result<Self, BridgeError> {
        let id = registers.read(regs::ID);
        let abi = registers.read(regs::ABI);
        let caps = registers.read(regs::CAPS);
        let needed = regs::CAP_COMMAND | regs::CAP_SNAPSHOT;
        if id != regs::ID_VALUE || abi >> 16 != regs::ABI_MAJOR || caps & needed != needed {
            return Err(BridgeError::Identity { id, abi, caps });
        }
        let reference_hz = registers.read(regs::REF_HZ);
        let mut clock = Self {
            registers,
            rate,
            caps,
            reference_hz,
        };
        if clock.status() & regs::COMMAND_PENDING != 0 {
            clock.wait(regs::RESPONSE_VALID, true)?;
        }
        if clock.status() & regs::RESPONSE_VALID != 0 {
            clock.act(regs::ACTION_POP_RESPONSE, regs::RESPONSE_VALID, false)?;
        }
        if clock.status() & regs::SNAPSHOT_VALID != 0 {
            clock.act(regs::ACTION_POP_SNAPSHOT, regs::SNAPSHOT_VALID, false)?;
        }
        Ok(clock)
    }

    /// The reference clock frequency in Hz.
    pub fn reference_hz(&self) -> u32 {
        self.reference_hz
    }

    /// The status register.
    pub fn status(&mut self) -> u32 {
        self.registers.read(regs::STATUS)
    }

    /// A coherent snapshot of the clock.
    ///
    /// # Errors
    ///
    /// [`BridgeError::NoResponse`].
    pub fn snapshot(&mut self) -> Result<Snapshot, BridgeError> {
        self.act(regs::ACTION_SNAPSHOT, regs::SNAPSHOT_VALID, true)?;
        let mut words = [0; 15];
        for (word, offset) in words.iter_mut().zip((regs::SNAPSHOT..).step_by(4)) {
            *word = self.registers.read(offset);
        }
        self.act(regs::ACTION_POP_SNAPSHOT, regs::SNAPSHOT_VALID, false)?;
        Ok(Snapshot::decode(&words))
    }

    /// Turns the PPS output on or off and sets its width.
    ///
    /// # Errors
    ///
    /// [`BridgeError::NoPps`] or [`BridgeError::PpsWidth`].
    pub fn set_pps(&mut self, enable: bool, width_ns: u32) -> Result<(), BridgeError> {
        if self.caps & regs::CAP_PPS == 0 {
            return Err(BridgeError::NoPps);
        }
        if !(1..=999_999_999).contains(&width_ns) {
            return Err(BridgeError::PpsWidth(width_ns));
        }
        self.registers.write(regs::PPS_WIDTH, width_ns);
        self.registers.write(regs::PPS_CONTROL, u32::from(enable));
        Ok(())
    }

    /// The last PPS rising edge, `None` before the first. It reads the
    /// count before and after the edge words, and again while they differ.
    ///
    /// # Errors
    ///
    /// [`BridgeError::NoPps`], or [`BridgeError::NoResponse`] when the
    /// count never holds still.
    pub fn pps_edge(&mut self) -> Result<Option<PpsEdge>, BridgeError> {
        if self.caps & regs::CAP_PPS == 0 {
            return Err(BridgeError::NoPps);
        }
        for _ in 0..MAX_POLLS {
            let count = self.registers.read(regs::PPS_COUNT);
            let low = self.registers.read(regs::PPS_SECONDS_LOW);
            let high = self.registers.read(regs::PPS_SECONDS_HIGH);
            let nanoseconds = self.registers.read(regs::PPS_NANOSECONDS);
            let fraction = self.registers.read(regs::PPS_FRACTION);
            if self.registers.read(regs::PPS_COUNT) != count {
                continue;
            }
            if count == 0 {
                return Ok(None);
            }
            let seconds = u64::from(low) | (u64::from(high & 0xffff) << 32);
            let time =
                PtpTimestamp::new(seconds, nanoseconds).map_err(|_| BridgeError::NoResponse)?;
            return Ok(Some(PpsEdge {
                count,
                time,
                fraction,
            }));
        }
        Err(BridgeError::NoResponse)
    }

    /// Writes `action` and polls until the status bit `bit` is `set`. A
    /// refused write (SLVERR, invisible through UIO) leaves the bit as it
    /// was, so the write is repeated once halfway through the polls.
    fn act(&mut self, action: u32, bit: u32, set: bool) -> Result<(), BridgeError> {
        self.registers.write(regs::ACTION, action);
        for poll in 0..MAX_POLLS {
            if (self.status() & bit != 0) == set {
                return Ok(());
            }
            if poll == MAX_POLLS / 2 {
                self.registers.write(regs::ACTION, action);
            }
        }
        Err(BridgeError::NoResponse)
    }

    /// Polls until the status bit `bit` is `set`.
    fn wait(&mut self, bit: u32, set: bool) -> Result<(), BridgeError> {
        for _ in 0..MAX_POLLS {
            if (self.status() & bit != 0) == set {
                return Ok(());
            }
        }
        Err(BridgeError::NoResponse)
    }

    /// Stages, issues and completes one command; the response's error.
    fn command(&mut self, stage: &[u32; 12]) -> Result<(), FabricClockError> {
        for (offset, &word) in (regs::STAGE..).step_by(4).zip(stage) {
            self.registers.write(offset, word);
        }
        self.registers.write(regs::ACTION, regs::ACTION_ISSUE);
        self.wait(regs::RESPONSE_VALID, true)
            .map_err(|_| FabricClockError::NoResponse)?;
        // The error code is [3:0].
        #[allow(clippy::cast_possible_truncation, reason = "a 4-bit field")]
        let error = (self.registers.read(regs::RESPONSE) & 0xf) as u8;
        self.act(regs::ACTION_POP_RESPONSE, regs::RESPONSE_VALID, false)
            .map_err(|_| FabricClockError::NoResponse)?;
        match error {
            0 => Ok(()),
            code => Err(FabricClockError::Refused(code)),
        }
    }

    /// The timeline after a command.
    fn timeline(&mut self) -> Result<u64, FabricClockError> {
        self.snapshot()
            .map(|snapshot| snapshot.timeline)
            .map_err(|_| FabricClockError::NoResponse)
    }

    /// Staging word 11 with the clock's current state, validity and rate:
    /// a SEED keeps the state that STATE last gave.
    fn current_state_word(&mut self) -> u32 {
        let status = self.status();
        let state = (status >> regs::STATE_SHIFT) & 0x7;
        let valid = if status & regs::TIME_VALID != 0 {
            regs::STAGE_VALID
        } else {
            0
        };
        state | valid
    }
}

/// Splits a 64-bit value into its low and high register words.
#[allow(clippy::cast_possible_truncation, reason = "each half is 32 bits")]
const fn halves(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

impl<R: Registers + Send> FabricClock for BridgeClock<R> {
    fn apply(&mut self, action: FabricAction) -> Result<u64, FabricClockError> {
        let mut stage = [0; 12];
        match action {
            FabricAction::Seed(time) => {
                let [low, high] = halves(time.seconds());
                stage[0] = regs::OP_SEED;
                stage[1] = low;
                stage[2] = high;
                stage[3] = time.nanoseconds();
                let rate = if self.rate == SampleRate::Hz96000 {
                    regs::STAGE_RATE_96K
                } else {
                    0
                };
                stage[11] = self.current_state_word() | rate;
            }
            FabricAction::Step(delta) => {
                stage[0] = regs::OP_STEP;
                let bits = u128::from_ne_bytes(delta.to_ne_bytes());
                let [w0, w1] = halves(u64::try_from(bits & u128::from(u64::MAX)).unwrap_or(0));
                let [w2, w3] = halves(u64::try_from(bits >> 64).unwrap_or(0));
                stage[4..8].copy_from_slice(&[w0, w1, w2, w3]);
            }
            FabricAction::Frequency(adjust) => {
                stage[0] = regs::OP_FREQUENCY;
                let [low, high] = halves(u64::from_ne_bytes(adjust.0.to_ne_bytes()));
                stage[8] = low;
                stage[9] = high;
            }
        }
        self.command(&stage)?;
        self.timeline()
    }

    /// The clock requires validity in holdover; a machine can enter
    /// holdover before it ever locked, so holdover without validity goes to
    /// the clock as acquiring.
    fn set_state(&mut self, state: ClockState, valid: bool) -> Result<u64, FabricClockError> {
        let state = match state {
            ClockState::Holdover if !valid => ClockState::Acquiring,
            state => state,
        };
        let rate_96k = (self.status() & regs::RATE_96K) >> 8;
        let mut words = [0; 12];
        words[0] = regs::OP_STATE;
        // The rate must stay; the epoch stays 0 (see the module docs).
        words[11] = state_code(state) | if valid { regs::STAGE_VALID } else { 0 } | rate_96k;
        self.command(&words)?;
        self.timeline()
    }

    fn now(&mut self) -> Option<PtpTimestamp> {
        if self.status() & regs::INITIALIZED == 0 {
            return None;
        }
        self.snapshot().ok().and_then(|snapshot| snapshot.time())
    }
}
