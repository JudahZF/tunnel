//! The software PTP clock.
//!
//! The host library keeps PTP time as its own mapping from the host's
//! monotonic clock, and never sets or slews the OS clock ([PROF-34]). The
//! PTP driver owns the one [`PtpClockWriter`] and applies the clock actions
//! of the clock state machine to it. Every other thread reads the mapping
//! through a [`PtpClock`]: it never waits for the writer, so the network
//! thread may read it in every cycle ([PROF-36]).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering, fence};

use tunnel_ptp::FrequencyAdjust;
use tunnel_types::{Instant, MediaTime, PtpTimestamp, SampleRate};

/// Parts per trillion in one.
const PPT: i128 = 1_000_000_000_000;

/// Uses a floating-point seed, then accepts only an exact Euclidean quotient.
/// Failed range or remainder checks leave the full-width calculation to the caller.
#[inline]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "The bounded approximate seed is verified by an exact integer remainder before use"
)]
fn floor_div_bounded(numerator: i128, denominator: i64) -> Option<i128> {
    const SEED_BOUND: f64 = 1_125_899_906_842_624.0; // 2^50
    if denominator <= 0 {
        return None;
    }
    let seed = (numerator as f64) / (denominator as f64);
    if !(-SEED_BOUND..=SEED_BOUND).contains(&seed) {
        return None;
    }
    let mut quotient = seed as i64;
    let denominator = i128::from(denominator);
    let mut remainder = numerator.checked_sub(i128::from(quotient) * denominator)?;
    // The cast truncates toward zero. Negative seeds can need two corrections.
    for _ in 0..2 {
        if remainder < 0 {
            quotient -= 1;
            remainder += denominator;
        } else if remainder >= denominator {
            quotient += 1;
            remainder -= denominator;
        }
    }
    (0 <= remainder && remainder < denominator).then_some(i128::from(quotient))
}

/// One linear map from the host's monotonic clock to PTP time.
///
/// PTP time at `m` is `ptp_nanos + (m − mono) × (1 + rate_ppt / 10^12)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ClockMapping {
    /// The monotonic reference point.
    pub mono: Instant,
    /// The PTP time at `mono`, in nanoseconds since the PTP epoch.
    pub ptp_nanos: u64,
    /// The frequency correction of the local PTP clock against the
    /// monotonic clock, in parts per trillion; positive is faster
    /// (`tunnel_ptp::FrequencyAdjust`).
    pub rate_ppt: i64,
    /// `time_valid` of the clock state machine: the clock carries system
    /// time. Media runs only while it is true ([TIME-37]).
    pub valid: bool,
    /// The number of steps of the timescale so far (`ClockAction::Step` and
    /// `SetFromRealTimeClock`). A reader that sees it change discards its
    /// buffered media and restarts its TX flows ([TIME-36]).
    pub steps: u32,
}

impl ClockMapping {
    /// The local PTP time in nanoseconds at monotonic time `mono`, or
    /// `None` before the PTP epoch.
    fn nanos_at(&self, mono: Instant) -> Option<i128> {
        let elapsed = i128::from(mono.as_nanos()) - i128::from(self.mono.as_nanos());
        let correction = i64::try_from(elapsed)
            .ok()
            .and_then(|elapsed| {
                floor_div_bounded(
                    i128::from(elapsed) * i128::from(self.rate_ppt),
                    1_000_000_000_000,
                )
            })
            .unwrap_or_else(|| (elapsed * i128::from(self.rate_ppt)).div_euclid(PPT));
        let scaled = elapsed + correction;
        let nanos = i128::from(self.ptp_nanos) + scaled;
        (nanos >= 0).then_some(nanos)
    }

    /// The local PTP time at monotonic time `mono`. It is defined also
    /// while the clock is not valid: the clock state machine needs local
    /// timestamps to acquire. `None` outside the PTP time range.
    pub fn ptp(&self, mono: Instant) -> Option<PtpTimestamp> {
        let nanos = self.nanos_at(mono)?;
        PtpTimestamp::from_nanos(u128::try_from(nanos).ok()?).ok()
    }

    /// The earliest monotonic time at which the local PTP time is `ptp` or
    /// later: when to wake up for a PTP time. [`Instant::ZERO`] when that
    /// time has passed before the monotonic origin. `None` when it is
    /// beyond the monotonic range.
    pub fn mono(&self, ptp: PtpTimestamp) -> Option<Instant> {
        let target = i128::try_from(ptp.as_nanos()).ok()?;
        let distance = target - i128::from(self.ptp_nanos);
        let factor = PPT + i128::from(self.rate_ppt);
        // Round up to the first elapsed nanosecond at the target.
        let elapsed = if factor > 0 {
            // ceil(distance * PPT / factor) is exactly
            // distance - floor(distance * rate_ppt / factor). Nearby targets
            // fit in i64; preserve the full-range calculation if the bounded
            // exact correction cannot be used.
            i64::try_from(distance)
                .ok()
                .zip(i64::try_from(factor).ok())
                .and_then(|(distance, factor)| {
                    floor_div_bounded(i128::from(distance) * i128::from(self.rate_ppt), factor)
                        .map(|correction| i128::from(distance) - correction)
                })
                .unwrap_or_else(|| (distance * PPT + factor - 1).div_euclid(factor))
        } else {
            (distance * PPT + factor - 1).div_euclid(factor)
        };
        let mut mono = i128::from(self.mono.as_nanos()) + elapsed;
        if factor > 0 {
            // The forward map is ptp_nanos + floor(elapsed * factor / PPT).
            // Its first elapsed time at an integer target is this exact ceiling.
            return u64::try_from(mono)
                .ok()
                .map(Instant::from_nanos)
                .or_else(|| (mono < 0).then_some(Instant::ZERO));
        }
        while let Ok(nanos) = u64::try_from(mono) {
            let at = Instant::from_nanos(nanos);
            if self.nanos_at(at).is_some_and(|nanos| nanos >= target) {
                return Some(at);
            }
            mono += 1;
        }
        (mono < 0).then_some(Instant::ZERO)
    }

    /// The media time at monotonic time `mono` ([TIME-02]), or `None`
    /// outside the range.
    pub fn media(&self, mono: Instant, rate: SampleRate) -> Option<MediaTime> {
        self.ptp(mono)?.to_media_time(rate).ok()
    }

    /// The earliest monotonic time at which the media time is `media` or
    /// later: when to wake up for a cycle start or a commit time T.
    pub fn mono_at(&self, media: MediaTime, rate: SampleRate) -> Option<Instant> {
        self.mono(media.instant(rate).ok()?)
    }
}

/// One copy of the mapping: a seqlock over atomics.
#[derive(Debug, Default)]
struct Slot {
    /// Odd while the writer changes the fields.
    sequence: AtomicU64,
    mono: AtomicU64,
    ptp_nanos: AtomicU64,
    rate_ppt: AtomicI64,
    /// `steps << 1 | valid`.
    state: AtomicU64,
}

impl Slot {
    /// The mapping in the slot, or `None` while the writer changes it.
    fn read(&self) -> Option<ClockMapping> {
        let before = self.sequence.load(Ordering::Acquire);
        let mono = self.mono.load(Ordering::Relaxed);
        let ptp_nanos = self.ptp_nanos.load(Ordering::Relaxed);
        let rate_ppt = self.rate_ppt.load(Ordering::Relaxed);
        let state = self.state.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let after = self.sequence.load(Ordering::Relaxed);
        (before & 1 == 0 && after == before).then(|| ClockMapping {
            mono: Instant::from_nanos(mono),
            ptp_nanos,
            rate_ppt,
            valid: state & 1 == 1,
            steps: u32::try_from(state >> 1).unwrap_or(u32::MAX),
        })
    }

    fn write(&self, mapping: ClockMapping) {
        let sequence = self.sequence.load(Ordering::Relaxed);
        self.sequence
            .store(sequence.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.mono.store(mapping.mono.as_nanos(), Ordering::Relaxed);
        self.ptp_nanos.store(mapping.ptp_nanos, Ordering::Relaxed);
        self.rate_ppt.store(mapping.rate_ppt, Ordering::Relaxed);
        self.state.store(
            u64::from(mapping.steps) << 1 | u64::from(mapping.valid),
            Ordering::Relaxed,
        );
        self.sequence
            .store(sequence.wrapping_add(2), Ordering::Release);
    }
}

/// The published mapping: two slots, and the index of the current one.
///
/// The writer fills the other slot, then makes it current. So the current
/// slot changes only after a whole write, and a reader never waits for a
/// writer that was preempted in the middle of one ([PROF-36]). It reads
/// again only when the writer finished a publish and started the next
/// one in the slot that the reader was reading.
#[derive(Debug, Default)]
struct Shared {
    slots: [Slot; 2],
    current: AtomicUsize,
}

/// A reader of the software PTP clock. Clone it for each thread.
///
/// [`PtpClock::mapping`] is wait-free in practice and never allocates, so
/// the network thread can read it in every cycle.
#[derive(Clone, Debug)]
pub struct PtpClock {
    shared: Arc<Shared>,
}

impl PtpClock {
    /// The current mapping.
    pub fn mapping(&self) -> ClockMapping {
        loop {
            let current = self.shared.current.load(Ordering::Acquire);
            if let Some(mapping) = self.shared.slots[current].read() {
                return mapping;
            }
            std::hint::spin_loop();
        }
    }
}

/// The writer of the software PTP clock. The PTP driver owns the only one
/// and maps each `tunnel_ptp::ClockAction` to one of its methods.
#[derive(Debug)]
pub struct PtpClockWriter {
    shared: Arc<Shared>,
    current: ClockMapping,
}

impl PtpClockWriter {
    /// A clock that is not valid, with PTP time 0 at monotonic time 0 and
    /// no frequency correction.
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            current: ClockMapping::default(),
        }
    }

    /// A reader of this clock.
    pub fn reader(&self) -> PtpClock {
        PtpClock {
            shared: Arc::clone(&self.shared),
        }
    }

    /// The current mapping.
    pub const fn mapping(&self) -> ClockMapping {
        self.current
    }

    /// `ClockAction::Step`: adds `delta_ns` to the local PTP clock at `now`
    /// and counts a step ([TIME-34], [TIME-36]).
    pub fn step(&mut self, now: Instant, delta_ns: i128) {
        let at = self.current.nanos_at(now).unwrap_or(0);
        self.rebase(now, at.saturating_add(delta_ns));
        self.current.steps = self.current.steps.wrapping_add(1);
        self.publish();
    }

    /// `ClockAction::Frequency`: from `now`, the local PTP clock runs at the
    /// rate of `adjust` against the monotonic clock. PTP time does not jump.
    pub fn set_frequency(&mut self, now: Instant, adjust: FrequencyAdjust) {
        let at = self.current.nanos_at(now).unwrap_or(0);
        self.rebase(now, at);
        self.current.rate_ppt = adjust.0;
        self.publish();
    }

    /// `ClockAction::SetFromRealTimeClock`: the local PTP clock reads `ptp`
    /// at `now`. Counts a step.
    pub fn set_time(&mut self, now: Instant, ptp: PtpTimestamp) {
        self.rebase(now, i128::try_from(ptp.as_nanos()).unwrap_or(i128::MAX));
        self.current.steps = self.current.steps.wrapping_add(1);
        self.publish();
    }

    /// Sets `time_valid` (02 section 7.2): true when the clock state machine
    /// reports it, false at release.
    pub fn set_valid(&mut self, valid: bool) {
        if self.current.valid != valid {
            self.current.valid = valid;
            self.publish();
        }
    }

    fn rebase(&mut self, now: Instant, nanos: i128) {
        self.current.mono = now;
        self.current.ptp_nanos = u64::try_from(nanos.max(0)).unwrap_or(u64::MAX);
    }

    /// Writes the mapping into the slot that readers do not use, then
    /// makes it current.
    fn publish(&self) {
        let next = 1 - self.shared.current.load(Ordering::Relaxed);
        self.shared.slots[next].write(self.current);
        self.shared.current.store(next, Ordering::Release);
    }
}

impl Default for PtpClockWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    fn at(nanos: u64) -> Instant {
        Instant::from_nanos(nanos)
    }

    /// A frequency change keeps PTP time continuous, and `mono` inverts
    /// `ptp` to the nanosecond, so a driver that sleeps until `mono(t)`
    /// wakes at PTP time t or just after it.
    #[test]
    fn frequency_rebase_and_inverse() {
        let mut writer = PtpClockWriter::new();
        writer.set_time(at(SECOND), PtpTimestamp::new(1_790_000_000, 0).unwrap());
        writer.set_frequency(at(2 * SECOND), FrequencyAdjust(200_000_000)); // +200 ppm
        let mapping = writer.reader().mapping();
        assert_eq!(
            mapping.ptp(at(2 * SECOND)),
            PtpTimestamp::new(1_790_000_001, 0).ok()
        );
        assert_eq!(
            mapping.ptp(at(3 * SECOND)),
            PtpTimestamp::new(1_790_000_002, 200_000).ok()
        );
        for target in [7_u32, 999_999_999] {
            let ptp = PtpTimestamp::new(1_790_000_005, target).unwrap();
            let mono = mapping.mono(ptp).unwrap();
            assert!(mapping.ptp(mono).unwrap() >= ptp);
            let before = Instant::from_nanos(mono.as_nanos() - 1);
            assert!(mapping.ptp(before).unwrap() < ptp);
        }
        assert_eq!(mapping.steps, 1);
        assert!(!mapping.valid);
    }

    /// [TIME-36]: a step moves PTP time and counts, so readers can see it.
    #[test]
    fn step_counts() {
        let mut writer = PtpClockWriter::new();
        writer.set_time(at(0), PtpTimestamp::new(100, 0).unwrap());
        writer.step(at(SECOND), -500_000_000);
        writer.set_valid(true);
        let mapping = writer.reader().mapping();
        assert_eq!(mapping.steps, 2);
        assert!(mapping.valid);
        assert_eq!(
            mapping.ptp(at(SECOND)),
            PtpTimestamp::new(100, 500_000_000).ok()
        );
        assert_eq!(
            mapping.media(at(SECOND), SampleRate::Hz48000),
            Some(MediaTime(100 * 48_000 + 24_000))
        );
    }

    /// A reader never gets a torn mapping while the writer publishes from
    /// another thread.
    #[test]
    fn readers_see_whole_mappings() {
        let mut writer = PtpClockWriter::new();
        let reader = writer.reader();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let check = std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let mapping = reader.mapping();
                let n = mapping.mono.as_nanos();
                assert_eq!(mapping.ptp_nanos, n * 3);
                assert_eq!(mapping.rate_ppt, i64::try_from(n).unwrap());
            }
        });
        for n in 1..20_000_u64 {
            writer.current = ClockMapping {
                mono: at(n),
                ptp_nanos: n * 3,
                rate_ppt: i64::try_from(n).unwrap(),
                valid: true,
                steps: 0,
            };
            writer.publish();
        }
        done.store(true, Ordering::Relaxed);
        check.join().unwrap();
    }

    /// [PROF-36]: a writer stopped in the middle of a write does not hold
    /// up readers: they read the slot that it does not write.
    #[test]
    fn a_stopped_writer_does_not_block_readers() {
        let mut writer = PtpClockWriter::new();
        writer.set_time(at(0), PtpTimestamp::new(100, 0).unwrap());
        let next = 1 - writer.shared.current.load(Ordering::Relaxed);
        // A write to the other slot starts and never ends.
        writer.shared.slots[next]
            .sequence
            .fetch_add(1, Ordering::Relaxed);
        assert_eq!(writer.reader().mapping(), writer.mapping());
    }

    /// The float-seeded quotient is either `None` or the exact floor, at the
    /// seed bound, at both signs and at the clock's own denominators.
    #[test]
    fn bounded_floor_division_is_exact_or_declines() {
        let bound = 1_i128 << 50;
        for denominator in [
            1_i64,
            3,
            999_999_999_999,
            1_000_000_000_000,
            1_000_500_000_000,
        ] {
            let d = i128::from(denominator);
            for quotient in [
                0,
                1,
                -1,
                12_345,
                -12_345,
                bound - 1,
                -(bound - 1),
                bound,
                -bound,
            ] {
                for offset in [-1, 0, 1, d - 1, d, -d] {
                    let numerator = quotient * d + offset;
                    if let Some(floor) = floor_div_bounded(numerator, denominator) {
                        assert_eq!(floor, numerator.div_euclid(d), "{numerator}/{denominator}");
                    }
                }
            }
            assert_eq!(floor_div_bounded((bound + 1) * d, denominator), None);
        }
        assert_eq!(floor_div_bounded(1, 0), None);
        assert_eq!(floor_div_bounded(1, -1), None);
    }
}
