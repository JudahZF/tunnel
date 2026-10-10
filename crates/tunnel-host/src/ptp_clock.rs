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
use tunnel_types::{Instant, MediaTime, PtpTimestamp, Reciprocal, SampleRate};

/// Parts per trillion in one.
const PPT: i128 = 1_000_000_000_000;

/// 10^12 = 5^12 × 2^12.
const FIVE_12: i64 = 244_140_625;
const PER_FIVE_12: Reciprocal = Reciprocal::new(FIVE_12.unsigned_abs(), 61);

/// |rate| below 2^30 ppt (0.1 %, twice the servo's limit).
const RATE_BOUND: u64 = 1 << 30;
/// |elapsed| below 2^32 ns (4.3 s): the product with a rate stays below
/// 2^62. A follower's mapping moves with each servo update, so its reads
/// stay inside.
const NEAR: u64 = 1 << 32;
/// |elapsed| below 2^60 ns (36 years): a mapping that nothing rebases, on a
/// master, a claiming clock or in holdover (R2-4), keeps the 64-bit path.
const FAR: u64 = 1 << 60;

/// ⌊`n` / 5^12⌋ for |n| < 2^61 − 5^12, with no division: ⌊−x / d⌋ =
/// −⌊(x + d − 1) / d⌋.
fn floor_by_five_12(n: i64) -> i64 {
    let magnitude = n.unsigned_abs();
    if n >= 0 {
        PER_FIVE_12.quotient(magnitude).cast_signed()
    } else {
        -PER_FIVE_12
            .quotient(magnitude + FIVE_12.unsigned_abs() - 1)
            .cast_signed()
    }
}

/// ⌊`elapsed` × `rate_ppt` / 10^12⌋ in 64-bit integers with no division,
/// or `None` for |elapsed| ≥ [`FAR`] or |rate| ≥ [`RATE_BOUND`].
///
/// Near: ⌊p / 10^12⌋ = ⌊⌊p / 2^12⌋ / 5^12⌋, and the shift rounds toward
/// −∞. Far: with elapsed = h × 5^12 + l (0 ≤ l < 5^12) and h × rate =
/// 2^12 a + b (0 ≤ b < 2^12), elapsed × rate = 10^12 a + 5^12 b + l × rate.
/// |h| < 2^33, so h × rate stays below 2^63, and the last two terms below
/// 2^59.
fn ppt_of(elapsed: i64, rate_ppt: i64) -> Option<i64> {
    let magnitude = elapsed.unsigned_abs();
    if rate_ppt.unsigned_abs() >= RATE_BOUND || magnitude >= FAR {
        return None;
    }
    if magnitude < NEAR {
        return Some(floor_by_five_12((elapsed * rate_ppt) >> 12));
    }
    let high = floor_by_five_12(elapsed);
    let low = elapsed - high * FIVE_12;
    let scaled = high * rate_ppt;
    let rest = (scaled & 0xfff) * FIVE_12 + low * rate_ppt;
    Some((scaled >> 12) + floor_by_five_12(rest >> 12))
}

/// `value as f64` without the soft-float call that a 32-bit Arm target makes
/// for a 64-bit integer: two exact 32-bit conversions and one rounded add.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the two 32-bit halves of the value"
)]
fn to_f64(value: i64) -> f64 {
    f64::from((value >> 32) as i32) * 4_294_967_296.0 + f64::from(value as u32)
}

/// ⌊`distance` × `rate_ppt` / (10^12 + `rate_ppt`)⌋ in 64-bit integers, or
/// `None` for |distance| ≥ [`NEAR`] or |rate| ≥ [`RATE_BOUND`]. A float
/// seed is checked by the exact remainder: the quotient is below 2^23 and
/// the seed within one of it, so no product overflows and at most two
/// corrections are needed.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the seed is below 2^23; the remainder check makes the result exact"
)]
fn inverse_ppt_of(distance: i64, rate_ppt: i64) -> Option<i64> {
    if distance.unsigned_abs() >= NEAR || rate_ppt.unsigned_abs() >= RATE_BOUND {
        return None;
    }
    let numerator = distance * rate_ppt;
    let factor = 1_000_000_000_000 + rate_ppt;
    let mut quotient = i64::from((to_f64(numerator) / to_f64(factor)) as i32);
    let mut remainder = numerator - quotient * factor;
    for _ in 0..2 {
        if remainder < 0 {
            quotient -= 1;
            remainder += factor;
        } else if remainder >= factor {
            quotient += 1;
            remainder -= factor;
        }
    }
    (0..factor).contains(&remainder).then_some(quotient)
}

/// ⌈`distance` × 10^12 / (10^12 + `rate_ppt`)⌉ in 64-bit integers: the
/// first elapsed time e at which the forward map g(e) = e + [`ppt_of`]
/// reaches `distance`. Near distances take [`inverse_ppt_of`]. Far ones take
/// Newton steps e += distance − g(e) on the exact forward map: g's slope
/// differs from 1 by below 0.11 %, so each step leaves at most 0.11 % of
/// the error plus one, and six steps reach the answer from 2^60. g never
/// decreases, so the answer is checked as g(e) ≥ distance > g(e − 1).
/// `None` when a bound or that check fails.
fn elapsed_to(distance: i64, rate_ppt: i64) -> Option<i64> {
    if let Some(correction) = inverse_ppt_of(distance, rate_ppt) {
        return Some(distance - correction);
    }
    let forward = |elapsed: i64| Some(elapsed + ppt_of(elapsed, rate_ppt)?);
    let mut elapsed = distance;
    for _ in 0..8 {
        let step = distance - forward(elapsed)?;
        if step == 0 {
            break;
        }
        elapsed += step;
    }
    for _ in 0..3 {
        if forward(elapsed)? < distance {
            elapsed += 1;
        } else if forward(elapsed - 1)? >= distance {
            elapsed -= 1;
        } else {
            return Some(elapsed);
        }
    }
    None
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
            .and_then(|elapsed| ppt_of(elapsed, self.rate_ppt))
            .map_or_else(
                || (elapsed * i128::from(self.rate_ppt)).div_euclid(PPT),
                i128::from,
            );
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
            // Targets within 36 years take the 64-bit path; the
            // full-range calculation stays for the rest.
            i64::try_from(distance)
                .ok()
                .and_then(|distance| elapsed_to(distance, self.rate_ppt))
                .map_or_else(
                    || (distance * PPT + factor - 1).div_euclid(factor),
                    i128::from,
                )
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

    /// A xorshift64 sequence: reproducible test inputs.
    fn inputs(mut state: u64) -> impl Iterator<Item = u64> {
        std::iter::repeat_with(move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        })
    }

    /// The exact 128-bit ⌈`distance` × 10^12 / (10^12 + `rate`)⌉.
    fn wide_elapsed_to(distance: i64, rate: i64) -> i128 {
        let factor = PPT + i128::from(rate);
        (i128::from(distance) * PPT + factor - 1).div_euclid(factor)
    }

    /// Checks the three 64-bit functions against the 128-bit formulas.
    /// Returns which of `ppt_of` and `elapsed_to` took a 64-bit path.
    fn check(elapsed: i64, rate: i64) -> (bool, bool) {
        let product = i128::from(elapsed) * i128::from(rate);
        let rate_inside = rate.unsigned_abs() < RATE_BOUND;
        let forward = ppt_of(elapsed, rate);
        assert_eq!(
            forward.map(i128::from),
            (rate_inside && elapsed.unsigned_abs() < FAR).then(|| product.div_euclid(PPT)),
            "{elapsed} × {rate}"
        );
        assert_eq!(
            inverse_ppt_of(elapsed, rate).map(i128::from),
            (rate_inside && elapsed.unsigned_abs() < NEAR)
                .then(|| product.div_euclid(PPT + i128::from(rate))),
            "{elapsed} × {rate} inverse"
        );
        let inverse = elapsed_to(elapsed, rate);
        if let Some(inverse) = inverse {
            assert_eq!(
                i128::from(inverse),
                wide_elapsed_to(elapsed, rate),
                "{elapsed} at {rate}: elapsed"
            );
        } else {
            // Only beyond its bounds: the answer near 2^60 may cross FAR.
            assert!(
                !rate_inside || elapsed.unsigned_abs() >= FAR >> 1,
                "{elapsed} at {rate}"
            );
        }
        (forward.is_some(), inverse.is_some())
    }

    /// Elapsed times and rates at the edges of the 64-bit paths (both
    /// signs, one inside and one outside each bound) and at random over
    /// every magnitude up to 2^61, with the clock's own ±500 ppm range
    /// among them.
    fn pairs() -> impl Iterator<Item = (i64, i64)> {
        let edge = |bound: u64| {
            let bound = bound.cast_signed();
            [bound - 1, -(bound - 1), bound, -bound]
        };
        let elapsed = [0, 1, -1, FIVE_12 - 1, FIVE_12, -FIVE_12, -FIVE_12 - 1]
            .into_iter()
            .chain(edge(NEAR))
            .chain(edge(FAR));
        let grid = elapsed.flat_map(move |elapsed| {
            edge(RATE_BOUND)
                .into_iter()
                .chain([0, 1, -1, 500_000_000, -500_000_000, 123_456_789])
                .map(move |rate| (elapsed, rate))
        });
        let random = inputs(7).zip(inputs(13)).take(200_000).map(|(n, m)| {
            // Every magnitude from 2^22 to 2^61 elapsed, every rate inside.
            let elapsed = n.cast_signed() >> (2 + m % 40);
            let rate = (m << 17).cast_signed() >> 33;
            (elapsed, rate)
        });
        grid.chain(random)
    }

    /// The 64-bit corrections equal the exact 128-bit floor and ceiling
    /// divisions inside their bounds, and leave the rest to the wide path.
    #[test]
    fn ppt_corrections_equal_exact_floor_division() {
        let (mut near, mut far, mut inverse_far) = (0, 0, 0);
        for (elapsed, rate) in pairs() {
            let (forward, inverse) = check(elapsed, rate);
            let is_far = elapsed.unsigned_abs() >= NEAR;
            near += usize::from(forward && !is_far);
            far += usize::from(forward && is_far);
            inverse_far += usize::from(inverse && is_far);
        }
        assert!(near > 20_000, "{near} pairs took the near path");
        assert!(far > 100_000, "{far} pairs took the far path");
        assert!(
            inverse_far > 100_000,
            "{inverse_far} inverses took the far path"
        );
    }

    /// The far path at its internal edges: both ends of the low part l at
    /// 4,096 consecutive 5^12 steps, so h × rate takes every low 12 bits b
    /// for each odd rate, just past [`NEAR`] and just inside [`FAR`], with
    /// both signs.
    #[test]
    fn far_path_is_exact_at_every_split() {
        let first = NEAR.cast_signed() / FIVE_12 + 1;
        let last = FAR.cast_signed() / FIVE_12 - 1;
        let rates = [1, -1, 3, 500_000_001, (1 << 30) - 1, -((1 << 30) - 1)];
        for start in [first, last - 4_096] {
            for high in start..start + 4_096 {
                for low in [0, 1, FIVE_12 - 1] {
                    for sign in [1, -1] {
                        for rate in rates {
                            let elapsed = sign * (high * FIVE_12 + low);
                            assert!(check(elapsed, rate).0, "{elapsed} × {rate}");
                        }
                    }
                }
            }
        }
    }

    /// `ptp` and `mono` equal the 128-bit formulas (the full-range path
    /// alone) for random mappings and instants, near and far.
    #[test]
    fn mapping_conversions_equal_the_wide_formulas() {
        let wide_ptp = |mapping: &ClockMapping, mono: Instant| {
            let elapsed = i128::from(mono.as_nanos()) - i128::from(mapping.mono.as_nanos());
            let nanos = i128::from(mapping.ptp_nanos)
                + elapsed
                + (elapsed * i128::from(mapping.rate_ppt)).div_euclid(PPT);
            u128::try_from(nanos)
                .ok()
                .and_then(|nanos| PtpTimestamp::from_nanos(nanos).ok())
        };
        let wide_mono = |mapping: &ClockMapping, ptp: PtpTimestamp| {
            let distance = i128::try_from(ptp.as_nanos()).unwrap() - i128::from(mapping.ptp_nanos);
            let factor = PPT + i128::from(mapping.rate_ppt);
            let mono = i128::from(mapping.mono.as_nanos())
                + (distance * PPT + factor - 1).div_euclid(factor);
            u64::try_from(mono)
                .ok()
                .map(Instant::from_nanos)
                .or_else(|| (mono < 0).then_some(Instant::ZERO))
        };
        let mut values = inputs(11);
        for (offset, rate) in pairs().step_by(7) {
            let base = 1_790_000_000 * SECOND + (values.next().unwrap() >> 34);
            let mapping = ClockMapping {
                mono: at(SECOND + (values.next().unwrap() >> 36)),
                ptp_nanos: base,
                rate_ppt: rate,
                valid: true,
                steps: 0,
            };
            let mono = at(mapping.mono.as_nanos().saturating_add_signed(offset));
            assert_eq!(
                mapping.ptp(mono),
                wide_ptp(&mapping, mono),
                "{mapping:?} at {mono:?}"
            );
            let target =
                PtpTimestamp::from_nanos(u128::from(base.saturating_add_signed(offset))).unwrap();
            assert_eq!(
                mapping.mono(target),
                wide_mono(&mapping, target),
                "{mapping:?} to {target:?}"
            );
        }
    }

    /// R2-4: a master, claiming or holdover clock never rebases its
    /// mapping. Every second of 8 days after the last rebase (with a random
    /// sub-second part), `ptp` and `mono` still take the 64-bit paths and
    /// equal the 128-bit formulas, at the rate bounds and in between.
    #[test]
    fn a_free_running_mapping_keeps_the_64_bit_path_for_days() {
        let rates = [0, 37_000_000, -500_000_000, (1 << 30) - 1, -((1 << 30) - 1)];
        let mut jitter = inputs(5);
        for (second, &rate) in (0..8 * 86_400_i64).zip(rates.iter().cycle()) {
            let mapping = ClockMapping {
                mono: at(3 * SECOND),
                ptp_nanos: 1_790_000_000 * SECOND,
                rate_ppt: rate,
                valid: true,
                steps: 0,
            };
            let elapsed = second * 1_000_000_000 + (jitter.next().unwrap() % SECOND).cast_signed();
            assert!(check(elapsed, rate) == (true, true), "{elapsed} at {rate}");
            let mono = at(mapping.mono.as_nanos() + elapsed.unsigned_abs());
            let nanos = i128::from(mapping.ptp_nanos)
                + i128::from(elapsed)
                + (i128::from(elapsed) * i128::from(rate)).div_euclid(PPT);
            let ptp = PtpTimestamp::from_nanos(u128::try_from(nanos).unwrap()).unwrap();
            assert_eq!(mapping.ptp(mono), Some(ptp), "{elapsed} at {rate}");
            // The forward map's first instant at its own value.
            let first = i128::from(mapping.mono.as_nanos())
                + wide_elapsed_to(
                    i64::try_from(nanos).unwrap() - mapping.ptp_nanos.cast_signed(),
                    rate,
                );
            assert_eq!(
                mapping.mono(ptp).map(|at| i128::from(at.as_nanos())),
                Some(first),
                "{elapsed} at {rate}: mono"
            );
        }
    }
}
