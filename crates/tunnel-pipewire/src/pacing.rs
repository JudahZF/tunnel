//! When the card starts each graph cycle, and which media times it covers.
//!
//! Cycle k covers the capture block from media time m to m + Q − 1, where Q
//! is the quantum. It is due when media time reaches m + Q: the network
//! thread presents each sample up to B − 1 samples before its presentation
//! time (09 section 4.6), so by then the whole block is in the capture ring.
//! The next cycle covers m + Q to m + 2Q − 1. So the graph runs at the
//! Tunnel media rate: the card's clock follows Tunnel time and needs no
//! sample rate conversion.

use std::time::Duration;

use tunnel_host::ptp_clock::ClockMapping;
use tunnel_types::{Instant, MediaTime, SampleRate};

/// How long the pacer waits while the PTP clock is not valid.
const RETRY: Duration = Duration::from_millis(10);

/// One graph cycle that the card starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Cycle {
    /// The media time of the cycle's first capture frame: the graph
    /// position.
    pub block: MediaTime,
    /// The frames in the cycle: the quantum.
    pub frames: u32,
    /// When the cycle is due, on the host clock.
    pub due: Instant,
    /// When the next cycle is due.
    pub next: Instant,
    /// The rate of media time against the host clock: 1 plus the PTP
    /// frequency correction.
    pub rate_diff: f64,
    /// True for the first cycle of a new timeline.
    pub resync: bool,
}

/// What the pacer does now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Step {
    /// Start this cycle now, then wait until `cycle.next`.
    Run(Cycle),
    /// Start nothing; ask again at this time.
    Wait(Instant),
}

/// The card's timeline: the next block, on the PTP timescale that it was
/// made on.
#[derive(Debug)]
pub(crate) struct Pacer {
    quantum: u32,
    rate: SampleRate,
    next: Option<Next>,
}

#[derive(Clone, Copy, Debug)]
struct Next {
    block: MediaTime,
    /// `ClockMapping::steps` when the block was planned.
    steps: u32,
}

impl Pacer {
    /// A pacer with no timeline yet: its first step starts one.
    pub(crate) const fn new(quantum: u32, rate: SampleRate) -> Self {
        Self {
            quantum,
            rate,
            next: None,
        }
    }

    /// The step at host time `now` with PTP clock `mapping`.
    ///
    /// The timeline starts again (`resync`) when the clock was not valid,
    /// when the PTP timescale stepped ([TIME-36]), or when the next block
    /// is more than a whole cycle late: the new first block is the one that
    /// just completed.
    pub(crate) fn step(&mut self, mapping: &ClockMapping, now: Instant) -> Step {
        let retry = Step::Wait(now.saturating_add(RETRY));
        let quantum = u64::from(self.quantum);
        let media = mapping.media(now, self.rate).filter(|_| mapping.valid);
        let Some(media) = media else {
            self.next = None;
            return retry;
        };
        let planned = self
            .next
            .filter(|next| next.steps == mapping.steps)
            .map(|next| next.block)
            .filter(|block| media.0 < block.0.saturating_add(2 * quantum));
        let (block, resync) = match planned {
            Some(block) if media.0 < block.0.saturating_add(quantum) => {
                return self.at(block, quantum, mapping).map_or(retry, Step::Wait);
            }
            Some(block) => (block, false),
            None => (MediaTime(media.0.saturating_sub(quantum)), true),
        };
        let next = MediaTime(block.0.saturating_add(quantum));
        let (Some(due), Some(after)) = (
            self.at(block, quantum, mapping),
            self.at(next, quantum, mapping),
        ) else {
            self.next = None;
            return retry;
        };
        self.next = Some(Next {
            block: next,
            steps: mapping.steps,
        });
        #[expect(
            clippy::cast_precision_loss,
            reason = "a frequency correction is far below 2^52 parts per trillion"
        )]
        let correction = mapping.rate_ppt as f64 * 1e-12;
        Step::Run(Cycle {
            block,
            frames: self.quantum,
            due,
            next: after,
            rate_diff: 1.0 + correction,
            resync,
        })
    }

    /// When the block that starts at `block` is due: when media time
    /// reaches its end.
    fn at(&self, block: MediaTime, quantum: u64, mapping: &ClockMapping) -> Option<Instant> {
        mapping.mono_at(MediaTime(block.0.checked_add(quantum)?), self.rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: SampleRate = SampleRate::Hz96000;
    const QUANTUM: u32 = 96;

    /// PTP time equals host time plus 10 s: media time 960 000 at host
    /// time 0.
    fn mapping(steps: u32) -> ClockMapping {
        ClockMapping {
            mono: Instant::ZERO,
            ptp_nanos: 10_000_000_000,
            rate_ppt: 0,
            valid: true,
            steps,
        }
    }

    /// The earliest host time of media time `media`, as `mono_at` gives it.
    fn host(media: u64) -> Instant {
        Instant::from_nanos((media * 1_000_000_000).div_ceil(u64::from(RATE.hz())) - 10_000_000_000)
    }

    fn run(step: Step) -> Cycle {
        match step {
            Step::Run(cycle) => cycle,
            Step::Wait(at) => panic!("waits until {at:?}"),
        }
    }

    /// The first step starts at the block that just completed; each next
    /// block follows on, and is due when media time reaches its end.
    #[test]
    fn blocks_follow_on_at_the_media_rate() {
        let mut pacer = Pacer::new(QUANTUM, RATE);
        let first = run(pacer.step(&mapping(0), host(960_050)));
        assert_eq!((first.block, first.resync), (MediaTime(959_954), true));
        assert_eq!((first.due, first.next), (host(960_050), host(960_146)));

        assert_eq!(
            pacer.step(&mapping(0), host(960_100)),
            Step::Wait(host(960_146))
        );
        let second = run(pacer.step(&mapping(0), host(960_146)));
        assert_eq!((second.block, second.resync), (MediaTime(960_050), false));
        assert_eq!(second.next, host(960_242));
    }

    /// A step of the PTP timescale, a late pacer or a clock that is not
    /// valid starts a new timeline.
    #[test]
    fn resyncs() {
        let mut pacer = Pacer::new(QUANTUM, RATE);
        run(pacer.step(&mapping(0), host(960_000)));

        let stepped = run(pacer.step(&mapping(1), host(960_096)));
        assert_eq!((stepped.block, stepped.resync), (MediaTime(960_000), true));

        // Due at 960 192; at 960 288 the next block is complete too.
        let late = run(pacer.step(&mapping(1), host(960_300)));
        assert_eq!((late.block, late.resync), (MediaTime(960_204), true));

        let invalid = ClockMapping {
            valid: false,
            ..mapping(1)
        };
        assert!(matches!(pacer.step(&invalid, host(960_396)), Step::Wait(_)));
        assert!(run(pacer.step(&mapping(1), host(960_500))).resync);
    }

    /// The rate difference is the PTP frequency correction.
    #[test]
    fn rate_diff_is_the_ptp_correction() {
        let mapping = ClockMapping {
            rate_ppt: 25_000_000,
            ..mapping(0)
        };
        let cycle = run(Pacer::new(QUANTUM, RATE).step(&mapping, host(960_000)));
        assert!((cycle.rate_diff - 1.000_025).abs() < 1e-12);
    }
}
