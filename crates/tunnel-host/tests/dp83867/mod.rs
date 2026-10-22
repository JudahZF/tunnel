//! A register model of one TI DP83867IR (RGZ package, default straps),
//! written from the data sheet SNLS484J (June 2026) independently of the
//! C++ model of `fpga/mdio/tests`: reset values of section 8, writable bits,
//! the three reset kinds of section 7.5.5, the 195 µs after `RESET_N`
//! (section 6.7), the REGCR/ADDAR access of section 7.4.2.1 (DEVAD 31
//! only) and the SFD variation report of section 7.3.2.1.

#![allow(dead_code, reason = "each test binary uses a part of the model")]

use std::collections::BTreeMap;
use std::time::Duration;

use tunnel_types::Instant;

/// T1 of section 6.7.
pub const SETTLE: Duration = Duration::from_micros(195);

/// Reset value and writable bits.
pub fn basic_field(reg: u8) -> Option<(u16, u16)> {
    Some(match reg {
        0x00 => (0x1140, 0xffc0),               // BMCR
        0x01 => (0x7949, 0x0000),               // BMSR
        0x02 => (0x2000, 0x0000),               // PHYIDR1
        0x03 => (0xa231, 0x0000),               // PHYIDR2
        0x04 => (0x01e1, 0xbdff),               // ANAR
        0x05 | 0x0a | 0x1f => (0x0000, 0x0000), // ANLPAR, STS1 (live), CTRL (acts)
        0x09 => (0x0300, 0xff80),               // CFG1
        0x0d => (0x0000, 0xc01f),               // REGCR
        0x0e => (0x0000, 0xffff),               // ADDAR
        0x10 => (0x5048, 0xc7f7),               // PHYCR
        0x11 => (0x0002, 0x0000),               // PHYSTS
        _ => return None,
    })
}

pub fn extended_field(reg: u16, rgmiidctl: u16) -> Option<(u16, u16)> {
    Some(match reg {
        0x0031 => (0x1090, 0x0181),    // CFG4
        0x0032 => (0x00d3, 0x00fb),    // RGMIICTL
        0x0033 => (0x0000, 0x0010),    // RGMIICTL2
        0x0055 => (0x0000, 0x0000),    // SKEW_FIFO
        0x0086 => (rgmiidctl, 0x00ff), // RGMIIDCTL (straps)
        0x00e9 => (0x9f22, 0xffff),    // SYNC_FIFO_CTRL
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Partner {
    pub fd1000: bool,
    pub fd100: bool,
    /// The local PHY resolves to 1000BASE-T leader; `SKEW_FIFO` of the link.
    pub leader: bool,
    pub skew: u16,
}

pub const GIGABIT: Partner = Partner {
    fd1000: true,
    fd100: true,
    leader: false,
    skew: 0x0032,
};

#[derive(Debug)]
pub struct Phy {
    pub address: u8,
    pub id: u16,
    pub rgmiidctl: u16,
    pub basic: BTreeMap<u8, u16>,
    pub extended: BTreeMap<u16, u16>,
    pub address_register: u16,
    pub in_reset: bool,
    pub reset_since: Instant,
    pub ready_at: Instant,
    pub cable: Option<Partner>,
    /// A broken PHY that links at 100 Mb/s whatever it advertises.
    pub ignores_advertisement: bool,
    pub shortest_pulse: Option<Duration>,
    pub early_frames: u32,
    pub unmodeled_writes: u32,
    pub hardware_resets: u32,
}

impl Phy {
    pub fn new(address: u8, rgmiidctl: u16) -> Self {
        let mut phy = Self {
            address,
            id: 0xa231,
            rgmiidctl,
            basic: BTreeMap::new(),
            extended: BTreeMap::new(),
            address_register: 0,
            // The FPGA holds both PHYs in reset until the PS releases them.
            in_reset: true,
            reset_since: Instant::from_nanos(0),
            ready_at: Instant::from_nanos(0),
            cable: None,
            ignores_advertisement: false,
            shortest_pulse: None,
            early_frames: 0,
            unmodeled_writes: 0,
            hardware_resets: 0,
        };
        phy.reset_registers(true);
        phy
    }

    pub fn reset_registers(&mut self, extended: bool) {
        for reg in 0..0x20 {
            if let Some((value, _)) = basic_field(reg)
                && (extended || reg < 0x10)
            {
                self.basic.insert(reg, value);
            }
        }
        if extended {
            for reg in [0x31, 0x32, 0x33, 0x55, 0x86, 0xe9] {
                self.extended
                    .insert(reg, extended_field(reg, self.rgmiidctl).unwrap().0);
            }
            self.address_register = 0;
        }
        self.basic.insert(0x03, self.id);
        self.negotiate();
    }

    /// A reset of the PHY that the bring-up did not make (power glitch).
    pub fn hardware_reset(&mut self) {
        self.hardware_resets += 1;
        self.reset_registers(true);
    }

    pub fn set_reset_pin(&mut self, low: bool, now: Instant) {
        if low && !self.in_reset {
            self.in_reset = true;
            self.reset_since = now;
            self.hardware_reset();
        } else if !low && self.in_reset {
            let pulse = now.saturating_since(self.reset_since);
            self.shortest_pulse = Some(self.shortest_pulse.map_or(pulse, |p| p.min(pulse)));
            self.in_reset = false;
            self.ready_at = now.saturating_add(SETTLE);
            self.negotiate();
        }
    }

    pub fn answers(&mut self, now: Instant) -> bool {
        if self.in_reset || now < self.ready_at {
            self.early_frames += 1;
            return false;
        }
        true
    }

    pub fn get(&self, reg: u8) -> u16 {
        self.basic.get(&reg).copied().unwrap_or(0)
    }

    pub fn read(&mut self, reg: u8) -> u16 {
        if reg == 0x0e {
            let regcr = self.get(0x0d);
            if regcr & 0x1f != 0x1f {
                return 0;
            }
            if regcr >> 14 == 0 {
                return self.address_register;
            }
            let target = self.address_register;
            if regcr >> 14 == 2 {
                self.address_register += 1;
            }
            return match target {
                0x0d | 0x0e => 0,
                reg @ 0..0x20 => self.get(u8::try_from(reg).unwrap()),
                reg => self.extended.get(&reg).copied().unwrap_or(0),
            };
        }
        self.get(reg)
    }

    pub fn write(&mut self, reg: u8, value: u16) {
        match reg {
            0x0e => {
                let regcr = self.get(0x0d);
                if regcr & 0x1f != 0x1f {
                    return;
                }
                if regcr >> 14 == 0 {
                    self.address_register = value;
                    return;
                }
                let target = self.address_register;
                if regcr >> 14 >= 2 {
                    self.address_register += 1;
                }
                match target {
                    0x0d | 0x0e => {}
                    reg @ 0..0x20 => self.write(u8::try_from(reg).unwrap(), value),
                    reg => match extended_field(reg, self.rgmiidctl) {
                        Some((_, writable)) => {
                            let old = self.extended[&reg];
                            self.extended
                                .insert(reg, (old & !writable) | (value & writable));
                        }
                        None => self.unmodeled_writes += 1,
                    },
                }
            }
            0x1f if value & 0x8000 != 0 => self.reset_registers(true),
            0x1f if value & 0x4000 != 0 => self.negotiate(),
            0x00 if value & 0x8000 != 0 => self.reset_registers(false),
            _ => match basic_field(reg) {
                Some((_, writable)) => {
                    let old = self.get(reg);
                    self.basic
                        .insert(reg, (old & !writable) | (value & writable));
                    if reg == 0x00 && value & 0x0200 != 0 {
                        self.basic.insert(0x00, self.get(0x00) & !0x0200);
                        self.negotiate();
                    }
                }
                None => self.unmodeled_writes += 1,
            },
        }
    }

    /// PHYSTS, STS1 and `SKEW_FIFO` after negotiation (IEEE 802.3 Annex
    /// 28B.3 priority, 1000 full first).
    pub fn negotiate(&mut self) {
        let mut physts = 0x0002;
        let mut sts1 = 0;
        let mut skew = 0;
        if let Some(partner) = self
            .cable
            .filter(|_| !self.in_reset && self.get(0x00) & 0x1000 != 0)
        {
            let gigabit = self.get(0x09) & 0x0200 != 0 && partner.fd1000;
            let fast =
                (self.get(0x04) & 0x0100 != 0 || self.ignores_advertisement) && partner.fd100;
            let speed = if gigabit && !self.ignores_advertisement {
                Some(2)
            } else if fast {
                Some(1)
            } else {
                None
            };
            if let Some(speed) = speed {
                physts = (speed << 14) | 0x2000 | 0x0800 | 0x0400 | 0x0002;
                sts1 = if partner.leader { 0x4000 } else { 0x0000 } | 0x0800;
                skew = partner.skew;
            }
        }
        self.basic.insert(0x11, physts);
        self.basic.insert(0x0a, sts1);
        self.extended.insert(0x55, skew);
    }

    pub fn plug(&mut self, partner: Option<Partner>) {
        self.cable = partner;
        self.negotiate();
    }

    pub fn ext(&self, reg: u16) -> u16 {
        self.extended[&reg]
    }
}
