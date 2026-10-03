//! The follower servo: the offset filter (`offset_f`, 02 section 7.2), the
//! path delay filter, and a PI controller of the clock frequency.
//!
//! All values are integers. Times and offsets are nanoseconds. Frequencies
//! are parts per trillion (ppt, 10^-12). Phases are ppt × ns, so that the
//! phase that a frequency adds over an interval is exact.
//!
//! Model: the offset θ = local time − master time changes at the rate
//! ε + u, where ε is the unknown oscillator error and u is the frequency
//! adjustment that the servo applies. The integral term I converges to −ε.

use alloc::collections::VecDeque;

use tunnel_types::constants::SYNC_INTERVAL;

use crate::timing::OFFSET_WINDOW;

/// Parts per trillion in one unit.
pub(crate) const PPT: i128 = 1_000_000_000_000;

/// Proportional gain: the part of the offset that one Sync interval
/// removes.
const KP: (i128, i128) = (1, 4);

/// Integral gain, as a part of the offset per Sync interval squared. With
/// KP = 1/4 it is KP² / 4, so the loop is critically damped with a time
/// constant of 8 Sync intervals (1 s).
const KI: (i128, i128) = (1, 64);

/// A frequency adjustment of the local PTP clock, in parts per trillion
/// (10^-12). Positive makes the clock run faster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FrequencyAdjust(pub i64);

impl FrequencyAdjust {
    /// The nominal frequency.
    pub const ZERO: Self = Self(0);

    /// The largest adjustment that the servo asks for: ±500 ppm. This is
    /// more than the ±200 ppm range that [TIME-32] requires.
    pub const MAX: Self = Self(500_000_000);

    fn clamped(ppt: i128) -> Self {
        let max = i128::from(Self::MAX.0);
        // The clamp makes the value fit in i64.
        Self(i64::try_from(ppt.clamp(-max, max)).unwrap_or_default())
    }
}

/// One Sync in the offset filter window.
#[derive(Clone, Copy, Debug)]
struct Sample {
    /// t2: the local receive time.
    t2: i128,
    /// t2 − t1 − correction: the offset plus the master-to-follower delay.
    q: i128,
    /// The phase that the applied adjustment added up to t2, in ppt × ns.
    phase: i128,
}

/// The offset filter and the PI controller.
#[derive(Clone, Debug)]
pub(crate) struct Servo {
    window: VecDeque<Sample>,
    /// The integral term I: the frequency estimate, in ppt.
    integral: i128,
    /// The adjustment last given to the clock.
    applied: FrequencyAdjust,
    /// The phase that `applied` added up to `phase_at`.
    phase: i128,
    phase_at: Option<i128>,
    /// True after a clock step: estimate the frequency when the window is
    /// next full.
    estimate_pending: bool,
}

impl Default for Servo {
    fn default() -> Self {
        Self {
            window: VecDeque::with_capacity(OFFSET_WINDOW),
            integral: 0,
            applied: FrequencyAdjust::ZERO,
            phase: 0,
            phase_at: None,
            estimate_pending: true,
        }
    }
}

impl Servo {
    /// Returns whether the window holds [`OFFSET_WINDOW`] Syncs.
    pub(crate) fn is_full(&self) -> bool {
        self.window.len() >= OFFSET_WINDOW
    }

    /// Clears the window: the parent or its port changed, or the device
    /// entered holdover (02 section 7.2).
    pub(crate) fn clear_window(&mut self) {
        self.window.clear();
        self.phase = 0;
        self.phase_at = None;
    }

    /// Adds a Sync with local receive time `t2` and `q` = t2 − t1 −
    /// correction, both in nanoseconds.
    ///
    /// The first time the window is full after a step, this also sets the
    /// integral term to the drift of the window, so that `offset_f` of this
    /// Sync already uses it.
    pub(crate) fn push(&mut self, t2: i128, q: i128) {
        let elapsed = self.phase_at.map_or(0, |at| t2 - at);
        self.phase += i128::from(self.applied.0) * elapsed;
        self.phase_at = Some(t2);
        if self.window.len() >= OFFSET_WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(Sample {
            t2,
            q,
            phase: self.phase,
        });
        if self.estimate_pending && self.is_full() {
            self.estimate_frequency();
        }
    }

    /// Returns `offset_f`: local time minus parent time, in nanoseconds, at
    /// the last Sync. `path_delay` is the mean path delay.
    ///
    /// The filter takes the Sync with the smallest delay in the window, so
    /// one delayed Sync never moves it (02 section 7.2). Each older Sync is
    /// first moved to the time of the last one, by the phase that the
    /// servo applied since then plus the drift of the free-running clock.
    /// So the minimum does not lag behind a moving offset. The drift comes
    /// from the window itself, or from the integral term while the window
    /// is too short.
    pub(crate) fn offset(&self, path_delay: i128) -> Option<i128> {
        let last = self.window.back()?;
        let drift = self.drift().unwrap_or(-self.integral);
        self.window
            .iter()
            .map(|sample| {
                let moved = (last.phase - sample.phase) + drift * (last.t2 - sample.t2);
                sample.q + moved / PPT
            })
            .min()
            .map(|q| q - path_delay)
    }

    /// Slews toward `offset` (`offset_f`). Returns the new adjustment when it
    /// changed.
    ///
    /// Beyond the step threshold the proportional term uses ±threshold and
    /// the integral term holds, so a time jump that rows 9 and 11 will step
    /// does not wind up the frequency estimate.
    pub(crate) fn slew(&mut self, offset: i128, step_threshold: i128) -> Option<FrequencyAdjust> {
        let interval = i128::try_from(SYNC_INTERVAL.as_nanos()).unwrap_or(i128::MAX);
        if offset.abs() <= step_threshold {
            self.integral -= offset * PPT * KI.0 / (KI.1 * interval);
            self.integral = i128::from(FrequencyAdjust::clamped(self.integral).0);
        }
        let limited = offset.clamp(-step_threshold, step_threshold);
        let proportional = -limited * PPT * KP.0 / (KP.1 * interval);
        self.apply(FrequencyAdjust::clamped(self.integral + proportional))
    }

    /// Prepares a clock step: clears the window, asks for a new frequency
    /// estimate, and drops the proportional term, which the step makes
    /// stale. Returns the new adjustment when it changed.
    pub(crate) fn step(&mut self) -> Option<FrequencyAdjust> {
        self.clear_window();
        self.estimate_pending = true;
        self.hold()
    }

    /// Holds the frequency estimate with no phase correction: for holdover
    /// and for the claiming and master states ([TIME-35]). Returns the new
    /// adjustment when it changed.
    pub(crate) fn hold(&mut self) -> Option<FrequencyAdjust> {
        self.apply(FrequencyAdjust::clamped(self.integral))
    }

    /// Notes that the clock was set from another source: estimate the
    /// frequency again on the next full window.
    pub(crate) fn restart(&mut self) {
        self.clear_window();
        self.estimate_pending = true;
    }

    fn apply(&mut self, adjust: FrequencyAdjust) -> Option<FrequencyAdjust> {
        (adjust != self.applied).then(|| {
            self.applied = adjust;
            adjust
        })
    }

    /// Returns the rate at which the offset changes now, in ppt, while the
    /// follower is locked: the applied adjustment less the integral term,
    /// which then holds −ε. Under jitter the integral term is a much
    /// steadier estimate of ε than the drift of one window.
    pub(crate) fn offset_rate(&self) -> i128 {
        i128::from(self.applied.0) - self.integral
    }

    /// Sets the integral term to cancel the drift of the window.
    fn estimate_frequency(&mut self) {
        if let Some(drift) = self.drift() {
            self.integral = i128::from(FrequencyAdjust::clamped(-drift).0);
        }
        self.estimate_pending = false;
    }

    /// Returns ε, the drift of the free-running clock, in ppt, from a
    /// window of at least 4 Syncs.
    ///
    /// The drift is the slope between the smallest-delay Syncs of the two
    /// halves, after the phase that the servo applied is taken out. Each
    /// half drops a delayed Sync, and with a steady drift both halves pick
    /// the same end, so the slope is exact.
    fn drift(&self) -> Option<i128> {
        let free_running = |sample: &&Sample| sample.q * PPT - sample.phase;
        let half = self.window.len() / 2;
        if half < 2 {
            return None;
        }
        let first = self.window.range(..half).min_by_key(free_running)?;
        let second = self.window.range(half..).min_by_key(free_running)?;
        let elapsed = second.t2 - first.t2;
        // t1 comes from the network. The clamp keeps a wild timestamp from
        // overflowing the projection in `offset`; the servo cannot follow
        // more than FrequencyAdjust::MAX anyway.
        let max = i128::from(FrequencyAdjust::MAX.0);
        (elapsed > 0)
            .then(|| ((free_running(&second) - free_running(&first)) / elapsed).clamp(-max, max))
    }
}

/// Exchanges in the path delay window: see [`DelayFilter`].
const DELAY_WINDOW: usize = 32;

/// The mean path delay of one port: the smallest of the last
/// [`DELAY_WINDOW`] measurements, each the mean of one `Delay_Req`
/// exchange, (t2 − t1 + t4 − t3) / 2. The offset cancels in the mean, so a
/// clock step or a master time jump does not disturb the window, and one
/// delayed `Delay_Req` or `Delay_Resp` never moves the minimum.
///
/// The offset cancels only if it is the same at t2 and t3. While the
/// follower is locked and no time jump is in the servo window, the caller
/// moves t4 − t3 back to the time of t2 with [`Servo::offset_rate`] and
/// marks the measurement compensated. Only those enter the window: an error
/// on either side would stay in the minimum for the whole window. Until the
/// first one, the estimate is the median of the last [`OFFSET_WINDOW`]
/// measurements: steady through acquisition, though biased under jitter.
///
/// `offset_f` takes the smallest t2 − t1 of [`OFFSET_WINDOW`] Syncs (02
/// section 7.2), so the delay that it subtracts must sit as far above the
/// delay floor as that minimum, else jitter biases `offset_f`. With a
/// density f₀ of delays just above the floor, the smallest of 8 one-way
/// delays sits about 1 / (9 f₀) above it, and the smallest of M exchange
/// means about √(π / 2M) / (2 f₀). These match at M = 81π / 8 ≈ 32, for
/// any jitter that reaches near the floor. A median of 8 exchange means
/// sits near the middle of the jitter instead: with uniform jitter J in
/// both directions, `offset_f` read about 0.39 × J low, and the servo held
/// the clock that far ahead of the master.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DelayFilter {
    compensated: Ring<DELAY_WINDOW>,
    recent: Ring<OFFSET_WINDOW>,
}

impl DelayFilter {
    /// Adds one measurement. `compensated` is true when the change of the
    /// offset during the exchange was taken out.
    pub(crate) fn push(&mut self, delay: i128, compensated: bool) {
        self.recent.push(delay);
        if compensated {
            self.compensated.push(delay);
        }
    }

    /// Returns the mean path delay, or 0 before the first measurement.
    pub(crate) fn mean_path_delay(&self) -> i128 {
        if let Some(smallest) = self.compensated.values().iter().min() {
            return *smallest;
        }
        let mut sorted = self.recent.values;
        let values = &mut sorted[..self.recent.len];
        values.sort_unstable();
        match values.len() {
            0 => 0,
            len if len % 2 == 1 => values[len / 2],
            len => i128::midpoint(values[len / 2 - 1], values[len / 2]),
        }
    }
}

/// The last `N` values.
#[derive(Clone, Copy, Debug)]
struct Ring<const N: usize> {
    values: [i128; N],
    len: usize,
    next: usize,
}

impl<const N: usize> Default for Ring<N> {
    fn default() -> Self {
        Self {
            values: [0; N],
            len: 0,
            next: 0,
        }
    }
}

impl<const N: usize> Ring<N> {
    fn push(&mut self, value: i128) {
        self.values[self.next] = value;
        self.next = (self.next + 1) % N;
        self.len = (self.len + 1).min(N);
    }

    fn values(&self) -> &[i128] {
        &self.values[..self.len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i128 = 125_000_000;

    /// The delay filter keeps the smallest compensated measurement of its
    /// window: one delayed exchange does not move it, and an old minimum
    /// leaves after [`DELAY_WINDOW`] exchanges.
    #[test]
    fn delay_filter_is_a_window_minimum() {
        let mut filter = DelayFilter::default();
        assert_eq!(filter.mean_path_delay(), 0);
        // Before a compensated measurement: the median.
        filter.push(90, false);
        filter.push(50_000, false);
        filter.push(70, false);
        assert_eq!(filter.mean_path_delay(), 90);
        filter.push(100, true);
        filter.push(50_000, true);
        filter.push(80, false);
        filter.push(110, true);
        assert_eq!(filter.mean_path_delay(), 100);
        for _ in 0..DELAY_WINDOW {
            filter.push(120, true);
        }
        assert_eq!(filter.mean_path_delay(), 120);
    }

    /// The bias of the scale test: uniform jitter of 0 to 250 µs on every
    /// message in both directions, path delay 60 µs, offset 0. `offset_f`
    /// stays near 0; it does not read a fixed part of the jitter low.
    #[test]
    fn symmetric_jitter_does_not_bias_offset_f() {
        // A fixed pseudo-random sequence, uniform on 0 to 250 µs.
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut jitter = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            i128::from(x % 250_000)
        };
        let mut servo = Servo::default();
        let mut filter = DelayFilter::default();
        let mut sum = 0;
        let rounds = 400;
        for n in 0..rounds {
            let q = 60_000 + jitter();
            servo.push(n * T, q);
            filter.push(i128::midpoint(q, 60_000 + jitter()), true);
            if n >= 16 {
                sum += servo.offset(filter.mean_path_delay()).unwrap();
            }
        }
        let mean = sum / (rounds - 16);
        // A median of 8 exchange means gives about −97 000 ns here.
        assert!(mean.abs() < 10_000, "mean offset_f {mean} ns");
    }

    /// 02 section 7.2: one delayed Sync does not move `offset_f`.
    #[test]
    fn offset_filter_rejects_one_delayed_sync() {
        let mut servo = Servo::default();
        for n in 0..8 {
            let delayed = if n == 5 { 50_000 } else { 0 };
            servo.push(n * T, 1_000 + 300 + delayed);
        }
        assert_eq!(servo.offset(1_000), Some(300));
    }

    /// A clock that drifts at 200 ppm: the window estimate gives the
    /// integral term −200 ppm exactly, and a delayed Sync in each half does
    /// not change it.
    #[test]
    fn frequency_estimate_of_a_drifting_clock() {
        let drift_ppt: i128 = 200_000_000;
        let mut servo = Servo::default();
        for n in 0..8 {
            let delayed = if n == 1 || n == 6 { 30_000 } else { 0 };
            servo.push(n * T, 500 + n * T * drift_ppt / PPT + delayed);
        }
        assert!(servo.step().is_some());
        assert_eq!(servo.integral, -drift_ppt);
        assert!(!servo.is_full());
    }
}
