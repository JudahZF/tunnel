//! Set `ab-merge` (vectors/README.md section 3.9): the A/B merge (03
//! section 4, [AB-09], [AB-10]) with the deadline and lost rules of 02
//! section 9 ([TIME-43], [TIME-46], [TIME-47]).

use serde::Serialize;
use tunnel_core::media::{MergeArrival, MergeInput, ab_merge, pack_test_pattern};
use tunnel_core::types::{MediaTime, PacketTime, Path, PtpTimestamp, SampleRate};

use crate::format::{self, Hex, Of, Operation, Rendered, Vector, VectorFile};

const SET: &str = "ab-merge";

/// `merge`: one RX flow with the identity map and generation 0, fed the
/// copies in arrival order.
#[derive(Serialize)]
struct Merge {
    #[serde(serialize_with = "format::rate")]
    rate: SampleRate,
    #[serde(serialize_with = "format::packet_time")]
    packet_time: PacketTime,
    channels: u16,
    declared_latency: u32,
    start: u64,
    end: u64,
    arrivals: Vec<Arrival>,
}

/// One copy of a packet.
#[derive(Serialize)]
struct Arrival {
    #[serde(serialize_with = "format::path")]
    path: Path,
    timestamp: u64,
    arrival_ns: u64,
    payload_hex: Hex,
}

/// The `merge` output.
#[derive(Serialize)]
struct Merged {
    output_hex: Hex,
    counters: Counters,
}

/// The flow counters of 02 and 03.
#[derive(Serialize)]
struct Counters {
    received: u64,
    late: u64,
    lost: u64,
    duplicate: u64,
}

impl Operation for Merge {
    const OP: &'static str = "merge";
    type Output = Merged;

    fn run(&self) -> Merged {
        let arrivals: Vec<MergeArrival<'_>> = self
            .arrivals
            .iter()
            .map(|arrival| MergeArrival {
                path: arrival.path,
                timestamp: MediaTime(arrival.timestamp),
                arrival: PtpTimestamp::from_nanos(u128::from(arrival.arrival_ns))
                    .expect("vector arrivals are PTP times"),
                payload: &arrival.payload_hex.0,
            })
            .collect();
        let merged = ab_merge(&MergeInput {
            rate: self.rate,
            packet_time: self.packet_time,
            channels: self.channels,
            declared_latency: self.declared_latency,
            start: MediaTime(self.start),
            end: MediaTime(self.end),
            arrivals: &arrivals,
        })
        .expect("vector merges are in range");
        let counters = merged.counters;
        Merged {
            output_hex: Hex(merged.output),
            counters: Counters {
                received: counters.received,
                late: counters.late,
                lost: counters.lost,
                duplicate: counters.duplicate,
            },
        }
    }
}

/// When the copies of one slot arrive: nanoseconds after the packet is
/// complete at the sender, per path. `None`: that copy is lost.
#[derive(Clone, Copy)]
struct Plan {
    a: Option<i64>,
    b: Option<i64>,
}

/// A flow of `slots` packets from `start`, and the plan of each slot.
struct Flow {
    rate: SampleRate,
    packet_time: PacketTime,
    channels: u16,
    declared_latency: u32,
    start: u64,
    slots: u64,
}

impl Flow {
    /// 96 kHz, N = 3, 2 channels, the hardware-class default latency of 16
    /// samples, 10 packets from 1 s.
    const HARDWARE: Self = Self {
        rate: SampleRate::Hz96000,
        packet_time: PacketTime::N3,
        channels: 2,
        declared_latency: 16,
        start: 96_000,
        slots: 10,
    };

    fn instant_ns(&self, media: u64) -> i128 {
        let instant = MediaTime(media)
            .instant(self.rate)
            .expect("vector times are PTP times");
        i128::try_from(instant.as_nanos()).expect("PTP times fit in i128")
    }

    /// The deadline of slot `slot` minus its send time, in ns: a copy with
    /// a larger delay is late.
    fn budget_ns(&self, slot: u64) -> i64 {
        let t = self.start + slot * u64::from(self.packet_time.samples());
        let send = self.instant_ns(t + u64::from(self.packet_time.samples()));
        let deadline = self.instant_ns(t + u64::from(self.declared_latency));
        i64::try_from(deadline - send).expect("a short budget")
    }

    /// The copies of each slot, in slot order and path A first. A copy
    /// leaves when its last sample is in, at instant(t + N), and carries
    /// the test pattern of channels 0 to C − 1.
    fn merge(&self, plan: impl Fn(u64) -> Plan) -> Merge {
        let n = u64::from(self.packet_time.samples());
        let mut arrivals = Vec::new();
        for slot in 0..self.slots {
            let timestamp = self.start + slot * n;
            let mut payload = vec![0; self.packet_time.payload_len(self.channels)];
            let channels: Vec<u16> = (0..self.channels).collect();
            pack_test_pattern(
                self.packet_time,
                &channels,
                MediaTime(timestamp),
                &mut payload,
            )
            .expect("vector flows keep the frame rule");
            let sent = self.instant_ns(timestamp + n);
            let Plan { a, b } = plan(slot);
            for (path, delay) in [(Path::A, a), (Path::B, b)] {
                if let Some(delay) = delay {
                    arrivals.push(Arrival {
                        path,
                        timestamp,
                        arrival_ns: u64::try_from(sent + i128::from(delay))
                            .expect("arrivals are after the epoch"),
                        payload_hex: Hex(payload.clone()),
                    });
                }
            }
        }
        Merge {
            rate: self.rate,
            packet_time: self.packet_time,
            channels: self.channels,
            declared_latency: self.declared_latency,
            start: self.start,
            end: self.start + self.slots * n,
            arrivals,
        }
    }
}

/// Typical network delays of the two paths.
const A_NS: i64 = 20_000;
const B_NS: i64 = 30_000;

const fn both(a: i64, b: i64) -> Plan {
    Plan {
        a: Some(a),
        b: Some(b),
    }
}

/// The `ab-merge` file.
pub(crate) fn generate() -> Rendered {
    let hardware = Flow::HARDWARE;
    // About 13 samples at 96 kHz: 135.4 µs from send to deadline.
    let budget = |slot| hardware.budget_ns(slot);
    let host_48k = Flow {
        rate: SampleRate::Hz48000,
        packet_time: PacketTime::N12,
        channels: 4,
        declared_latency: 72,
        // Second 1790000000 at 48 kHz.
        start: 85_920_000_000_000,
        slots: 8,
    };

    let cases = [
        (
            "a-only",
            "Only path A delivers: every slot from A, no duplicates.",
            hardware.merge(|_| Plan {
                a: Some(A_NS),
                b: None,
            }),
        ),
        (
            "b-only",
            "Only path B delivers: every slot from B.",
            hardware.merge(|_| Plan {
                a: None,
                b: Some(B_NS),
            }),
        ),
        (
            "both-a-first",
            "Both paths deliver every slot, A first: each B copy is a duplicate (AB-10).",
            hardware.merge(|_| both(A_NS, B_NS)),
        ),
        (
            "both-b-first",
            "Both paths deliver every slot, B first: the first copy wins, whatever its path \
             (AB-09), and each A copy is a duplicate.",
            hardware.merge(|_| both(B_NS, A_NS)),
        ),
        (
            "alternate-losses",
            "Even slots are lost on A, odd slots on B: the merge fills every slot and nothing \
             is lost (AB-09).",
            hardware.merge(|slot| {
                if slot % 2 == 0 {
                    Plan {
                        a: None,
                        b: Some(B_NS),
                    }
                } else {
                    Plan {
                        a: Some(A_NS),
                        b: None,
                    }
                }
            }),
        ),
        (
            "late-copy-on-b",
            "The B copy of slot 4 arrives after its deadline: it counts late, not duplicate \
             (WIRE-28 steps 9 and 10), and A fills the slot.",
            hardware.merge(|slot| {
                both(
                    A_NS,
                    if slot == 4 {
                        budget(slot) + 5_000
                    } else {
                        B_NS
                    },
                )
            }),
        ),
        (
            "late-only-copy",
            "The only copy of slot 3 is late: the slot is presented as zeros (TIME-46) and \
             counts late, not lost (TIME-47).",
            hardware.merge(|slot| Plan {
                a: Some(if slot == 3 {
                    budget(slot) + 5_000
                } else {
                    A_NS
                }),
                b: None,
            }),
        ),
        (
            "copy-at-deadline",
            "The only copy of slot 2 arrives exactly at its deadline instant(t + L): it is in \
             time (WIRE-28 step 9) and comes before the presentation at that instant.",
            hardware.merge(|slot| Plan {
                a: Some(if slot == 2 { budget(slot) } else { A_NS }),
                b: None,
            }),
        ),
        (
            "copy-1-ns-late",
            "The only copy of slot 2 arrives 1 ns after its deadline: late, and the slot is \
             zeros.",
            hardware.merge(|slot| Plan {
                a: Some(if slot == 2 { budget(slot) + 1 } else { A_NS }),
                b: None,
            }),
        ),
        (
            "lost-on-both",
            "Slot 5 is lost on both paths: zeros, and lost 1 (TIME-47).",
            hardware.merge(|slot| {
                if slot == 5 {
                    Plan { a: None, b: None }
                } else {
                    both(A_NS, B_NS)
                }
            }),
        ),
        (
            "first-slots-lost-on-both",
            "Slots 0 and 1 are lost on both paths. Lost counting starts at the first accepted \
             copy (TIME-47), so they are zeros but not counted lost.",
            hardware.merge(|slot| {
                if slot < 2 {
                    Plan { a: None, b: None }
                } else {
                    both(A_NS, B_NS)
                }
            }),
        ),
        (
            "host-48k-reordered",
            "A host-class flow at 48 kHz (N = 12, 4 channels, latency 72) at second \
             1790000000. Path A jitters, so the A copy of slot 3 arrives after the A copy of \
             slot 4, and B loses slot 6.",
            host_48k.merge(|slot| match slot {
                3 => both(600_000, 700_000),
                4 => both(150_000, 400_000),
                6 => Plan {
                    a: Some(250_000),
                    b: None,
                },
                _ => both(250_000, 300_000),
            }),
        ),
    ];
    let vectors: Vec<Of<Merge>> = cases
        .into_iter()
        .map(|(name, description, merge)| Vector::new(format!("merge-{name}"), description, merge))
        .collect();

    VectorFile::new(SET, vectors).render()
}
