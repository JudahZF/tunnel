//! The DP83867 bring-up (`tunnel_host::mac::phy`) through its MDIO backend
//! against a register model of `tunnel_mdio` with two DP83867IR PHYs.
//!
//! The PHY model is `dp83867/mod.rs`.

mod dp83867;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use dp83867::{GIGABIT, Partner, Phy};

use tunnel_host::mac::mdio::{Mdio, MdioError, PhySlot};
use tunnel_host::mac::phy::{BringUp, Event, Fault, LINK_POLL, RETRY};
use tunnel_host::mac::registers::{Registers, mdio};
use tunnel_types::Instant;

const PULSE_MIN: Duration = Duration::from_micros(1);

/// `tunnel_mdio` with its PHYs, at the time that the test sets.
#[derive(Debug)]
struct Bus {
    now: Instant,
    phys: Vec<Phy>,
    resets: u32,
    ext_address: u32,
    status: u32,
    result: u32,
    commands: u32,
}

#[derive(Clone, Debug)]
struct Model(Rc<RefCell<Bus>>);

impl Model {
    fn new(phys: Vec<Phy>) -> Self {
        Self(Rc::new(RefCell::new(Bus {
            now: Instant::from_nanos(0),
            phys,
            resets: 0b11,
            ext_address: 0,
            status: 0,
            result: 0,
            commands: 0,
        })))
    }

    fn with<T>(&self, f: impl FnOnce(&mut Bus) -> T) -> T {
        f(&mut self.0.borrow_mut())
    }

    fn phy<T>(&self, n: usize, f: impl FnOnce(&mut Phy) -> T) -> T {
        self.with(|bus| f(&mut bus.phys[n]))
    }
}

impl Bus {
    fn frame(&mut self, address: u8, read: bool, reg: u8, data: u16) -> Option<u16> {
        let now = self.now;
        let phy = self.phys.iter_mut().find(|phy| phy.address == address)?;
        if !phy.answers(now) {
            return None;
        }
        if read {
            Some(phy.read(reg))
        } else {
            phy.write(reg, data);
            Some(0)
        }
    }

    fn command(&mut self, command: u32) {
        self.commands += 1;
        let address = u8::try_from((command >> 21) & 0x1f).unwrap();
        let reg = u8::try_from((command >> 16) & 0x1f).unwrap();
        let data = u16::try_from(command & 0xffff).unwrap();
        let op = command >> 26;
        let read = op & 1 == 0;
        let answer = if op >= 2 {
            let ext = u16::try_from(self.ext_address).unwrap();
            self.frame(address, false, 0x0d, 0x001f);
            self.frame(address, false, 0x0e, ext);
            self.frame(address, false, 0x0d, 0x401f);
            self.frame(address, read, 0x0e, data)
        } else {
            self.frame(address, read, reg, data)
        };
        self.status = 0b10 | if read && answer.is_none() { 0b100 } else { 0 };
        self.result = if read {
            u32::from(answer.unwrap_or(0xffff))
        } else {
            0
        };
    }
}

impl Registers for Model {
    fn read(&mut self, offset: u32) -> u32 {
        self.with(|bus| match offset {
            mdio::ID => mdio::ID_VALUE,
            mdio::ABI => mdio::ABI_VALUE,
            mdio::SHAPE => (2 << 16) | 3,
            mdio::DIVIDER => 25,
            mdio::PHY_RESET => bus.resets,
            mdio::STATUS => bus.status,
            mdio::EXT_ADDRESS => bus.ext_address,
            mdio::RESULT => bus.result,
            _ => panic!("read of {offset:#x}"),
        })
    }

    fn write(&mut self, offset: u32, value: u32) {
        self.with(|bus| match offset {
            mdio::PHY_RESET => {
                bus.resets = value;
                let now = bus.now;
                for (bit, phy) in bus.phys.iter_mut().enumerate() {
                    phy.set_reset_pin(value & (1 << bit) != 0, now);
                }
            }
            mdio::EXT_ADDRESS => bus.ext_address = value,
            mdio::COMMAND => bus.command(value),
            _ => panic!("write of {offset:#x}"),
        });
    }
}

/// A reset that the PHY makes without the bring-up.
type Reset = fn(&mut Phy);

const PHY_A: PhySlot = PhySlot {
    address: 1,
    reset_bit: 0,
};
const PHY_B: PhySlot = PhySlot {
    address: 3,
    reset_bit: 1,
};

struct Rig {
    model: Model,
    mdio: Mdio<Model>,
    machine: BringUp,
    slot: PhySlot,
    now: Instant,
    events: Vec<Event>,
}

impl Rig {
    fn new(slot: PhySlot) -> Self {
        let model = Model::new(vec![Phy::new(1, 0x0035), Phy::new(3, 0x0077)]);
        let mdio = Mdio::open(model.clone()).unwrap();
        Self {
            model,
            mdio,
            machine: BringUp::new(),
            slot,
            now: Instant::from_nanos(1_000_000_000),
            events: Vec::new(),
        }
    }

    fn index(&self) -> usize {
        usize::from(self.slot.reset_bit)
    }

    /// Runs the machine until `until` from now, in the model's time.
    fn run_for(&mut self, span: Duration) {
        let end = self.now.saturating_add(span);
        while self.now < end {
            self.model.with(|bus| bus.now = self.now);
            let next = self
                .mdio
                .run(self.slot, &mut self.machine, self.now)
                .unwrap();
            while let Some(event) = self.machine.poll_event() {
                self.events.push(event);
            }
            assert!(next > self.now, "the machine must wait");
            self.now = next.min(end);
        }
    }

    fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// The configuration of the Qubit 2 board constraints is in the PHY.
    fn assert_configured(&self) {
        self.model.phy(self.index(), |phy| {
            assert_eq!(phy.ext(0x32) & 0b11, 0b10, "RX delay off, TX delay on");
            assert_eq!((phy.ext(0x86) >> 4) & 0xf, 0b0111, "TX delay 2.00 ns");
            assert_eq!(phy.ext(0xe9), 0xdf22, "SFD variation limit");
            assert_eq!(phy.get(0x04), 0x0001, "no 10/100, no PAUSE");
            assert_eq!(
                phy.get(0x09) & 0x0300,
                0x0200,
                "1000BASE-T full duplex only"
            );
            assert_eq!(phy.get(0x00) & 0x1000, 0x1000, "auto-negotiation on");
            assert_eq!(phy.unmodeled_writes, 0);
        });
    }
}

fn link_up(events: &[Event]) -> Option<(bool, u32)> {
    events.iter().find_map(|event| match event {
        Event::LinkUp {
            leader,
            sfd_variation_ns,
        } => Some((*leader, *sfd_variation_ns)),
        _ => None,
    })
}

/// The whole procedure on PHY A: reset with the data sheet's pulse and
/// settle times, the ID, the configuration with the strap values kept
/// where they are not set (RGMIIDCTL RX field 5, RGMIICTL thresholds), a
/// 1000 full duplex link and its SFD variation as follower (`SKEW_FIFO`
/// bits 3:0 = 2 → 16 ns).
#[test]
fn brings_a_phy_up_to_gigabit() {
    let mut rig = Rig::new(PHY_A);
    rig.model.phy(0, |phy| phy.plug(Some(GIGABIT)));
    rig.run_for(Duration::from_millis(50));
    let events = rig.take_events();
    assert_eq!(
        events[..2],
        [Event::Identified(0x2000_a231), Event::Configured]
    );
    assert_eq!(link_up(&events), Some((false, 16)));
    assert!(rig.machine.link_up());
    rig.assert_configured();
    rig.model.phy(0, |phy| {
        assert_eq!(phy.ext(0x32), 0x00d2);
        assert_eq!(phy.ext(0x86), 0x0075);
        assert_eq!(phy.early_frames, 0, "MDIO within 195 us of reset");
        assert_eq!(phy.get(0x11) >> 14, 2, "the model linked at 1000");
    });
    // PHY B stays in reset and untouched.
    rig.model.phy(1, |phy| {
        assert!(phy.in_reset);
        assert_eq!(phy.get(0x04), 0x01e1);
    });
    // Running: two basic reads per poll, no more events while nothing changes.
    let before = rig.model.with(|bus| bus.commands);
    rig.run_for(LINK_POLL * 10);
    assert_eq!(rig.model.with(|bus| bus.commands) - before, 20);
    assert!(rig.take_events().is_empty());
}

/// Every reset kind of section 7.5.5 restores ANAR, and the machine
/// configures the PHY again: the IEEE reset (BMCR\[15\], extended registers
/// kept), the global reset (CTRL\[15\]) and a hardware reset it did not make.
#[test]
fn reapplies_the_configuration_after_every_reset() {
    let mut rig = Rig::new(PHY_B);
    rig.model.phy(1, |phy| {
        phy.plug(Some(Partner {
            leader: true,
            ..GIGABIT
        }));
    });
    rig.run_for(Duration::from_millis(50));
    assert_eq!(
        link_up(&rig.take_events()),
        Some((true, 24)),
        "leader: bits 7:4"
    );
    let resets: [(&str, Reset); 3] = [
        ("BMCR", |phy| phy.write(0x00, 0x8000)),
        ("CTRL", |phy| phy.write(0x1f, 0x8000)),
        ("pin", Phy::hardware_reset),
    ];
    for (name, reset) in resets {
        rig.model.phy(1, reset);
        rig.run_for(LINK_POLL * 2);
        let events = rig.take_events();
        assert_eq!(events[0], Event::LinkDown, "{name}");
        assert_eq!(events[1], Event::ResetSeen, "{name}");
        assert!(link_up(&events).is_some(), "{name}: link back");
        rig.assert_configured();
    }
}

/// With 1000 full duplex only, a partner without it gives no link; a PHY
/// that links at 100 anyway is reported once, not used.
#[test]
fn refuses_links_below_gigabit_full_duplex() {
    let mut rig = Rig::new(PHY_A);
    let fast_only = Partner {
        fd1000: false,
        ..GIGABIT
    };
    rig.model.phy(0, |phy| phy.plug(Some(fast_only)));
    rig.run_for(Duration::from_secs(1));
    let events = rig.take_events();
    assert_eq!(events, [Event::Identified(0x2000_a231), Event::Configured]);
    assert_eq!(
        rig.model.phy(0, |phy| phy.get(0x11)),
        0x0002,
        "no common ability"
    );

    rig.model.phy(0, |phy| {
        phy.ignores_advertisement = true;
        phy.negotiate();
    });
    rig.run_for(Duration::from_secs(1));
    let events = rig.take_events();
    assert_eq!(events, [Event::NotGigabitFullDuplex(0x6c02)]);
    assert!(!rig.machine.link_up());
}

/// Cable out and in: link down, then a new link with its own SFD
/// variation.
#[test]
fn reports_link_changes() {
    let mut rig = Rig::new(PHY_A);
    rig.model.phy(0, |phy| phy.plug(Some(GIGABIT)));
    rig.run_for(Duration::from_millis(50));
    rig.take_events();
    rig.model.phy(0, |phy| phy.plug(None));
    rig.run_for(LINK_POLL * 2);
    assert_eq!(rig.take_events(), [Event::LinkDown]);
    rig.model.phy(0, |phy| {
        phy.plug(Some(Partner {
            skew: 0x0005,
            ..GIGABIT
        }));
    });
    rig.run_for(LINK_POLL * 2);
    assert_eq!(link_up(&rig.take_events()), Some((false, 40)));
}

/// No PHY at the address, and a PHY with another ID: a fault, a wait of
/// RETRY, then a new hardware reset.
#[test]
fn faults_retry_with_a_hardware_reset() {
    let mut rig = Rig::new(PhySlot {
        address: 7,
        reset_bit: 0,
    });
    rig.run_for(Duration::from_millis(500));
    assert_eq!(rig.take_events(), [Event::Fault(Fault::NoResponse)]);
    rig.run_for(RETRY);
    assert_eq!(rig.take_events(), [Event::Fault(Fault::NoResponse)]);
    // The second attempt pulsed the pin itself, for RESET_HOLD.
    rig.model.phy(0, |phy| {
        assert_eq!(phy.hardware_resets, 1);
        assert!(phy.shortest_pulse.unwrap() >= PULSE_MIN);
    });

    let mut rig = Rig::new(PHY_A);
    rig.model.phy(0, |phy| {
        phy.id = 0xa2f1;
        phy.hardware_reset();
    });
    rig.run_for(Duration::from_millis(500));
    assert_eq!(
        rig.take_events(),
        [Event::Fault(Fault::WrongId(0x2000_a2f1))]
    );
}

/// The backend refuses another block and a reset bit the block lacks.
#[test]
fn backend_checks_the_block() {
    #[derive(Debug)]
    struct Other;
    impl Registers for Other {
        fn read(&mut self, _: u32) -> u32 {
            0x544d_4143
        }
        fn write(&mut self, _: u32, _: u32) {}
    }
    assert!(matches!(Mdio::open(Other), Err(MdioError::Identity { .. })));
    let mut rig = Rig::new(PHY_A);
    let slot = PhySlot {
        address: 1,
        reset_bit: 2,
    };
    assert_eq!(
        rig.mdio.run(slot, &mut rig.machine, rig.now),
        Err(MdioError::Slot {
            address: 1,
            reset_bit: 2
        })
    );
}
