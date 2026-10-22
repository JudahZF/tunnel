//! A register model of the clock bridge for the simulation: the bridge's
//! register rules and the command contract of `fpga/clock/README.md` on a
//! linear clock. The fabric time runs on its own oscillator against the
//! host clock, and only commands steer it.
//!
//! It answers at once: no preparation delay, no reference-cycle
//! quantization. Each access that the RTL would refuse with SLVERR is
//! counted ([`SharedBridge::refused`]); on the board UIO would not see it.
//! The co-simulation (`fpga/clock/tests/cosim`) checks the driver against
//! the real RTL.

use std::sync::{Arc, Mutex, MutexGuard};

use tunnel_types::{Instant, SampleRate};

use super::regs;
use crate::clock::Clock;

const NS_PER_S: i128 = 1_000_000_000;
const PPT: i128 = 1_000_000_000_000;
/// The largest PTP time + 1 ns.
const PTP_END: i128 = (1 << 48) * NS_PER_S;
/// The model's reference clock.
pub const REFERENCE_HZ: u32 = 125_000_000;
/// One reference cycle in ns.
const INCREMENT_NS: i128 = 8;

/// Fabric time as a linear function of host time.
#[derive(Clone, Copy, Debug)]
struct Line {
    anchor: Instant,
    anchor_ns: i128,
    /// The PL oscillator against the host's, in ppb.
    oscillator_ppb: i64,
    /// The applied FREQUENCY, in ppt.
    adjust_ppt: i64,
}

impl Line {
    fn rate_ppt(&self) -> i128 {
        PPT + i128::from(self.oscillator_ppb) * 1000 + i128::from(self.adjust_ppt)
    }

    fn at(&self, mono: Instant) -> i128 {
        let elapsed = i128::from(mono.as_nanos()) - i128::from(self.anchor.as_nanos());
        self.anchor_ns + (elapsed * self.rate_ppt()).div_euclid(PPT)
    }

    /// The first host instant whose fabric time is at least `ns`.
    fn instant(&self, ns: i128) -> Option<Instant> {
        let rate = self.rate_ppt();
        let elapsed = ((ns - self.anchor_ns) * PPT + rate - 1).div_euclid(rate);
        let mono = i128::from(self.anchor.as_nanos()) + elapsed;
        u64::try_from(mono.max(0)).ok().map(Instant::from_nanos)
    }
}

/// The bridge and its clock.
#[allow(
    clippy::struct_excessive_bools,
    reason = "the register bits of the bridge"
)]
struct Model {
    host: Arc<dyn Clock>,
    line: Line,
    initialized: bool,
    valid: bool,
    state: u32,
    rate_96k: bool,
    epoch: u32,
    timeline: u64,
    stage: [u32; 12],
    response: Option<u32>,
    snapshot: Option<[u32; 15]>,
    commands: u32,
    flushes: u32,
    pps_enable: bool,
    pps_width: u32,
    pps_count: u32,
    /// The last whole second that the PPS logic looked at.
    pps_second: Option<i128>,
    pps_edge_ns: i128,
    steps: u32,
    refused: u64,
}

impl Model {
    fn now_ns(&self) -> i128 {
        self.line.at(self.host.now())
    }

    fn reanchor(&mut self, ns: i128) {
        self.line.anchor = self.host.now();
        self.line.anchor_ns = ns;
    }

    fn status(&mut self) -> u32 {
        self.advance_pps();
        let mut status = self.state << regs::STATE_SHIFT;
        let mut set = |bit, on: bool| {
            if on {
                status |= bit;
            }
        };
        set(regs::RESPONSE_VALID, self.response.is_some());
        set(regs::SNAPSHOT_VALID, self.snapshot.is_some());
        set(regs::INITIALIZED, self.initialized);
        set(regs::TIME_VALID, self.initialized && self.valid);
        set(regs::MEDIA_VALID, self.initialized && self.valid);
        set(regs::RATE_96K, self.rate_96k);
        status
    }

    fn rate(&self) -> SampleRate {
        if self.rate_96k {
            SampleRate::Hz96000
        } else {
            SampleRate::Hz48000
        }
    }

    fn flush(&mut self) {
        self.timeline += 1;
        self.flushes += 1;
        self.snapshot = None;
        self.pps_second = None;
    }

    /// The command contract's validity rule for (state, `time_valid`).
    fn state_invalid(state: u32, valid: bool) -> bool {
        state > regs::STATE_OFF
            || (state == regs::STATE_OFF && valid)
            || ((2..=5).contains(&state) && !valid)
    }

    fn execute(&mut self) -> u32 {
        let words = self.stage;
        let in_master = self.state == 4 || self.state == 5;
        let word = |n: usize| u64::from(words[n]);
        let state = words[11] & 0x7;
        let valid = words[11] & regs::STAGE_VALID != 0;
        match words[0] {
            regs::OP_SEED => {
                let seconds = word(1) | (word(2) << 32);
                if in_master {
                    return 2;
                }
                if seconds >> 48 != 0 || words[3] >= 1_000_000_000 {
                    return 3;
                }
                if Self::state_invalid(state, valid) {
                    return 7;
                }
                self.reanchor(i128::from(seconds) * NS_PER_S + i128::from(words[3]));
                self.initialized = true;
                self.state = state;
                self.valid = valid;
                self.rate_96k = words[11] & regs::STAGE_RATE_96K != 0;
                self.epoch = words[10];
                self.flush();
                0
            }
            regs::OP_STEP => {
                if in_master {
                    return 2;
                }
                if !self.initialized {
                    return 4;
                }
                let bits = u128::from(word(4) | (word(5) << 32))
                    | (u128::from(word(6) | (word(7) << 32)) << 64);
                let delta = i128::from_ne_bytes(bits.to_ne_bytes());
                let next = self.now_ns() + delta;
                if !(0..PTP_END).contains(&next) {
                    return 3;
                }
                self.reanchor(next);
                self.steps += 1;
                self.flush();
                0
            }
            regs::OP_FREQUENCY => {
                let ppt = i64::from_ne_bytes((word(8) | (word(9) << 32)).to_ne_bytes());
                if ppt.abs() > 500_000_000 {
                    return 5;
                }
                let now = self.now_ns();
                self.reanchor(now);
                self.line.adjust_ppt = ppt;
                0
            }
            regs::OP_STATE => {
                if (words[11] & regs::STAGE_RATE_96K != 0) != self.rate_96k {
                    return 6;
                }
                if valid && !self.initialized {
                    return 4;
                }
                if Self::state_invalid(state, valid) {
                    return 7;
                }
                let flush = words[10] != self.epoch
                    || (state == regs::STATE_OFF && self.state != regs::STATE_OFF);
                self.state = state;
                self.valid = valid;
                self.epoch = words[10];
                if flush {
                    self.flush();
                }
                0
            }
            _ => 1,
        }
    }

    fn snapshot_words(&self) -> [u32; 15] {
        let ns = self.now_ns();
        let total = u128::try_from(ns.max(0)).unwrap_or(0);
        let seconds = total / 1_000_000_000;
        let media = total * u128::from(self.rate().hz()) / 1_000_000_000;
        let split = |value: u128| -> [u32; 2] {
            [
                u32::try_from(value & 0xffff_ffff).unwrap_or(0),
                u32::try_from((value >> 32) & 0xffff_ffff).unwrap_or(0),
            ]
        };
        let [s0, s1] = split(seconds);
        let [m0, m1] = split(media);
        let [t0, t1] = split(u128::from(self.timeline));
        let [f0, f1] = split(u128::from(u64::from_ne_bytes(
            self.line.adjust_ppt.to_ne_bytes(),
        )));
        let [n0, n1] = split(total);
        let n2 = u32::try_from((total >> 64) & 0xffff).unwrap_or(0);
        let valid = self.initialized && self.valid;
        let flags = self.state | (u32::from(valid) << 3) | (u32::from(valid) << 4);
        [
            s0,
            s1 & 0xffff,
            u32::try_from(total % 1_000_000_000).unwrap_or(0),
            0,
            m0,
            m1,
            t0,
            t1,
            self.epoch,
            flags,
            f0,
            f1,
            n0,
            n1,
            n2,
        ]
    }

    /// Counts the second boundaries passed while the PPS was on and time
    /// valid. The edge is one 125 MHz cycle after the second.
    fn advance_pps(&mut self) {
        if !(self.pps_enable && self.initialized && self.valid) {
            self.pps_second = None;
            return;
        }
        let second = self.now_ns().div_euclid(NS_PER_S);
        if let Some(last) = self.pps_second
            && second > last
        {
            let passed = u32::try_from(second - last).unwrap_or(u32::MAX);
            self.pps_count = self.pps_count.wrapping_add(passed);
            self.pps_edge_ns = second * NS_PER_S + INCREMENT_NS;
        }
        self.pps_second = Some(second);
    }

    fn read(&mut self, offset: u32) -> u32 {
        let stage = |offset: u32| ((offset - regs::STAGE) / 4) as usize;
        match offset {
            regs::ID => regs::ID_VALUE,
            regs::ABI => regs::ABI_MAJOR << 16,
            regs::CAPS => regs::CAP_COMMAND | regs::CAP_SNAPSHOT | regs::CAP_PPS,
            regs::REF_HZ => REFERENCE_HZ,
            regs::STATUS => self.status(),
            regs::RESPONSE => self.response.unwrap_or(0),
            regs::COMMANDS => self.commands,
            regs::FLUSHES => self.flushes,
            regs::PPS_CONTROL => u32::from(self.pps_enable),
            regs::PPS_WIDTH => self.pps_width,
            regs::PPS_COUNT => {
                self.advance_pps();
                self.pps_count
            }
            regs::PPS_SECONDS_LOW..=regs::PPS_FRACTION => {
                let edge = u128::try_from(self.pps_edge_ns).unwrap_or(0);
                let seconds = edge / 1_000_000_000;
                let value = match offset {
                    regs::PPS_SECONDS_LOW => seconds & 0xffff_ffff,
                    regs::PPS_SECONDS_HIGH => seconds >> 32,
                    regs::PPS_NANOSECONDS => edge % 1_000_000_000,
                    _ => 0,
                };
                u32::try_from(value).unwrap_or(0)
            }
            0x080..=0x0ac if offset.is_multiple_of(4) => self.stage[stage(offset)],
            0x100..=0x138 if offset.is_multiple_of(4) => {
                if let Some(words) = self.snapshot {
                    words[((offset - regs::SNAPSHOT) / 4) as usize]
                } else {
                    self.refused += 1;
                    0
                }
            }
            _ => {
                self.refused += 1;
                0
            }
        }
    }

    fn write(&mut self, offset: u32, value: u32) {
        let accepted = match offset {
            0x080..=0x0ac if offset.is_multiple_of(4) => {
                self.stage[((offset - regs::STAGE) / 4) as usize] = value;
                true
            }
            regs::ACTION => match value {
                regs::ACTION_ISSUE
                    if self.response.is_none()
                        && self.stage[0] <= 3
                        && self.stage[11] >> 5 == 0 =>
                {
                    let error = self.execute();
                    self.response = Some(error);
                    self.commands += 1;
                    true
                }
                regs::ACTION_POP_RESPONSE if self.response.is_some() => {
                    self.response = None;
                    true
                }
                regs::ACTION_SNAPSHOT if self.snapshot.is_none() => {
                    self.snapshot = Some(self.snapshot_words());
                    true
                }
                regs::ACTION_POP_SNAPSHOT if self.snapshot.is_some() => {
                    self.snapshot = None;
                    true
                }
                _ => false,
            },
            regs::PPS_CONTROL if value >> 1 == 0 => {
                self.advance_pps();
                self.pps_enable = value == 1;
                true
            }
            regs::PPS_WIDTH if (1..=999_999_999).contains(&value) => {
                self.pps_width = value;
                true
            }
            _ => false,
        };
        if !accepted {
            self.refused += 1;
        }
    }
}

/// The bridge model, shared between the driver (as [`crate::mac::registers::Registers`])
/// and the models that read fabric time: the MAC timestamp model and the PL
/// media engine model.
#[derive(Clone)]
pub struct SharedBridge(Arc<Mutex<Model>>);

impl std::fmt::Debug for SharedBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedBridge").finish_non_exhaustive()
    }
}

impl SharedBridge {
    /// A bridge after reset: not initialized, state off, rate 48 kHz. The
    /// PL oscillator is `oscillator_ppb` off the host clock `host`.
    pub fn new(host: Arc<dyn Clock>, oscillator_ppb: i64) -> Self {
        let anchor = host.now();
        Self(Arc::new(Mutex::new(Model {
            host,
            line: Line {
                anchor,
                anchor_ns: 0,
                oscillator_ppb,
                adjust_ppt: 0,
            },
            initialized: false,
            valid: false,
            state: regs::STATE_OFF,
            rate_96k: false,
            epoch: 0,
            timeline: 0,
            stage: [0; 12],
            response: None,
            snapshot: None,
            commands: 0,
            flushes: 0,
            pps_enable: false,
            pps_width: 100_000_000,
            pps_count: 0,
            pps_second: None,
            pps_edge_ns: 0,
            steps: 0,
            refused: 0,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Model> {
        // A panic while locked is a test failure already.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Fabric time in ns at host time `mono`, `None` before the first seed.
    pub fn ns_at(&self, mono: Instant) -> Option<i128> {
        let model = self.lock();
        model.initialized.then(|| model.line.at(mono))
    }

    /// The first host instant at which fabric time reaches `ns`.
    pub fn instant_at(&self, ns: i128) -> Option<Instant> {
        let model = self.lock();
        if model.initialized {
            model.line.instant(ns)
        } else {
            None
        }
    }

    /// Fabric time now.
    pub fn now_ns(&self) -> Option<i128> {
        let now = self.lock().host.now();
        self.ns_at(now)
    }

    /// The timeline.
    pub fn timeline(&self) -> u64 {
        self.lock().timeline
    }

    /// System time valid.
    pub fn time_valid(&self) -> bool {
        let model = self.lock();
        model.initialized && model.valid
    }

    /// The media rate of the last seed.
    pub fn rate(&self) -> SampleRate {
        self.lock().rate()
    }

    /// Successful steps.
    pub fn steps(&self) -> u32 {
        self.lock().steps
    }

    /// Accesses that the RTL would refuse with SLVERR.
    pub fn refused(&self) -> u64 {
        self.lock().refused
    }
}

impl crate::mac::registers::Registers for SharedBridge {
    fn read(&mut self, offset: u32) -> u32 {
        self.lock().read(offset)
    }

    fn write(&mut self, offset: u32, value: u32) {
        self.lock().write(offset, value);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use tunnel_ptp::FrequencyAdjust;
    use tunnel_types::{ClockState, PtpTimestamp};

    use super::*;
    use crate::mac::registers::Registers;
    use crate::ptp::fabric::{BridgeClock, BridgeError, regs};
    use crate::ptp::hardware::{FabricAction, FabricClock, FabricClockError};

    /// A host clock that the test moves.
    #[derive(Default)]
    struct Manual(AtomicU64);

    impl Manual {
        fn advance(&self, by: Duration) {
            self.0
                .fetch_add(u64::try_from(by.as_nanos()).unwrap(), Ordering::Relaxed);
        }
    }

    impl Clock for Manual {
        fn now(&self) -> Instant {
            Instant::from_nanos(self.0.load(Ordering::Relaxed))
        }
        fn utc(&self) -> Duration {
            Duration::ZERO
        }
    }

    fn rig(oscillator_ppb: i64) -> (Arc<Manual>, SharedBridge, BridgeClock<SharedBridge>) {
        let host = Arc::new(Manual::default());
        let bridge = SharedBridge::new(host.clone(), oscillator_ppb);
        let clock = BridgeClock::open(bridge.clone(), SampleRate::Hz96000).unwrap();
        (host, bridge, clock)
    }

    fn ns(time: PtpTimestamp) -> i128 {
        i128::try_from(time.as_nanos()).unwrap()
    }

    /// The driver's command sequence against the bridge's register rules:
    /// SEED keeps the state and sets the rate, STEP and SEED start a new
    /// timeline, FREQUENCY steers the rate, and STATE gives validity. No
    /// access is one that the RTL refuses.
    #[test]
    fn commands_follow_the_contract() {
        let (host, bridge, mut clock) = rig(0);
        assert_eq!(clock.reference_hz(), REFERENCE_HZ);
        assert_eq!(clock.now(), None);
        let seed = PtpTimestamp::new(1_790_000_000, 999_000_000).unwrap();
        assert_eq!(clock.apply(FabricAction::Seed(seed)), Ok(1));
        assert_eq!(bridge.rate(), SampleRate::Hz96000);
        assert!(!bridge.time_valid());
        host.advance(Duration::from_millis(2));
        assert_eq!(ns(clock.now().unwrap()), ns(seed) + 2_000_000);

        assert_eq!(clock.apply(FabricAction::Step(-1_500)), Ok(2));
        assert_eq!(ns(clock.now().unwrap()), ns(seed) + 2_000_000 - 1_500);

        // +100 ppm: 1 s of host time is 1.0001 s of fabric time.
        clock
            .apply(FabricAction::Frequency(FrequencyAdjust(100_000_000)))
            .unwrap();
        let before = ns(clock.now().unwrap());
        host.advance(Duration::from_secs(1));
        assert_eq!(ns(clock.now().unwrap()) - before, 1_000_100_000);

        // A machine can enter holdover before it ever locked.
        assert_eq!(clock.set_state(ClockState::Holdover, false), Ok(2));
        assert_eq!(clock.snapshot().unwrap().state, 1);
        assert_eq!(clock.set_state(ClockState::Locked, true), Ok(2));
        assert!(bridge.time_valid());
        let snapshot = clock.snapshot().unwrap();
        assert_eq!(
            (snapshot.state, snapshot.time_valid, snapshot.timeline),
            (2, true, 2)
        );
        assert_eq!(snapshot.frequency_ppt, 100_000_000);
        assert_eq!(bridge.refused(), 0);
    }

    /// Refusals come back as the response code and change nothing: no seed
    /// or step as master, no valid state before a seed, no frequency
    /// beyond 500 ppm.
    #[test]
    fn refusals_carry_the_response_code() {
        let (_, bridge, mut clock) = rig(0);
        assert_eq!(
            clock.set_state(ClockState::Locked, true),
            Err(FabricClockError::Refused(4))
        );
        assert_eq!(
            clock.apply(FabricAction::Step(5)),
            Err(FabricClockError::Refused(4))
        );
        clock
            .apply(FabricAction::Seed(PtpTimestamp::new(10, 0).unwrap()))
            .unwrap();
        assert_eq!(
            clock.apply(FabricAction::Frequency(FrequencyAdjust(500_000_001))),
            Err(FabricClockError::Refused(5))
        );
        assert_eq!(
            clock.set_state(ClockState::Master, false),
            Err(FabricClockError::Refused(7))
        );
        clock.set_state(ClockState::Master, true).unwrap();
        let before = bridge.timeline();
        assert_eq!(
            clock.apply(FabricAction::Seed(PtpTimestamp::new(20, 0).unwrap())),
            Err(FabricClockError::Refused(2))
        );
        assert_eq!(
            clock.apply(FabricAction::Step(1)),
            Err(FabricClockError::Refused(2))
        );
        assert_eq!(bridge.timeline(), before);
        assert_eq!(bridge.refused(), 0);
    }

    /// The PPS registers: a width outside the range is refused before any
    /// write, and an edge is reported at each second while time is valid.
    #[test]
    fn pps_reports_each_second() {
        let (host, bridge, mut clock) = rig(0);
        assert_eq!(clock.set_pps(true, 0), Err(BridgeError::PpsWidth(0)));
        assert_eq!(
            clock.set_pps(true, 1_000_000_000),
            Err(BridgeError::PpsWidth(1_000_000_000))
        );
        clock
            .apply(FabricAction::Seed(
                PtpTimestamp::new(100, 900_000_000).unwrap(),
            ))
            .unwrap();
        clock.set_state(ClockState::Locked, true).unwrap();
        clock.set_pps(true, 10_000_000).unwrap();
        assert_eq!(clock.pps_edge(), Ok(None));
        host.advance(Duration::from_millis(600));
        let edge = clock.pps_edge().unwrap().unwrap();
        assert_eq!(
            (edge.count, edge.time),
            (1, PtpTimestamp::new(101, 8).unwrap())
        );
        host.advance(Duration::from_secs(2));
        let edge = clock.pps_edge().unwrap().unwrap();
        assert_eq!(
            (edge.count, edge.time),
            (3, PtpTimestamp::new(103, 8).unwrap())
        );
        assert_eq!(
            Registers::read(&mut bridge.clone(), regs::PPS_WIDTH),
            10_000_000
        );
        assert_eq!(bridge.refused(), 0);
    }

    /// A different aperture is refused before any write.
    #[test]
    fn identity_is_checked() {
        struct Other;
        impl crate::mac::registers::Registers for Other {
            fn read(&mut self, _: u32) -> u32 {
                0x544d_4143
            }
            fn write(&mut self, _: u32, _: u32) {
                panic!("a write before the identity check");
            }
        }
        assert!(matches!(
            BridgeClock::open(Other, SampleRate::Hz96000),
            Err(BridgeError::Identity { .. })
        ));
    }
}
