//! The `merge` operation of the `ab-merge` vector set (vectors/README.md
//! section 3.9), run on a [`Receiver`].

use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use tunnel_types::constants::{BYTES_PER_SAMPLE, MAX_MEDIA_PAYLOAD, MEDIA_HEADER_LEN};
use tunnel_types::{
    ChannelRef, DeviceId, EndpointId, FlowId, FlowRx, Generation, MediaTime, PacketTime, Path,
    PtpTimestamp, RxMap, SampleRate, TimeError,
};

use crate::header::MediaHeader;
use crate::layout::FlowError;
use crate::rx::{Arrival, FlowCounters, InternalTime, Receiver, RxFlow};
use crate::sample::Sample;

/// The receive buffer of the `merge` operation, in samples per channel.
/// Far above the latencies of [PROF-05]; it bounds the memory that one
/// vector can ask for.
pub const MERGE_BUFFER_LIMIT: u32 = 1 << 16;

/// One copy in an `ab-merge` vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeArrival<'a> {
    /// The path bit and the interface path of the copy.
    pub path: Path,
    /// The media timestamp.
    pub timestamp: MediaTime,
    /// The arrival time (`arrival_ns`).
    pub arrival: PtpTimestamp,
    /// The payload after the 16-byte header (`payload_hex`).
    pub payload: &'a [u8],
}

/// The inputs of the `merge` operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeInput<'a> {
    /// The system rate.
    pub rate: SampleRate,
    /// The flow's packet time N.
    pub packet_time: PacketTime,
    /// The flow's channel count C.
    pub channels: u16,
    /// The declared latency L in samples.
    pub declared_latency: u32,
    /// The first flow sample of the output.
    pub start: MediaTime,
    /// The flow sample after the last one of the output.
    pub end: MediaTime,
    /// The copies, in any order.
    pub arrivals: &'a [MergeArrival<'a>],
}

/// The outputs of the `merge` operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeOutput {
    /// The presented samples of flow samples `start` to `end` − 1, in
    /// payload format: 24-bit big-endian, sample-major, C positions per
    /// sample (`output_hex`).
    pub output: Vec<u8>,
    /// The flow counters. `received`, `late`, `lost` and `duplicate` are
    /// the vector's `counters`.
    pub counters: FlowCounters,
}

/// Why a `merge` input cannot run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MergeError {
    /// The channel count breaks the frame rule.
    #[error(transparent)]
    Flow(#[from] FlowError),
    /// A presentation or deadline time is outside the PTP range.
    #[error(transparent)]
    Time(#[from] TimeError),
    /// `end` is before `start`, or the output does not fit in memory.
    #[error("the media time range is empty or too large")]
    Range,
}

/// Runs the `merge` operation: one RX flow with the identity map
/// (position p to sink channel p) and D = 0, so the deadline is
/// instant(timestamp + L) as the vector set defines.
///
/// The copies are fed in arrival order, and flow sample t is presented at
/// instant(t + L). At equal times a copy comes first, because a copy that
/// arrives at its deadline is in time. At the end, time moves to
/// instant(`end` + 2 × L), so every slot before `end` has its lost decision
/// ([TIME-47]) and no later slot has one: the lost decisions never run past
/// that time, also for a copy that arrives after it.
///
/// Here `start` and `end` name flow samples (media timestamps), not
/// presentation times: the output row of sample t is what the receiver
/// presents at t + L.
///
/// # Errors
///
/// [`MergeError::Flow`] for a channel count outside the frame rule or
/// L + 2 × N above [`MERGE_BUFFER_LIMIT`],
/// [`MergeError::Time`] for times outside the PTP range, and
/// [`MergeError::Range`] when `end` is before `start`.
pub fn ab_merge(input: &MergeInput<'_>) -> Result<MergeOutput, MergeError> {
    let channels = usize::from(input.channels);
    let frames = usize::try_from(
        input
            .end
            .0
            .checked_sub(input.start.0)
            .ok_or(MergeError::Range)?,
    )
    .map_err(|_| MergeError::Range)?;
    let latency = u64::from(input.declared_latency);

    let flow = FlowRx {
        id: FlowId::MIN,
        generation: Generation(0),
        packet_time: input.packet_time,
        channel_count: input.channels,
        map: (0..input.channels)
            .map(|position| RxMap {
                position,
                sink: ChannelRef {
                    endpoint: EndpointId([0; 16]),
                    channel: position,
                },
            })
            .collect(),
        declared_latency: input.declared_latency,
        sender: DeviceId([0; 8]),
        group_a: None,
        group_b: None,
        protect: None,
    };
    let mut receiver = Receiver::new(
        input.rate,
        InternalTime::Hardware(Duration::ZERO),
        MERGE_BUFFER_LIMIT,
    );
    receiver.commit(&flow, MediaTime(0))?;

    let finish = input
        .end
        .checked_add(2 * latency)
        .ok_or(TimeError::MediaTimeOverflow)?
        .instant(input.rate)?;
    let mut arrivals: Vec<&MergeArrival<'_>> = input.arrivals.iter().collect();
    arrivals.sort_by_key(|arrival| arrival.arrival);
    let mut arrivals = arrivals.into_iter().peekable();
    let mut datagram = Vec::with_capacity(MEDIA_HEADER_LEN + MAX_MEDIA_PAYLOAD);
    let mut feed = |receiver: &mut Receiver, copy: &MergeArrival<'_>| {
        let header = MediaHeader {
            path: copy.path,
            generation: Generation(0),
            flow: FlowId::MIN,
            timestamp: copy.timestamp,
        };
        datagram.clear();
        datagram.extend_from_slice(&header.encode());
        datagram.extend_from_slice(copy.payload);
        receiver.advance(copy.arrival.min(finish));
        receiver.receive(
            &datagram,
            &Arrival {
                time: copy.arrival,
                interface: copy.path,
                dscp: None,
            },
        );
    };

    let mut samples = vec![Sample::ZERO; frames.checked_mul(channels).ok_or(MergeError::Range)?];
    for (row, time) in samples.chunks_exact_mut(channels).zip(input.start.0..) {
        let presentation = MediaTime(time)
            .checked_add(latency)
            .ok_or(TimeError::MediaTimeOverflow)?;
        let at = presentation.instant(input.rate)?;
        while let Some(copy) = arrivals.next_if(|copy| copy.arrival <= at) {
            feed(&mut receiver, copy);
        }
        receiver.advance(at);
        receiver.present(presentation, |sink, sample| {
            if let Some(slot) = row.get_mut(usize::from(sink.channel)) {
                *slot = sample;
            }
        });
    }
    for copy in arrivals {
        feed(&mut receiver, copy);
    }
    receiver.advance(finish);

    let mut output = vec![0; samples.len() * BYTES_PER_SAMPLE];
    for (word, sample) in output
        .as_chunks_mut::<BYTES_PER_SAMPLE>()
        .0
        .iter_mut()
        .zip(&samples)
    {
        *word = sample.to_be_bytes();
    }
    let counters = receiver
        .flow(FlowId::MIN)
        .map(RxFlow::counters)
        .unwrap_or_default();
    Ok(MergeOutput { output, counters })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::pack_test_pattern;

    const RATE: SampleRate = SampleRate::Hz96000;
    const N: PacketTime = PacketTime::N3;
    const C: u16 = 2;
    const L: u32 = 16;
    /// The first slot: 1 s.
    const START: u64 = 96_000;
    const SLOTS: u64 = 10;
    const PATH_A_NS: i64 = 20_000;
    const PATH_B_NS: i64 = 30_000;
    /// Later than the 16 − 3 samples (135 µs) between send and deadline.
    const LATE_NS: i64 = 140_000;

    /// One slot of a scenario: the network delay of each path, or `None`
    /// when that copy is lost.
    type Plan = (Option<i64>, Option<i64>);

    struct Scenario {
        payloads: Vec<Vec<u8>>,
        copies: Vec<(Path, u64, PtpTimestamp)>,
    }

    /// Builds the copies of each slot. A copy leaves at instant(t + N),
    /// when its last sample is in, and arrives after its path's delay.
    fn scenario(plan: impl Fn(u64) -> Plan) -> Scenario {
        let mut payloads = Vec::new();
        let mut copies = Vec::new();
        for slot in 0..SLOTS {
            let timestamp = START + slot * 3;
            let mut payload = vec![0; N.payload_len(C)];
            pack_test_pattern(N, &[0, 1], MediaTime(timestamp), &mut payload).unwrap();
            payloads.push(payload);
            let sent = MediaTime(timestamp + 3).instant(RATE).unwrap().as_nanos();
            let (a, b) = plan(slot);
            for (path, delay) in [(Path::A, a), (Path::B, b)] {
                if let Some(delay) = delay {
                    let arrival = PtpTimestamp::from_nanos(
                        sent.checked_add_signed(i128::from(delay)).unwrap(),
                    )
                    .unwrap();
                    copies.push((path, timestamp, arrival));
                }
            }
        }
        Scenario { payloads, copies }
    }

    fn run(scenario: &Scenario) -> MergeOutput {
        let arrivals: Vec<MergeArrival<'_>> = scenario
            .copies
            .iter()
            .map(|&(path, timestamp, arrival)| MergeArrival {
                path,
                timestamp: MediaTime(timestamp),
                arrival,
                payload: &scenario.payloads[usize::try_from((timestamp - START) / 3).unwrap()],
            })
            .collect();
        ab_merge(&MergeInput {
            rate: RATE,
            packet_time: N,
            channels: C,
            declared_latency: L,
            start: MediaTime(START),
            end: MediaTime(START + SLOTS * 3),
            arrivals: &arrivals,
        })
        .unwrap()
    }

    /// The expected output: the test pattern, with zeros in `lost` slots.
    fn expected_output(lost: &[u64]) -> Vec<u8> {
        let mut output = Vec::new();
        for slot in 0..SLOTS {
            let mut payload = vec![0; N.payload_len(C)];
            if !lost.contains(&slot) {
                pack_test_pattern(N, &[0, 1], MediaTime(START + slot * 3), &mut payload).unwrap();
            }
            output.extend_from_slice(&payload);
        }
        output
    }

    /// (received, late, lost, duplicate).
    type Counts = (u64, u64, u64, u64);

    /// A named plan, its lost slots and its counts.
    type Case<'a> = (&'a str, &'a dyn Fn(u64) -> Plan, &'a [u64], Counts);

    fn counts(output: &MergeOutput) -> Counts {
        let c = output.counters;
        (c.received, c.late, c.lost, c.duplicate)
    }

    /// The "must include" cases of the `ab-merge` set (vectors/README.md
    /// section 3.9), checked against [AB-09], [AB-10] and [TIME-47].
    #[test]
    fn must_include_cases() {
        let cases: [Case<'_>; 6] = [
            ("a-only", &|_| (Some(PATH_A_NS), None), &[], (10, 0, 0, 0)),
            ("b-only", &|_| (None, Some(PATH_B_NS)), &[], (10, 0, 0, 0)),
            (
                "both-b-first",
                &|_| (Some(PATH_B_NS), Some(PATH_A_NS)),
                &[],
                (10, 0, 0, 10),
            ),
            (
                "alternate-losses",
                &|slot| {
                    if slot % 2 == 0 {
                        (None, Some(PATH_B_NS))
                    } else {
                        (Some(PATH_A_NS), None)
                    }
                },
                &[],
                (10, 0, 0, 0),
            ),
            (
                "late-on-b",
                &|slot| {
                    (
                        Some(PATH_A_NS),
                        Some(if slot == 4 { LATE_NS } else { PATH_B_NS }),
                    )
                },
                &[],
                (10, 1, 0, 9),
            ),
            (
                "lost-on-both",
                &|slot| {
                    if slot == 5 {
                        (None, None)
                    } else {
                        (Some(PATH_A_NS), Some(PATH_B_NS))
                    }
                },
                &[5],
                (9, 0, 1, 9),
            ),
        ];
        for (name, plan, lost, expected) in cases {
            let output = run(&scenario(plan));
            assert_eq!(output.output, expected_output(lost), "{name}");
            assert_eq!(counts(&output), expected, "{name}");
        }
    }

    /// vectors/README.md section 3.9 step 3: a copy that arrives long after
    /// the run is late, and gives no lost decision to slots at or after
    /// `end`.
    #[test]
    fn straggler_after_the_run_is_only_late() {
        let mut scenario = scenario(|_| (Some(PATH_A_NS), None));
        let straggler = MediaTime(START + 1_000).instant(RATE).unwrap();
        scenario.copies.push((Path::B, START, straggler));
        let output = run(&scenario);
        assert_eq!(output.output, expected_output(&[]));
        assert_eq!(counts(&output), (10, 1, 0, 0));
    }

    /// The only copy of a slot is late: zeros, counted late and not lost
    /// ([TIME-46], [TIME-47]).
    #[test]
    fn late_only_slot_is_zero() {
        let output = run(&scenario(|slot| {
            (Some(if slot == 3 { LATE_NS } else { PATH_A_NS }), None)
        }));
        assert_eq!(output.output, expected_output(&[3]));
        assert_eq!(counts(&output), (9, 1, 0, 0));
    }
}
