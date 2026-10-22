//! Sans-IO bring-up of one TI DP83867IR data PHY on Qubit 2.
//!
//! The values are the "Qubit 2 board constraints" of `fpga/mac/README.md`;
//! register facts are from the data sheet SNLS484J (June 2026):
//!
//! 1. Hardware reset: `RESET_N` low for [`RESET_HOLD`] (at least 1 µs,
//!    section 6.7 T4), then [`SETTLE`] (at least 195 µs before MDIO, T1).
//! 2. Identify: PHYIDR1/PHYIDR2 must be [`PHY_ID`] (revision ignored).
//! 3. Configure, in this order ([`CONFIGURATION`]): RX clock delay off and
//!    TX clock delay on (RGMIICTL 0x0032 bits 0 and 1), TX delay 2.00 ns
//!    (RGMIIDCTL 0x0086 bits 7:4 = 0111), SFD variation limit
//!    (`SYNC_FIFO_CTRL` 0x00E9 = 0xDF22, section 7.3.2.1), advertise neither
//!    10/100 nor PAUSE/asymmetric PAUSE (ANAR 0x0004 = 0x0001), 1000BASE-T
//!    full duplex only (CFG1 0x0009), then auto-negotiation on and restarted
//!    (BMCR 0x0000). The DP83867IR has no Energy Efficient Ethernet (the
//!    data sheet has no EEE registers and its MMD access takes DEVAD 31
//!    only), so EEE is off without a write.
//! 4. Verify: every written register (not BMCR, whose restart bit
//!    self-clears) must read back what was written.
//! 5. Run: every [`LINK_POLL`] read ANAR, then PHYSTS. Every reset type
//!    (pin, BMCR\[15\], CTRL\[15\]) restores ANAR to its strap value, so an
//!    ANAR other than 0x0001 means the PHY reset: the machine reports it and
//!    configures again. On each new link it reads STS1 (leader or follower)
//!    and `SKEW_FIFO` 0x0055 for the RX SFD variation of this link (section
//!    7.3.2.1: 8 ns per count, bits 7:4 as leader, 3:0 as follower).
//!
//! A missing answer, a wrong ID or a readback error is a fault: the machine
//! waits [`RETRY`] and starts again with a hardware reset.

use std::collections::VecDeque;
use std::time::Duration;

use tunnel_types::Instant;

/// OUI and model of the DP83867 (PHYIDR1 0x2000, PHYIDR2 0xA23x).
pub const PHY_ID: u32 = 0x2000_a230;
/// The revision nibble is not checked.
pub const PHY_ID_MASK: u32 = 0xffff_fff0;
/// `RESET_N` low time.
pub const RESET_HOLD: Duration = Duration::from_millis(1);
/// Time after `RESET_N` rises before the first MDIO frame.
pub const SETTLE: Duration = Duration::from_millis(1);
/// Interval of the reset and link checks.
pub const LINK_POLL: Duration = Duration::from_millis(100);
/// Wait after a fault before the next hardware reset.
pub const RETRY: Duration = Duration::from_secs(1);
/// The ANAR value after configuration.
pub const ANAR_CONFIGURED: u16 = 0x0001;
/// SFD variation per `SKEW_FIFO` count.
pub const SFD_STEP_NS: u32 = 8;

/// A PHY register.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Register {
    /// Registers 0x00..0x1F, direct Clause 22 access.
    Basic(u8),
    /// Extended registers through REGCR/ADDAR.
    Extended(u16),
}

/// BMCR.
pub const BMCR: Register = Register::Basic(0x00);
/// PHYIDR1.
pub const PHYIDR1: Register = Register::Basic(0x02);
/// PHYIDR2.
pub const PHYIDR2: Register = Register::Basic(0x03);
/// ANAR.
pub const ANAR: Register = Register::Basic(0x04);
/// CFG1.
pub const CFG1: Register = Register::Basic(0x09);
/// STS1.
pub const STS1: Register = Register::Basic(0x0a);
/// PHYSTS.
pub const PHYSTS: Register = Register::Basic(0x11);
/// RGMIICTL.
pub const RGMIICTL: Register = Register::Extended(0x0032);
/// `SKEW_FIFO`.
pub const SKEW_FIFO: Register = Register::Extended(0x0055);
/// RGMIIDCTL.
pub const RGMIIDCTL: Register = Register::Extended(0x0086);
/// `SYNC_FIFO_CTRL`.
pub const SYNC_FIFO_CTRL: Register = Register::Extended(0x00e9);

/// One configuration write: the new value is `(old & !clear) | set`; with
/// `clear == 0xffff` the old value is not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    /// The register.
    pub register: Register,
    /// Bits to clear.
    pub clear: u16,
    /// Bits to set.
    pub set: u16,
}

impl Change {
    const fn read_first(self) -> bool {
        self.clear != 0xffff
    }
}

/// The configuration, in write order. BMCR is last: the restart uses the
/// new advertisement.
pub const CONFIGURATION: [Change; 6] = [
    // RGMII_RX_CLK_DELAY off, RGMII_TX_CLK_DELAY on.
    Change {
        register: RGMIICTL,
        clear: 0x0001,
        set: 0x0002,
    },
    // RGMII_TX_DELAY_CTRL = 0111 (2.00 ns); the RX field is unused.
    Change {
        register: RGMIIDCTL,
        clear: 0x00f0,
        set: 0x0070,
    },
    Change {
        register: SYNC_FIFO_CTRL,
        clear: 0xffff,
        set: 0xdf22,
    },
    Change {
        register: ANAR,
        clear: 0xffff,
        set: ANAR_CONFIGURED,
    },
    // Advertise 1000BASE-T full duplex, not half duplex.
    Change {
        register: CFG1,
        clear: 0x0100,
        set: 0x0200,
    },
    // Auto-negotiation on and restarted; no loopback, power-down or isolate.
    Change {
        register: BMCR,
        clear: 0x4c00,
        set: 0x1200,
    },
];

/// What the machine asks the MDIO backend to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Hold (true) or release (false) the PHY's `RESET_N`.
    Reset(bool),
    /// Read a register.
    Read(Register),
    /// Write a register.
    Write(Register, u16),
}

/// The backend's answer to a [`Request`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// A reset or write finished.
    Done,
    /// A read returned this value.
    Value(u16),
    /// No PHY answered a read.
    NoResponse,
}

/// The next thing to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Do this, then call [`BringUp::complete`].
    Request(Request),
    /// Call [`BringUp::poll`] again at this time.
    WaitUntil(Instant),
}

/// Why the machine starts again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A read had no answer.
    NoResponse,
    /// PHYIDR1/PHYIDR2 are not a DP83867.
    WrongId(u32),
    /// A configured register does not read back.
    Readback {
        /// The register.
        register: Register,
        /// What was written.
        wrote: u16,
        /// What it reads.
        read: u16,
    },
}

/// A report for the MAC driver and the operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The PHY answered with this ID after a hardware reset.
    Identified(u32),
    /// The configuration was written and verified.
    Configured,
    /// ANAR showed a PHY reset that this machine did not make; the
    /// configuration follows again.
    ResetSeen,
    /// A 1000 Mb/s full duplex link.
    LinkUp {
        /// 1000BASE-T leader (master) side.
        leader: bool,
        /// RX SFD variation of this link: add it to the RX latency
        /// register (`fpga/mac/CALIBRATION.md`).
        sfd_variation_ns: u32,
    },
    /// The link went down, or a reset or fault ended it.
    LinkDown,
    /// A link that is not 1000 Mb/s full duplex (the MAC cannot use it).
    /// PHYSTS is attached. It is reported once per link.
    NotGigabitFullDuplex(u16),
    /// The machine starts again after [`RETRY`].
    Fault(Fault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    Anar,
    Physts,
    Sts1,
    Skew { leader: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Assert `RESET_N`; then hold until the time.
    Hold(Option<Instant>),
    Settle(Instant),
    Identify(Option<u16>),
    /// Configuration step and the value read for it.
    Configure(usize, Option<u16>),
    Verify(usize),
    Running(Instant, Check),
    Backoff(Instant),
}

/// The bring-up machine of one PHY.
#[derive(Debug)]
pub struct BringUp {
    state: State,
    written: [u16; CONFIGURATION.len()],
    reapply: bool,
    link_up: bool,
    reported_wrong_link: bool,
    events: VecDeque<Event>,
}

impl Default for BringUp {
    fn default() -> Self {
        Self::new()
    }
}

impl BringUp {
    /// A machine that starts with a hardware reset.
    pub fn new() -> Self {
        Self {
            state: State::Hold(None),
            written: [0; CONFIGURATION.len()],
            reapply: false,
            link_up: false,
            reported_wrong_link: false,
            events: VecDeque::new(),
        }
    }

    /// Starts again with a hardware reset.
    pub fn reset(&mut self) {
        self.link_lost();
        self.state = State::Hold(None);
    }

    /// The next step at `now`.
    pub fn poll(&mut self, now: Instant) -> Step {
        loop {
            let request = match self.state {
                State::Hold(None) => Request::Reset(true),
                State::Hold(Some(until)) | State::Settle(until) | State::Backoff(until)
                    if now < until =>
                {
                    return Step::WaitUntil(until);
                }
                State::Hold(Some(_)) => Request::Reset(false),
                State::Settle(_) => {
                    self.state = State::Identify(None);
                    continue;
                }
                State::Backoff(_) => {
                    self.state = State::Hold(None);
                    continue;
                }
                State::Identify(None) => Request::Read(PHYIDR1),
                State::Identify(Some(_)) => Request::Read(PHYIDR2),
                State::Configure(step, read) => {
                    let change = CONFIGURATION[step];
                    match read {
                        None if change.read_first() => Request::Read(change.register),
                        _ => Request::Write(change.register, Self::value(step, read)),
                    }
                }
                State::Verify(step) => Request::Read(CONFIGURATION[step].register),
                State::Running(due, Check::Anar) if now < due => return Step::WaitUntil(due),
                State::Running(_, Check::Anar) => Request::Read(ANAR),
                State::Running(_, Check::Physts) => Request::Read(PHYSTS),
                State::Running(_, Check::Sts1) => Request::Read(STS1),
                State::Running(_, Check::Skew { .. }) => Request::Read(SKEW_FIFO),
            };
            return Step::Request(request);
        }
    }

    /// The reply to the request that [`BringUp::poll`] returned.
    pub fn complete(&mut self, now: Instant, reply: Reply) {
        if reply == Reply::NoResponse {
            self.fault(now, Fault::NoResponse);
            return;
        }
        let value = match reply {
            Reply::Value(value) => value,
            _ => 0,
        };
        self.state = match self.state {
            State::Hold(None) => State::Hold(Some(now.saturating_add(RESET_HOLD))),
            State::Hold(Some(_)) => State::Settle(now.saturating_add(SETTLE)),
            State::Identify(None) => State::Identify(Some(value)),
            State::Identify(Some(high)) => {
                let id = (u32::from(high) << 16) | u32::from(value);
                if id & PHY_ID_MASK != PHY_ID {
                    self.fault(now, Fault::WrongId(id));
                    return;
                }
                self.events.push_back(Event::Identified(id));
                self.reapply = false;
                State::Configure(0, None)
            }
            State::Configure(step, None) if CONFIGURATION[step].read_first() => {
                State::Configure(step, Some(value))
            }
            State::Configure(step, read) => {
                self.written[step] = Self::value(step, read);
                if step + 1 < CONFIGURATION.len() {
                    State::Configure(step + 1, None)
                } else {
                    State::Verify(0)
                }
            }
            State::Verify(step) => {
                let wrote = self.written[step];
                if value != wrote {
                    let register = CONFIGURATION[step].register;
                    self.fault(
                        now,
                        Fault::Readback {
                            register,
                            wrote,
                            read: value,
                        },
                    );
                    return;
                }
                // BMCR is last and is not verified.
                if step + 2 < CONFIGURATION.len() {
                    State::Verify(step + 1)
                } else {
                    if !self.reapply {
                        self.events.push_back(Event::Configured);
                    }
                    State::Running(now, Check::Anar)
                }
            }
            State::Running(due, Check::Anar) => {
                if value == ANAR_CONFIGURED {
                    State::Running(due, Check::Physts)
                } else {
                    self.link_lost();
                    self.events.push_back(Event::ResetSeen);
                    self.reapply = true;
                    State::Configure(0, None)
                }
            }
            State::Running(_, Check::Physts) => self.link_status(now, value),
            State::Running(due, Check::Sts1) => State::Running(
                due,
                Check::Skew {
                    leader: value & 0x4000 != 0,
                },
            ),
            State::Running(_, Check::Skew { leader }) => {
                let count = if leader {
                    (value >> 4) & 0xf
                } else {
                    value & 0xf
                };
                self.link_up = true;
                self.events.push_back(Event::LinkUp {
                    leader,
                    sfd_variation_ns: u32::from(count) * SFD_STEP_NS,
                });
                State::Running(now.saturating_add(LINK_POLL), Check::Anar)
            }
            state @ (State::Settle(_) | State::Backoff(_)) => state,
        };
    }

    /// The next report.
    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// True while a 1000 Mb/s full duplex link is up.
    pub fn link_up(&self) -> bool {
        self.link_up
    }

    fn value(step: usize, read: Option<u16>) -> u16 {
        let change = CONFIGURATION[step];
        (read.unwrap_or(0) & !change.clear) | change.set
    }

    /// PHYSTS: speed 15:14 (10 = 1000), duplex 13, resolved 11, link 10.
    fn link_status(&mut self, now: Instant, physts: u16) -> State {
        let next = State::Running(now.saturating_add(LINK_POLL), Check::Anar);
        let up = physts & 0x0c00 == 0x0c00;
        if !up {
            self.link_lost();
            self.reported_wrong_link = false;
            return next;
        }
        if physts >> 14 != 2 || physts & 0x2000 == 0 {
            self.link_lost();
            if !self.reported_wrong_link {
                self.reported_wrong_link = true;
                self.events.push_back(Event::NotGigabitFullDuplex(physts));
            }
            return next;
        }
        if self.link_up {
            next
        } else {
            State::Running(now, Check::Sts1)
        }
    }

    fn link_lost(&mut self) {
        if self.link_up {
            self.link_up = false;
            self.events.push_back(Event::LinkDown);
        }
    }

    fn fault(&mut self, now: Instant, fault: Fault) {
        self.link_lost();
        self.events.push_back(Event::Fault(fault));
        self.state = State::Backoff(now.saturating_add(RETRY));
    }
}
