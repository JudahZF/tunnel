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
//!
//! In both latency classes `offset_f` is the smallest-delay ("lucky") Sync
//! of the last [`OFFSET_SPAN`]; only that sample sets the offset. The path
//! delay is the smallest of [`DELAY_WINDOW`] exchanges, which sits as far
//! above the delay floor (02 section 7.2).
//!
//! Host-class (software) receive timestamps are late by a one-sided,
//! random delay: NAPI deferral holds a received Sync until the next poll,
//! up to ~350 µs with a 200 µs `gro_flush_timeout`. For that class more
//! choices keep the noise out of the clock rate ([`Tuning::HOST`]):
//!
//! - The older Syncs are moved to the latest one with the integral term,
//!   the servo's own estimate of ε. The drift between the two halves of
//!   the window, which the first estimate uses, swings by about ±100 ppm
//!   under such delays, and moved the minimum by up to ±90 µs.
//! - A 2 s loop, and a cap of [`RATE_STEP`] on each change of a locked
//!   clock's rate.
//! - Both directions give an offset: the lucky Sync less the path delay,
//!   and the path delay less the lucky `Delay_Req` (t4 − t3). Their mean,
//!   each weighted by the spread of the other direction, is `offset_f`.
//!   When the delays are one-sided, the clean direction gets almost all of
//!   the weight. With several independent delays on the Sync path (master
//!   send, follower NAPI poll) few Syncs come near the delay floor, and the
//!   lucky Sync of 12 sat 60–90 µs above it; the Sync offset alone then
//!   held the follower that far behind the master (W35, board B4b).
//! - A path delay window of [`DELAY_WINDOW`] × [`HOST_DELAY_BLOCK`]
//!   exchanges, so that the path delay too sits close to its floor.
//! - Guards for what those long windows keep (R3, R4): `Delay_Req`
//!   exchanges expire ([`REVERSE_AGE`], [`REVERSE_TIMEOUT`]), and the path
//!   delay window drops impossible and old measurements, and finds a floor
//!   that rose or that recent measurements no longer confirm
//!   ([`DelayFilter`]).
//! - Timing qualifies only while `offset_f` weighs both directions
//!   ([`Servo::weighs_both`]) on a current delay floor
//!   ([`DelayFilter::refresh`]). The Sync estimate alone still tracks the
//!   frequency, but in the B4b model it sat up to 192 µs off (R4-3).
//!
//! Hardware-class timestamps are precise: that class keeps the 1 s loop,
//! the window drift, the Sync offset alone and 64 exchanges
//! ([`Tuning::HARDWARE`]).
//!
//! The constants hold at the Tunnel profile's Sync and `Delay_Req`
//! intervals of 125 ms. The open profile follows masters with other
//! intervals ([`Intervals`]): the loop gains and the rate step act per Sync
//! interval, and the `Delay_Req` ages and timeouts scale with the
//! `Delay_Req` interval, so that they span the same number of messages.
//! Sample counts stay.

use alloc::collections::VecDeque;
use core::time::Duration;

use tunnel_types::constants::SYNC_INTERVAL;
use tunnel_types::{Instant, LatencyClass};

use crate::timing::{Intervals, LOCK_COUNT, OFFSET_WINDOW, nanos_of};

/// Syncs that the offset filter keeps; it is full at [`OFFSET_WINDOW`]. The
/// host class keeps as many `Delay_Req` exchanges.
///
/// A longer window finds a lower minimum: under a uniform delay of 0 to D
/// the smallest of n Syncs sits about D / (n + 1) above the floor. But in
/// the host class a sample of age a moves by the error of I, (I + ε) × a,
/// and the minimum picks the sample that this moves down, so the error
/// feeds back into I. The linearised host loop is stable up to n ≈ 32; 12
/// keeps a factor of 2.8 to that limit. Host simulation (W23, NAPI poll
/// 240 and 340 µs): the median |offset| fell from 30 and 46 µs to 13 and
/// 18 µs, and Locked rose from 99.6 and 92 % to 100 %. The hardware class
/// uses the same span: its window drift has no such limit, and 02 section
/// 7.2 asks for n ≥ 8.
const OFFSET_SPAN: usize = 12;

/// Parts per trillion in one unit.
pub(crate) const PPT: i128 = 1_000_000_000_000;

/// The largest change of the adjustment in one slew of a locked host-class
/// clock: 50 ppm at the Tunnel Sync interval, what a 50 µs jump of
/// `offset_f` asks for, half the host-class bound A. It clips the larger
/// jumps: a burst of delayed Syncs, or a lucky Sync that leaves the window.
/// Acquisition, steps and holdover are not limited. At another Sync
/// interval it is what the same jump asks for there.
const RATE_STEP: i128 = 50_000_000;

/// Host class: exchanges per block of the path delay window, so that the
/// window spans [`DELAY_WINDOW`] × 16 = 1024 exchanges, about 3 minutes.
const HOST_DELAY_BLOCK: usize = 16;

/// Host class: Syncs over which the spreads that weight the two
/// directions are averaged (8 s).
const SPREAD_SPAN: i128 = 64;

/// The largest spread that the weights use: 1 s. It keeps the squares
/// small.
const MAX_SPREAD: i128 = 1_000_000_000;

/// The fixed-point scale of the direction weights.
const WEIGHT_ONE: i128 = 1 << 16;

/// Host class: a `Delay_Req` exchange older than this at the latest Sync
/// leaves the window. The servo moves an exchange by its own frequency
/// estimate × the exchange's age, so an old exchange carries that
/// estimate, not the clock (R3-1). 12 exchanges at the longest interval,
/// 250 ms, span 3 s; at a longer `Delay_Req` interval the age scales
/// ([`Intervals::per_delay_req`]).
const REVERSE_AGE: Duration = Duration::from_secs(3);

/// Host class: when the newest `Delay_Req` exchange is older than this at
/// a Sync (4 to 8 lost responses), the servo clears the `Delay_Req` window
/// and the weights, and uses the Sync direction alone until 8 new
/// exchanges arrive. It scales as [`REVERSE_AGE`] does.
const REVERSE_TIMEOUT: Duration = Duration::from_secs(1);

/// The PI loop of one latency class.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tuning {
    /// Proportional gain: the part of the offset that one Sync interval
    /// removes.
    kp: (i128, i128),
    /// Integral gain, as a part of the offset per Sync interval squared.
    /// It is KP² / 4, so the loop is critically damped with a time
    /// constant of 2 / KP Sync intervals.
    ki: (i128, i128),
    /// Software timestamps: `offset_f` moves older Syncs with the integral
    /// term and weights both directions, a locked clock's rate moves by at
    /// most [`RATE_STEP`], and the path delay window is long.
    noisy: bool,
}

impl Tuning {
    /// Precise timestamps: a loop of 8 Sync intervals (1 s at 125 ms).
    pub(crate) const HARDWARE: Self = Self {
        kp: (1, 4),
        ki: (1, 64),
        noisy: false,
    };

    /// Software timestamps: a loop of 16 Sync intervals (2 s at 125 ms). At
    /// 125 ms a filtered offset error of 1 µs moves the rate by 1 ppm, half
    /// as much as the hardware loop; quartz drifts far slower than that
    /// loop follows.
    pub(crate) const HOST: Self = Self {
        kp: (1, 8),
        ki: (1, 256),
        noisy: true,
    };

    /// The tuning for the timestamps of `class` (02 section 8).
    pub(crate) const fn of(class: LatencyClass) -> Self {
        match class {
            LatencyClass::Hardware => Self::HARDWARE,
            LatencyClass::Host => Self::HOST,
        }
    }
}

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

/// One Sync or `Delay_Req` exchange in a filter window.
#[derive(Clone, Copy, Debug)]
struct Sample {
    /// The local time: t2 of a Sync, t3 of a `Delay_Req`.
    t2: i128,
    /// t2 − t1 − correction: the offset plus the master-to-follower delay.
    /// For a `Delay_Req`, t4 − t3 − correction: the follower-to-master
    /// delay less the offset.
    q: i128,
    /// The phase that the applied adjustment added up to t2, in ppt × ns.
    phase: i128,
}

/// The offset filter and the PI controller.
#[derive(Clone, Debug)]
pub(crate) struct Servo {
    tuning: Tuning,
    window: VecDeque<Sample>,
    /// Host class: the last [`OFFSET_SPAN`] `Delay_Req` exchanges, none
    /// older than [`REVERSE_AGE`].
    reverse: VecDeque<Sample>,
    /// Host class: the mean squared spread of the Sync and of the
    /// `Delay_Req` window, in ns², once both are full.
    spreads: Option<(i128, i128)>,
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
    /// Syncs in a row with `offset_f` within bound A since the windows were
    /// last cleared, up to [`LOCK_COUNT`].
    within: u8,
    /// Host class: [`LOCK_COUNT`] Syncs in a row within bound A since the
    /// windows were last cleared. The integral term then holds −ε, so
    /// [`Servo::offset_rate`] is the rate of the offset, before the clock
    /// locks and after it leaves the locked state.
    tracking: bool,
}

impl Servo {
    pub(crate) fn new(tuning: Tuning) -> Self {
        Self {
            tuning,
            window: VecDeque::with_capacity(OFFSET_SPAN),
            reverse: VecDeque::new(),
            spreads: None,
            integral: 0,
            applied: FrequencyAdjust::ZERO,
            phase: 0,
            phase_at: None,
            estimate_pending: true,
            within: 0,
            tracking: false,
        }
    }

    /// Returns whether the window holds at least [`OFFSET_WINDOW`] Syncs.
    pub(crate) fn is_full(&self) -> bool {
        self.window.len() >= OFFSET_WINDOW
    }

    /// Host class: returns whether `offset_f` weighs both directions: both
    /// windows are full and the `Delay_Req` window is fresh. The Sync
    /// estimate alone does not qualify timing ([TIME-54], R4-3).
    pub(crate) const fn weighs_both(&self) -> bool {
        self.spreads.is_some()
    }

    /// Notes whether the window was full and `offset_f` within bound A at
    /// the last Sync, on either estimate: see [`Servo::tracks`].
    pub(crate) fn note(&mut self, within: bool) {
        self.within = if within {
            self.within.saturating_add(1).min(LOCK_COUNT)
        } else {
            0
        };
        if self.within >= LOCK_COUNT {
            self.tracking = self.tuning.noisy;
        }
    }

    /// Host class: returns whether [`LOCK_COUNT`] Syncs in a row were within
    /// bound A since the windows were last cleared, so that
    /// [`Servo::offset_rate`] holds. A first delay floor can then settle
    /// before the clock locks ([`DelayFilter`]).
    pub(crate) const fn tracks(&self) -> bool {
        self.tracking
    }

    /// Clears the windows: the parent or its port changed, or the device
    /// entered holdover (02 section 7.2).
    pub(crate) fn clear_window(&mut self) {
        self.window.clear();
        self.reverse.clear();
        self.spreads = None;
        self.phase = 0;
        self.phase_at = None;
        self.within = 0;
        self.tracking = false;
    }

    /// Adds a Sync with local receive time `t2` and `q` = t2 − t1 −
    /// correction, both in nanoseconds.
    ///
    /// The first time the window is full after a step, this also sets the
    /// integral term to the drift of the window, so that `offset_f` of this
    /// Sync already uses it.
    pub(crate) fn push(&mut self, t2: i128, q: i128, intervals: Intervals) {
        let elapsed = self.phase_at.map_or(0, |at| t2 - at);
        self.phase += i128::from(self.applied.0) * elapsed;
        self.phase_at = Some(t2);
        if self.window.len() >= OFFSET_SPAN {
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
        self.expire_reverse(t2, intervals);
        self.update_spreads();
    }

    /// Host class: drops the `Delay_Req` exchanges older than
    /// [`REVERSE_AGE`] at the Sync at `t2`. When none is newer than
    /// [`REVERSE_TIMEOUT`], or fewer than [`OFFSET_WINDOW`] are left of a
    /// window that the weights used, it clears the window and the weights:
    /// `offset_f` is the Sync estimate alone until 8 new exchanges arrive.
    /// Lost or sparse `Delay_Resp` messages thus never leave the servo
    /// measuring its own prediction while Sync goes on (R3-1).
    fn expire_reverse(&mut self, t2: i128, intervals: Intervals) {
        let age = nanos_of(intervals.per_delay_req(REVERSE_AGE));
        let timeout = nanos_of(intervals.per_delay_req(REVERSE_TIMEOUT));
        while self
            .reverse
            .front()
            .is_some_and(|sample| t2 - sample.t2 > age)
        {
            self.reverse.pop_front();
        }
        let stale = self
            .reverse
            .back()
            .is_some_and(|newest| t2 - newest.t2 > timeout);
        let depleted = self.spreads.is_some() && self.reverse.len() < OFFSET_WINDOW;
        if stale || depleted {
            self.reverse.clear();
            self.spreads = None;
        }
    }

    /// Adds a `Delay_Req` exchange of the host class: t3, the local send
    /// time, and `r` = t4 − t3 − correction, both in nanoseconds. The
    /// hardware class uses the Sync direction alone. After the windows are
    /// cleared, exchanges count from the first Sync on: the phase that
    /// moves them starts there.
    pub(crate) fn push_reverse(&mut self, t3: i128, r: i128) {
        let Some(at) = self.phase_at.filter(|_| self.tuning.noisy) else {
            return;
        };
        // The adjustment changes only at Syncs. A Sync between t3 and the
        // `Delay_Resp` moves this phase by the change × the round trip:
        // nanoseconds while locked.
        let phase = self.phase + i128::from(self.applied.0) * (t3 - at);
        if self.reverse.len() >= OFFSET_SPAN {
            self.reverse.pop_front();
        }
        self.reverse.push_back(Sample {
            t2: t3,
            q: r,
            phase,
        });
    }

    /// Returns true for the host class: software timestamps. It selects the
    /// host-class path delay filter ([`DelayFilter::push`]).
    pub(crate) const fn noisy(&self) -> bool {
        self.tuning.noisy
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
    /// is too short; with noisy timestamps from the integral term once the
    /// servo has estimated it.
    ///
    /// Once both host-class windows are full, the `Delay_Req` with the
    /// smallest moved t4 − t3 gives a second offset, `path_delay` less that
    /// delay. `offset_f` is the mean of the two, each weighted by the mean
    /// squared spread of the other direction: the spread of a window is the
    /// median of its moved delays less their minimum. Under equal jitter
    /// both weigh the same; under one-sided jitter the clean direction
    /// takes over, and the other one's lucky sample, far above its floor,
    /// no longer biases the offset.
    pub(crate) fn offset(&self, path_delay: i128) -> Option<i128> {
        let forward = self.moved(self.window.iter(), 1).min()? - path_delay;
        let Some((sync_spread, delay_req_spread)) = self.spreads else {
            return Some(forward);
        };
        let Some(reverse) = self.moved(self.reverse.iter(), -1).min() else {
            return Some(forward);
        };
        let reverse = path_delay - reverse;
        let total = sync_spread + delay_req_spread;
        let weight = if total == 0 {
            WEIGHT_ONE / 2
        } else {
            delay_req_spread * WEIGHT_ONE / total
        };
        Some((weight * forward + (WEIGHT_ONE - weight) * reverse) / WEIGHT_ONE)
    }

    /// Returns the delays of `samples` moved to the time of the last Sync.
    /// t2 − t1 rises with the offset (`sign` 1), t4 − t3 falls with it
    /// (`sign` −1).
    fn moved<'a>(
        &self,
        samples: impl Iterator<Item = &'a Sample> + 'a,
        sign: i128,
    ) -> impl Iterator<Item = i128> + 'a {
        let last = self.window.back().copied();
        let drift = if self.tuning.noisy && !self.estimate_pending {
            -self.integral
        } else {
            self.drift().unwrap_or(-self.integral)
        };
        samples.filter_map(move |sample| {
            let last = last?;
            let moved = (last.phase - sample.phase) + drift * (last.t2 - sample.t2);
            Some(sample.q + sign * moved / PPT)
        })
    }

    /// Updates the mean squared spreads of the host-class windows once both
    /// are full. The median of 12 and the mean over [`SPREAD_SPAN`] Syncs
    /// keep one delayed Sync or `Delay_Req` from changing the weights.
    fn update_spreads(&mut self) {
        if self.reverse.len() < OFFSET_WINDOW || !self.is_full() {
            return;
        }
        let (Some(sync), Some(delay_req)) = (
            spread(self.moved(self.window.iter(), 1)),
            spread(self.moved(self.reverse.iter(), -1)),
        ) else {
            return;
        };
        let square = |spread: i128| spread.min(MAX_SPREAD).pow(2);
        let (sync, delay_req) = (square(sync), square(delay_req));
        self.spreads = Some(
            self.spreads
                .map_or((sync, delay_req), |(old_sync, old_req)| {
                    (
                        old_sync + (sync - old_sync) / SPREAD_SPAN,
                        old_req + (delay_req - old_req) / SPREAD_SPAN,
                    )
                }),
        );
    }

    /// Slews toward `offset` (`offset_f`), once per Sync of the interval
    /// `intervals.sync`. Returns the new adjustment when it changed. With
    /// noisy timestamps a `locked` clock's adjustment moves by at most
    /// [`RATE_STEP`].
    ///
    /// Beyond the step threshold the proportional term uses ±threshold and
    /// the integral term holds, so a time jump that rows 9 and 11 will step
    /// does not wind up the frequency estimate.
    pub(crate) fn slew(
        &mut self,
        offset: i128,
        step_threshold: i128,
        locked: bool,
        intervals: Intervals,
    ) -> Option<FrequencyAdjust> {
        let Tuning { kp, ki, noisy } = self.tuning;
        let interval = nanos_of(intervals.sync).max(1);
        if offset.abs() <= step_threshold {
            self.integral -= offset * PPT * ki.0 / (ki.1 * interval);
            self.integral = i128::from(FrequencyAdjust::clamped(self.integral).0);
        }
        let limited = offset.clamp(-step_threshold, step_threshold);
        let proportional = -limited * PPT * kp.0 / (kp.1 * interval);
        let mut adjust = self.integral + proportional;
        if noisy && locked {
            let applied = i128::from(self.applied.0);
            let step = RATE_STEP * nanos_of(SYNC_INTERVAL) / interval;
            adjust = adjust.clamp(applied - step, applied + step);
        }
        self.apply(FrequencyAdjust::clamped(adjust))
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

/// Returns the median of `delays` less their minimum: how far above its
/// lucky sample a direction's delays typically sit. At most [`OFFSET_SPAN`]
/// values count.
fn spread(delays: impl Iterator<Item = i128>) -> Option<i128> {
    let mut sorted = [0; OFFSET_SPAN];
    let mut len = 0;
    for (slot, delay) in sorted.iter_mut().zip(delays) {
        *slot = delay;
        len += 1;
    }
    let sorted = &mut sorted[..len];
    sorted.sort_unstable();
    Some(sorted.get(len / 2)? - sorted.first()?)
}

/// Blocks in the path delay window: see [`DelayFilter`].
const DELAY_WINDOW: usize = 64;

/// Host class: a trusted measurement at most this far above the floor of
/// the window confirms the floor. In the B4b-calibrated host simulation
/// (10 seeds × 1800 s, `gro_flush_timeout` 100 to 300 µs) one came at least
/// every 17 s; 50 µs needed up to 29 s.
const FLOOR_SLACK: i128 = 60_000;

/// Host class: a floor without a confirmation for this long no longer
/// qualifies timing. The first trusted measurement after it restarts the
/// window, if at least [`OFFSET_WINDOW`] came since the confirmation. It
/// holds at the Tunnel `Delay_Req` interval and scales with the interval
/// in use ([`Intervals::per_delay_req`]), as the confirmations come per
/// exchange.
const FLOOR_TIMEOUT: Duration = Duration::from_secs(30);

/// Host class: [`RISE_RUN`] trusted measurements in a row more than this
/// above the floor show that it rose: bound A of the class.
const FLOOR_RISE: i128 = 100_000;

/// Host class: the trusted measurements in a row that show a rise of the
/// floor, about 9 s. In the B4b model the smallest of 48 in a row was at
/// most 80 µs above the floor (112 µs for 32), and a Sync episode of 3 s
/// does not fill the run.
const RISE_RUN: usize = 48;

/// Host class: the trusted measurements after which a new floor qualifies
/// timing (about 24 s): a floor that restarted, counting the run that
/// showed the rise, or one that an empty window builds. In the B4b model
/// the smallest of 48 in a row was up to 80 µs above the floor of the full
/// window, of 128 up to 54 µs.
const FLOOR_SETTLE: usize = 128;

/// Host class: a floor that an empty window builds also qualifies once
/// [`OFFSET_WINDOW`] trusted measurements in a row are at most this far
/// from it: the path has little jitter, so a few measurements find the
/// floor. A floor that fell by more starts the run again. In the B4b model
/// a measurement is this close to the floor about once in a thousand. A
/// floor that restarted after a rise does not take this path: a quiet
/// one-sided delay of 15 to 20 s then qualified in 1 to 2 s, and the
/// follower reported Locked up to 260 µs off (R7-2).
const FLOOR_TIGHT: i128 = 10_000;

/// Host class: the longest that the window keeps a measurement, also when
/// few exchanges arrive. 1024 exchanges take 192 s on average.
const DELAY_AGE: Duration = Duration::from_secs(200);

/// The mean path delay of one port: the smallest of the last
/// [`DELAY_WINDOW`] blocks of measurements, each the mean of one `Delay_Req`
/// exchange, (t2 − t1 + t4 − t3) / 2. A block is one exchange in the
/// hardware class and [`HOST_DELAY_BLOCK`] in the host class, so that
/// class keeps the smallest of 1024 to 1039 exchanges. The offset cancels
/// in the mean, so a clock step or a master time jump does not disturb the
/// window, and one delayed `Delay_Req` or `Delay_Resp` never moves the
/// minimum.
///
/// The offset cancels only if it is the same at t2 and t3. While the servo
/// knows the rate of the offset and no time jump is in the servo window,
/// the caller moves t4 − t3 back to the time of t2 with
/// [`Servo::offset_rate`] and marks the measurement trusted: while the
/// follower is locked, and in the host class while the servo tracks the
/// rate ([`Servo::tracks`]: [`LOCK_COUNT`] Syncs in a row within bound A
/// since the servo windows were last cleared, also before a lock). Only
/// those enter the window: an error on either side would stay in the
/// minimum for the whole window. Until the first one, the estimate is the
/// median of the last [`OFFSET_WINDOW`] measurements: steady through
/// acquisition, though biased under jitter.
///
/// `offset_f` takes the smallest t2 − t1 of [`OFFSET_SPAN`] Syncs (02
/// section 7.2), so the delay that it subtracts must sit as far above the
/// delay floor as that minimum, else jitter biases `offset_f`. With a
/// density f₀ of delays just above the floor, the smallest of 12 one-way
/// delays sits about 1 / (13 f₀) above it, and the smallest of M exchange
/// means about √(π / 2M) / (2 f₀). These match at M = 169π / 8 ≈ 66, for
/// any jitter that reaches near the floor; 64 exchanges take 8 to 16 s, so
/// after a path delay increase the old minimum stays that long in the
/// hardware class. A median of 8 exchange means sits near the middle of
/// the jitter instead: with uniform jitter J in both directions, `offset_f`
/// read about 0.39 × J low, and the servo held the clock that far ahead of
/// the master.
///
/// The host class matches its offset differently: the lucky `Delay_Req`
/// sits near the delay floor when only the Sync direction has a large
/// jitter, so the path delay must too. Several independent delays (master
/// send, NAPI poll) make values near the floor rare, so the window is long:
/// in the B4b-calibrated host simulation the offset bias was −26 µs with
/// 64 exchanges, −16 µs with 256 and −10 µs with 1024. Pairing each
/// exchange with the smallest moved t2 − t1 of the last few Syncs would
/// lower it too, but right after lock the integral term can still be
/// 25 ppm off, and the minimum then kept a projection error for minutes.
///
/// A window that long must not keep a floor that no longer holds
/// ([TIME-54]). With a clean Sync direction and an old floor, the servo
/// moves the follower behind the master by the whole rise while it reports
/// locked (R3-4). So in the host class:
///
/// - A negative measurement is impossible on a real path. It comes from an
///   exchange whose Sync and `Delay_Resp` belong to two master timelines
///   (the master's time jumped back between t1 and t4), and it is dropped.
///   Kept, it was the minimum, and the follower stepped every 1 to 2 s for
///   minutes (R3-2).
/// - Every exchange counts toward its block, trusted or not, so an old
///   minimum leaves after 1024 exchanges also while none is trusted. A
///   block also leaves [`DELAY_AGE`] after its first exchange, however few
///   exchanges arrive (R4-2).
/// - The floor holds while trusted measurements confirm it: one within
///   [`FLOOR_SLACK`] of it at least every [`FLOOR_TIMEOUT`]. The reference
///   is the floor itself, so a slow rise does not move it along (R4-1: a
///   running mean of the block medians followed a rise of 1 µs/s, and the
///   follower sat 190 µs off while locked). A floor without a confirmation
///   no longer qualifies timing ([`DelayFilter::refresh`]): after a loss of
///   the exchanges the follower locks again only on fresh evidence.
/// - The floor rose when [`RISE_RUN`] trusted measurements in a row are
///   more than [`FLOOR_RISE`] above it, or when [`FLOOR_TIMEOUT`] passed
///   with at least [`OFFSET_WINDOW`] of them and no confirmation. The
///   window then restarts from the smallest measurement of that run, and
///   the clock machine leaves the locked state. One delayed exchange, or a
///   Sync episode of a few seconds, does neither. A floor that falls is
///   the new minimum at once.
/// - A window without a trusted measurement has no floor that qualifies
///   timing: at the start, after a clear, and after [`DELAY_AGE`] removed
///   every measurement (R5-1). A new floor, restarted or built from an
///   empty window, qualifies once [`FLOOR_SETTLE`] trusted measurements set
///   it; one built from an empty window also once [`OFFSET_WINDOW`] in a
///   row lie within [`FLOOR_TIGHT`] of it. The smallest of a few sits far
///   above the floor under jitter, and the follower then moved up to
///   563 µs behind the master while it reported locked (B4b model, first
///   lock).
/// - The clock machine clears the filter when the clock steps and when the
///   follower enters holdover.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DelayFilter {
    /// The closed blocks.
    blocks: Ring<DELAY_WINDOW, Block>,
    open: Block,
    /// The exchanges of the open block: the trusted ones, and in the host
    /// class all.
    exchanges: usize,
    recent: Ring<OFFSET_WINDOW, i128>,
    /// Host class: the floor check.
    floor: Floor,
}

/// A block of a [`DelayFilter`].
#[derive(Clone, Copy, Debug, Default)]
struct Block {
    /// Its smallest trusted measurement; `None` for a host-class block
    /// without one.
    smallest: Option<i128>,
    /// When its first exchange arrived.
    since: Instant,
}

/// The host-class floor check of a [`DelayFilter`].
#[derive(Clone, Copy, Debug, Default)]
struct Floor {
    /// When a trusted measurement last confirmed the floor, or the window
    /// restarted.
    confirmed: Instant,
    /// The trusted measurements since then.
    since: Run,
    /// Of those, the last ones in a row more than [`FLOOR_RISE`] above
    /// the floor.
    rise: Run,
    /// The trusted measurements that a new floor still needs
    /// ([`FLOOR_SETTLE`]).
    unsettled: usize,
    /// The last trusted measurements in a row within [`FLOOR_TIGHT`] of the
    /// floor.
    tight: usize,
    /// The floor restarted after a rise, so it settles only by
    /// [`FLOOR_SETTLE`].
    restarted: bool,
}

/// Trusted measurements that do not confirm the floor.
#[derive(Clone, Copy, Debug, Default)]
struct Run {
    count: usize,
    /// The smallest, and when it arrived.
    smallest: Option<(i128, Instant)>,
}

impl Run {
    fn add(&mut self, delay: i128, now: Instant) {
        self.count += 1;
        if self.smallest.is_none_or(|(smallest, _)| delay < smallest) {
            self.smallest = Some((delay, now));
        }
    }
}

impl DelayFilter {
    /// Adds one measurement at `now`. `trusted` is true when the change of
    /// the offset during the exchange was taken out. `noisy` is
    /// [`Servo::noisy`]. Returns true when the host-class floor check found
    /// that the delay floor rose, and restarted the window.
    pub(crate) fn push(
        &mut self,
        delay: i128,
        trusted: bool,
        noisy: bool,
        now: Instant,
        intervals: Intervals,
    ) -> bool {
        if noisy && delay < 0 {
            return false;
        }
        self.recent.push(delay);
        let timeout = intervals.per_delay_req(FLOOR_TIMEOUT);
        if noisy && trusted && self.floor_rose(delay, now, timeout) {
            return true;
        }
        if self.exchanges == 0 {
            self.open.since = now;
        }
        if trusted {
            self.open.smallest = Some(
                self.open
                    .smallest
                    .map_or(delay, |smallest| smallest.min(delay)),
            );
        }
        if trusted || noisy {
            self.exchanges += 1;
        }
        let block = if noisy { HOST_DELAY_BLOCK } else { 1 };
        if self.exchanges >= block {
            self.blocks.push(core::mem::take(&mut self.open));
            self.exchanges = 0;
        }
        false
    }

    /// Host class, at a Sync at `now`: drops the blocks older than
    /// [`DELAY_AGE`], and returns whether the floor is current: set by a
    /// trusted measurement, settled, and confirmed within [`FLOOR_TIMEOUT`].
    pub(crate) fn refresh(&mut self, now: Instant, intervals: Intervals) -> bool {
        let old = |since: Instant| now >= since.saturating_add(DELAY_AGE);
        self.blocks.retain(|block| !old(block.since));
        if self.exchanges > 0 && old(self.open.since) {
            self.open = Block::default();
            self.exchanges = 0;
        }
        if self.smallest().is_none() {
            self.floor = Floor::default();
            return false;
        }
        let timeout = intervals.per_delay_req(FLOOR_TIMEOUT);
        self.floor.unsettled == 0 && now < self.floor.confirmed.saturating_add(timeout)
    }

    /// Returns the mean path delay, or 0 before the first measurement.
    pub(crate) fn mean_path_delay(&self) -> i128 {
        if let Some(smallest) = self.smallest() {
            return smallest;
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

    /// Returns the smallest trusted measurement of the window.
    fn smallest(&self) -> Option<i128> {
        let blocks = self.blocks.values().iter().chain([&self.open]);
        blocks.filter_map(|block| block.smallest).min()
    }

    /// The floor check of a trusted host-class measurement at `now`, with
    /// the floor timeout in use. Returns true when the floor rose; the
    /// window then holds only the smallest measurement of the run that
    /// showed it.
    fn floor_rose(&mut self, delay: i128, now: Instant, timeout: Duration) -> bool {
        let smallest = self.smallest();
        let check = &mut self.floor;
        check.unsettled = check.unsettled.saturating_sub(1);
        match smallest {
            // This measurement starts a new floor.
            None => {
                check.unsettled = FLOOR_SETTLE - 1;
                check.tight = 1;
                check.restarted = false;
            }
            Some(floor) if delay < floor - FLOOR_TIGHT => check.tight = 1,
            Some(floor) if delay <= floor + FLOOR_TIGHT => {
                check.tight = check.tight.saturating_add(1);
            }
            Some(_) => check.tight = 0,
        }
        if check.tight >= OFFSET_WINDOW && !check.restarted {
            check.unsettled = 0;
        }
        let Some(floor) = smallest.filter(|floor| delay > floor + FLOOR_SLACK) else {
            self.floor = Floor {
                confirmed: now,
                unsettled: self.floor.unsettled,
                tight: self.floor.tight,
                restarted: self.floor.restarted,
                ..Floor::default()
            };
            return false;
        };
        let check = &mut self.floor;
        check.since.add(delay, now);
        if delay > floor + FLOOR_RISE {
            check.rise.add(delay, now);
        } else {
            check.rise = Run::default();
        }
        let run = if check.rise.count >= RISE_RUN {
            check.rise
        } else if now >= check.confirmed.saturating_add(timeout)
            && check.since.count >= OFFSET_WINDOW
        {
            check.since
        } else {
            return false;
        };
        let Some((smallest, since)) = run.smallest else {
            return false;
        };
        self.blocks = Ring::default();
        self.blocks.push(Block {
            smallest: Some(smallest),
            since,
        });
        self.open = Block::default();
        self.exchanges = 0;
        self.floor = Floor {
            confirmed: now,
            unsettled: FLOOR_SETTLE.saturating_sub(run.count),
            restarted: true,
            ..Floor::default()
        };
        true
    }
}

/// The last `N` values.
#[derive(Clone, Copy, Debug)]
struct Ring<const N: usize, T> {
    values: [T; N],
    len: usize,
    next: usize,
}

impl<const N: usize, T: Copy + Default> Default for Ring<N, T> {
    fn default() -> Self {
        Self {
            values: [T::default(); N],
            len: 0,
            next: 0,
        }
    }
}

impl<const N: usize, T: Copy + Default> Ring<N, T> {
    fn push(&mut self, value: T) {
        self.values[self.next] = value;
        self.next = (self.next + 1) % N;
        self.len = (self.len + 1).min(N);
    }

    /// Returns the values, in no particular order.
    fn values(&self) -> &[T] {
        &self.values[..self.len]
    }

    /// Keeps the values for which `keep` holds, in their order.
    fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        if self.values().iter().all(&keep) {
            return;
        }
        let mut kept = Self::default();
        for age in (1..=self.len).rev() {
            let value = self.values[(self.next + N - age) % N];
            if keep(&value) {
                kept.push(value);
            }
        }
        *self = kept;
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    const T: i128 = 125_000_000;

    /// The delay filter keeps the smallest trusted measurement of its
    /// window: one delayed exchange does not move it, and an old minimum
    /// leaves after [`DELAY_WINDOW`] blocks: 64 trusted exchanges in the
    /// hardware class, 1024 to 1039 exchanges of any kind in the host
    /// class, so acquisition does not keep it (R3-2).
    #[test]
    fn delay_filter_is_a_window_minimum() {
        let now = Instant::ZERO;
        for noisy in [false, true] {
            let block = if noisy { HOST_DELAY_BLOCK } else { 1 };
            let mut filter = DelayFilter::default();
            assert_eq!(filter.mean_path_delay(), 0);
            // Before a trusted measurement: the median.
            filter.push(90, false, noisy, now, Intervals::TUNNEL);
            filter.push(50_000, false, noisy, now, Intervals::TUNNEL);
            filter.push(70, false, noisy, now, Intervals::TUNNEL);
            assert_eq!(filter.mean_path_delay(), 90);
            filter.push(100, true, noisy, now, Intervals::TUNNEL);
            filter.push(50_000, true, noisy, now, Intervals::TUNNEL);
            filter.push(80, false, noisy, now, Intervals::TUNNEL);
            assert_eq!(filter.mean_path_delay(), 100);
            // The 100 is in the first block. It leaves when the block that
            // DELAY_WINDOW blocks later holds closes: at exchange 65 × block.
            // So far the hardware class counted 2 exchanges, the host class 6.
            let counted = if noisy { 6 } else { 2 };
            for _ in 0..(DELAY_WINDOW + 1) * block - counted - 1 {
                filter.push(120, true, noisy, now, Intervals::TUNNEL);
            }
            assert_eq!(filter.mean_path_delay(), 100, "noisy {noisy}");
            filter.push(120, true, noisy, now, Intervals::TUNNEL);
            assert_eq!(filter.mean_path_delay(), 120, "noisy {noisy}");
        }
    }

    /// The instant of round `n`: n × [`T`].
    fn at(n: i128) -> Instant {
        Instant::from_nanos(u64::try_from(n * T).unwrap())
    }

    /// A fixed pseudo-random sequence (xorshift64), uniform below `limit`.
    struct Noise(u64);

    impl Noise {
        fn below(&mut self, limit: u64) -> i128 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            i128::from(self.0 % limit)
        }
    }

    /// A host-class servo and port with the true frequency (no loop runs,
    /// as in `symmetric_jitter_does_not_bias_offset_f`): Syncs at n × T,
    /// `Delay_Req` at n × T + 60 ms, offset 0, path 60 µs each way plus the
    /// one-sided delays `sync` and `delay_req` (ns). Returns the mean
    /// `offset_f` once the delay window is full, and the mean of the Sync
    /// direction alone.
    fn host_offsets(
        mut sync: impl FnMut() -> i128,
        mut delay_req: impl FnMut() -> i128,
    ) -> (i128, i128) {
        let mut servo = Servo::new(Tuning::HOST);
        let mut filter = DelayFilter::default();
        let (start, rounds) = (1_100, 2_000);
        let (mut both, mut forward) = (0, 0);
        for n in 0..rounds {
            let q = 60_000 + sync();
            servo.push(n * T, q, Intervals::TUNNEL);
            servo.integral = 0;
            let r = 60_000 + delay_req();
            servo.push_reverse(n * T + 60_000_000, r);
            filter.push(
                i128::midpoint(q, r),
                true,
                servo.noisy(),
                at(n),
                Intervals::TUNNEL,
            );
            if n >= start {
                let path_delay = filter.mean_path_delay();
                both += servo.offset(path_delay).unwrap();
                forward += servo.moved(servo.window.iter(), 1).min().unwrap() - path_delay;
            }
        }
        ((both / (rounds - start)), (forward / (rounds - start)))
    }

    /// W35: several independent one-sided delays on the Sync path (master
    /// send 0–40 and 0–150 µs, a NAPI poll 0–250 µs) put the lucky Sync of
    /// 12 far above the delay floor, so the Sync direction alone reads the
    /// offset about 70 µs high and holds the follower that far behind the
    /// master. The clean `Delay_Req` direction takes over in the host class;
    /// what is left is the path delay's distance from its floor (13 µs
    /// here). With the delays on the `Delay_Req` path instead (the follower
    /// is the master's NAPI side) the Sync direction takes over (−9 µs).
    #[test]
    fn one_sided_delays_do_not_bias_a_host_offset() {
        let mut noise = Noise(0x2545_f491_4f6c_dd1d);
        let mut wide = || noise.below(40_000) + noise.below(150_000) + noise.below(250_000);
        let (both, forward) = host_offsets(&mut wide, || 0);
        assert!(forward > 60_000, "Sync direction alone: {forward} ns");
        assert!(
            both.abs() < 20_000,
            "offset_f {both} ns, Sync direction {forward} ns"
        );

        let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
        let mut wide = || noise.below(40_000) + noise.below(150_000) + noise.below(250_000);
        let (both, _) = host_offsets(|| 0, &mut wide);
        assert!(
            both.abs() < 20_000,
            "offset_f {both} ns with a noisy Delay_Req path"
        );
    }

    /// 02 section 7.2: one delayed Sync or `Delay_Req` does not move a host
    /// class `offset_f` by more than the weights' 1/64 response to one rank
    /// of the median spread.
    #[test]
    fn host_offset_rejects_one_delayed_sync_or_delay_req() {
        // `delayed`: none, the Sync (true) or the Delay_Req (false) of
        // round 35 is 50 ms late.
        let offsets = |delayed: Option<bool>| {
            let mut noise = Noise(0x2545_f491_4f6c_dd1d);
            let mut servo = Servo::new(Tuning::HOST);
            (0..40)
                .map(|n| {
                    let late = |sync| {
                        if n == 35 && delayed == Some(sync) {
                            50_000_000
                        } else {
                            0
                        }
                    };
                    servo.push(
                        n * T,
                        60_000 + noise.below(250_000) + late(true),
                        Intervals::TUNNEL,
                    );
                    servo.integral = 0;
                    let offset = servo.offset(60_000).unwrap();
                    let r = 60_000 + noise.below(20_000) + late(false);
                    servo.push_reverse(n * T + 60_000_000, r);
                    offset
                })
                .collect::<Vec<_>>()
        };
        let clean = offsets(None);
        for delayed in [true, false] {
            for (n, (offset, clean)) in offsets(Some(delayed)).iter().zip(&clean).enumerate() {
                assert!(
                    (offset - clean).abs() < 1_000,
                    "round {n}, delayed Sync {delayed}: {offset} vs {clean} ns"
                );
            }
        }
    }

    /// A `Delay_Req` that completes after the windows were cleared and
    /// before the next Sync has no phase to move it by: in holdover the
    /// adjustment adds up to 500 ppm × the time without Sync. It does not
    /// enter the window; the ones after the next Sync do.
    #[test]
    fn delay_reqs_count_from_the_first_sync_after_a_clear() {
        let mut servo = Servo::new(Tuning::HOST);
        servo.push(0, 60_000, Intervals::TUNNEL);
        servo.push_reverse(T / 2, 60_000);
        assert_eq!(servo.reverse.len(), 1);
        servo.clear_window();
        servo.push_reverse(T, 60_000);
        assert!(servo.reverse.is_empty());
        servo.push(2 * T, 60_000, Intervals::TUNNEL);
        servo.push_reverse(2 * T + T / 2, 60_000);
        assert_eq!(servo.reverse.len(), 1);
        assert!(Servo::new(Tuning::HARDWARE).reverse.is_empty());
    }

    /// R3-1: when no `Delay_Resp` arrives for [`REVERSE_TIMEOUT`],
    /// `offset_f` is the Sync estimate alone, and it weights both directions
    /// again only once 8 new exchanges have arrived. Here the Syncs wait 50
    /// to 250 µs and the exchanges are clean, so the two differ.
    #[test]
    fn stale_delay_reqs_leave_a_host_offset() {
        let mut noise = Noise(0x2545_f491_4f6c_dd1d);
        let mut servo = Servo::new(Tuning::HOST);
        // Round n: a Sync at n × T, then, if `reverse`, a Delay_Req 60 ms
        // later. Returns `offset_f` and the Sync estimate at the Sync.
        let mut round = |servo: &mut Servo, n: i128, reverse: bool| {
            servo.push(n * T, 110_000 + noise.below(200_000), Intervals::TUNNEL);
            servo.integral = 0;
            let forward = servo.moved(servo.window.iter(), 1).min().unwrap() - 60_000;
            let offset = servo.offset(60_000).unwrap();
            if reverse {
                servo.push_reverse(n * T + 60_000_000, 60_000);
            }
            (offset, forward)
        };
        for n in 0..40 {
            round(&mut servo, n, true);
        }
        // The last exchange is at 39 T + 60 ms. At 47 T it is 0.94 s old.
        for n in 40..48 {
            let (offset, forward) = round(&mut servo, n, false);
            assert!(
                forward - offset > 10_000,
                "round {n}: {offset} vs {forward} ns"
            );
        }
        for n in 48..60 {
            let (offset, forward) = round(&mut servo, n, n >= 52);
            assert_eq!(offset, forward, "round {n}");
        }
        // Exchanges from round 52 on: the 8th comes after the Sync of 59.
        let (offset, forward) = round(&mut servo, 60, true);
        assert!(forward - offset > 10_000, "{offset} vs {forward} ns");
    }

    /// R3-2, R3-4, R4-1 and R4-2: the host-class delay filter drops a
    /// negative measurement (an exchange across a master time jump), and
    /// a burst of high measurements shorter than [`RISE_RUN`] does not
    /// move it. It finds a floor that rose by 300 µs at the [`RISE_RUN`]th
    /// measurement after the rise, and one that rose by 80 µs (above
    /// [`FLOOR_SLACK`], below [`FLOOR_RISE`]) at the first measurement
    /// [`FLOOR_TIMEOUT`] after the last confirmation; then it keeps the
    /// smallest measurement of the run that showed the rise. A restarted
    /// floor is current once [`FLOOR_SETTLE`] measurements set it, and
    /// until it has no confirmation for [`FLOOR_TIMEOUT`]. A block leaves
    /// [`DELAY_AGE`] after its first exchange. The hardware class keeps the
    /// negative and the old floor as before.
    #[test]
    fn host_delay_filter_drops_impossible_and_old_delays_and_finds_a_risen_floor() {
        // One exchange per 200 ms.
        let clock = core::cell::Cell::new(Instant::ZERO);
        let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
        // Pushes `n` trusted measurements of `floor` + U(0, `jitter`).
        // Returns the 1-based count at which the window restarted.
        let mut push = |filter: &mut DelayFilter, n: usize, floor: i128, jitter: u64| {
            (1..=n).find(|_| {
                clock.set(clock.get().saturating_add(Duration::from_millis(200)));
                filter.push(
                    floor + noise.below(jitter),
                    true,
                    true,
                    clock.get(),
                    Intervals::TUNNEL,
                )
            })
        };
        let mut filter = DelayFilter::default();
        assert_eq!(push(&mut filter, 1_100, 60_000, 150_000), None);
        let floor = filter.mean_path_delay();
        assert!(floor < 61_000, "{floor} ns");
        assert!(!filter.push(-5_000_000, true, true, clock.get(), Intervals::TUNNEL));
        assert_eq!(filter.mean_path_delay(), floor);
        assert_eq!(push(&mut filter, RISE_RUN - 1, 360_000, 1), None);
        assert_eq!(push(&mut filter, 1, floor, 1), None);
        assert_eq!(push(&mut filter, 20, floor, 150_000), None);
        assert_eq!(filter.mean_path_delay(), floor);
        assert_eq!(
            push(&mut filter, 2 * RISE_RUN, 360_000, 150_000),
            Some(RISE_RUN)
        );
        assert!(filter.mean_path_delay() >= 360_000);
        assert!(!filter.refresh(clock.get(), Intervals::TUNNEL));
        assert_eq!(
            push(&mut filter, FLOOR_SETTLE - RISE_RUN - 1, 360_000, 150_000),
            None
        );
        assert!(!filter.refresh(clock.get(), Intervals::TUNNEL));
        assert_eq!(push(&mut filter, 1, 360_000, 150_000), None);
        assert!(filter.refresh(clock.get(), Intervals::TUNNEL));

        let mut filter = DelayFilter::default();
        assert_eq!(push(&mut filter, 100, 60_000, 1), None);
        let timeout = usize::try_from(FLOOR_TIMEOUT.as_millis() / 200).unwrap();
        assert_eq!(push(&mut filter, 2 * timeout, 140_000, 1), Some(timeout));
        assert_eq!(filter.mean_path_delay(), 140_000);
        let confirmed = clock.get();
        assert!(filter.refresh(confirmed, Intervals::TUNNEL));
        assert!(filter.refresh(
            confirmed.saturating_add(FLOOR_TIMEOUT.saturating_sub(Duration::from_millis(1))),
            Intervals::TUNNEL
        ));
        assert!(!filter.refresh(confirmed.saturating_add(FLOOR_TIMEOUT), Intervals::TUNNEL));
        assert_eq!(filter.mean_path_delay(), 140_000);
        // The age empties the window, and an empty window has no current
        // floor (R5-1).
        assert!(!filter.refresh(confirmed.saturating_add(DELAY_AGE), Intervals::TUNNEL));
        assert_eq!(
            filter.mean_path_delay(),
            140_000,
            "the median of the last 8"
        );

        let mut hardware = DelayFilter::default();
        for _ in 0..DELAY_WINDOW {
            assert!(!hardware.push(
                60_000 + noise.below(150_000),
                true,
                false,
                Instant::ZERO,
                Intervals::TUNNEL
            ));
        }
        assert!(!hardware.push(-5_000_000, true, false, Instant::ZERO, Intervals::TUNNEL));
        for _ in 0..DELAY_WINDOW - 1 {
            assert!(!hardware.push(
                360_000 + noise.below(150_000),
                true,
                false,
                Instant::ZERO,
                Intervals::TUNNEL
            ));
        }
        assert_eq!(hardware.mean_path_delay(), -5_000_000);
    }

    /// The bias of the scale test: uniform jitter of 0 to 250 µs on every
    /// message in both directions, path delay 60 µs, offset 0. `offset_f`
    /// stays near 0; it does not read a fixed part of the jitter low. The
    /// host class weighs both directions about equally here; the 64-exchange
    /// path delay matches the lucky Sync of 12 as 02 section 7.2 asks.
    ///
    /// No loop runs here, so nothing corrects the first frequency estimate,
    /// which this jitter makes noisy. The servo gets the true one (0), as
    /// the loop's integral term would converge to it, and the mean starts
    /// once both windows are full.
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
        let mut servo = Servo::new(Tuning::HOST);
        let mut filter = DelayFilter::default();
        let mut sum = 0;
        let (start, rounds) = (DELAY_WINDOW as i128, 464);
        for n in 0..rounds {
            let q = 60_000 + jitter();
            servo.push(n * T, q, Intervals::TUNNEL);
            servo.integral = 0;
            let r = 60_000 + jitter();
            servo.push_reverse(n * T + 60_000_000, r);
            filter.push(i128::midpoint(q, r), true, false, at(n), Intervals::TUNNEL);
            if n >= start {
                sum += servo.offset(filter.mean_path_delay()).unwrap();
            }
        }
        let mean = sum / (rounds - start);
        // A median of 8 exchange means gives about −97 000 ns here.
        assert!(mean.abs() < 10_000, "mean offset_f {mean} ns");
    }

    /// A locked host-class clock's rate moves by at most [`RATE_STEP`] per
    /// slew. Acquisition and the hardware class are not limited.
    #[test]
    fn rate_step_caps_only_a_locked_host_clock() {
        const S: i128 = 1_000_000;
        // offset_f 400 µs: the host loop asks for −400 ppm (P) − 12.5 ppm
        // (I), the hardware loop for −800 ppm − 50 ppm, limited to −500.
        let slews = |tuning, locked| {
            let mut servo = Servo::new(tuning);
            [0; 2].map(|_| {
                servo
                    .slew(400_000, S, locked, Intervals::TUNNEL)
                    .map(|adjust| adjust.0)
            })
        };
        assert_eq!(
            slews(Tuning::HOST, true),
            [Some(-50_000_000), Some(-100_000_000)]
        );
        assert_eq!(slews(Tuning::HOST, false)[0], Some(-412_500_000));
        assert_eq!(slews(Tuning::HARDWARE, true)[0], Some(-500_000_000));
    }

    /// 02 section 7.2: one delayed Sync does not move `offset_f`.
    #[test]
    fn offset_filter_rejects_one_delayed_sync() {
        let mut servo = Servo::new(Tuning::HARDWARE);
        for n in 0..8 {
            let delayed = if n == 5 { 50_000 } else { 0 };
            servo.push(n * T, 1_000 + 300 + delayed, Intervals::TUNNEL);
        }
        assert_eq!(servo.offset(1_000), Some(300));
    }

    /// A clock that drifts at 200 ppm: the window estimate gives the
    /// integral term −200 ppm exactly, and a delayed Sync in each half does
    /// not change it.
    #[test]
    fn frequency_estimate_of_a_drifting_clock() {
        let drift_ppt: i128 = 200_000_000;
        let mut servo = Servo::new(Tuning::HARDWARE);
        for n in 0..8 {
            let delayed = if n == 1 || n == 6 { 30_000 } else { 0 };
            servo.push(
                n * T,
                500 + n * T * drift_ppt / PPT + delayed,
                Intervals::TUNNEL,
            );
        }
        assert!(servo.step().is_some());
        assert_eq!(servo.integral, -drift_ppt);
        assert!(!servo.is_full());
    }
}
