//! The latency budget model (08-network.md sections 6, 7 and 9).
//!
//! The model gives the worst-case one-way latency B of a hardware-class
//! flow, handoff to handoff. All arithmetic is exact: terms are whole
//! nanoseconds at 1 Gb/s, and B in samples is rounded up exactly.

use alloc::collections::BTreeMap;

use tunnel_types::{
    DeviceId, DeviceTable, FlowRx, LatencyClass, PacketTime, SampleRate, SystemConfig,
};

use crate::build::AssignedFlow;

/// Bytes on the wire per media frame beyond the payload: preamble and SFD
/// 8, Ethernet header 14, 802.1Q tag 4, IPv4 20, UDP 8, media header 16,
/// FCS 4, inter-frame gap 12 (08 section 6.1, term w).
pub const FRAME_OVERHEAD_BYTES: u64 = 86;
/// Wire time of one byte at the model's link rate of 1 Gb/s ([NET-05]).
pub const NANOS_PER_BYTE: u64 = 8;
/// `t_fab`: switch fabric latency per switch.
pub const FABRIC_NANOS: u64 = 2_800;
/// The best-effort frame already in transmission at each egress: 1542
/// bytes, so `t_blk` = 12.336 µs.
pub const BLOCKING_FRAME_BYTES: u64 = 1_542;
/// `t_link`: propagation per link (100 m of cable).
pub const LINK_NANOS: u64 = 500;
/// `m_rx`: receiver margin, including fixed processing at both ends.
pub const RECEIVER_MARGIN_NANOS: u64 = 5_000;
/// The path B sender skew of a hardware-class sender ([AB-06]).
pub const HARDWARE_SKEW_NANOS: u64 = 5_000;
/// The switch count h that the master check uses ([NET-21]).
pub const MASTER_CHECK_HOPS: u32 = 3;

/// Returns w: the bytes on the wire of one media frame with `channels`
/// channels at packet time N: 3 × N × C + 86.
pub fn frame_bytes(packet_time: PacketTime, channels: u16) -> u64 {
    3 * u64::from(packet_time.samples()) * u64::from(channels) + FRAME_OVERHEAD_BYTES
}

/// Returns t(w) in nanoseconds: 8 × w / link rate.
pub const fn wire_nanos(bytes: u64) -> u64 {
    bytes * NANOS_PER_BYTE
}

/// Returns `e_clk` in nanoseconds: 2 × the hardware-class accuracy bound A,
/// with or without transparent clocks (`system-config` key 7, [TIME-32]).
pub fn clock_error_nanos(transparent_clocks: bool) -> u64 {
    let bound = LatencyClass::Hardware.accuracy_bound(transparent_clocks);
    2 * u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX / 2)
}

/// Returns the hardware-class target in samples: the most samples under
/// 0.25 ms (23 at 96 kHz, 11 at 48 kHz) ([NET-22]).
pub const fn hardware_target(rate: SampleRate) -> u32 {
    rate.hz() / 4_000 - 1
}

/// The inputs of the budget formula for one flow, one receiver and one
/// path (08 section 6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetInput {
    /// R: the system rate.
    pub rate: SampleRate,
    /// N: the packet time of the flow.
    pub packet_time: PacketTime,
    /// h: switches on the path; 0 for a direct cable.
    pub hops: u32,
    /// w of this flow's frame. `t_f` = t(w).
    pub frame_bytes: u64,
    /// `T_tx` as bytes: every frame that the sender sends on the path at one
    /// packet boundary, this flow's frame included.
    pub sender_bytes: u64,
    /// E as bytes: the other frames that meet this frame at egress ports
    /// (section 7).
    pub convergence_bytes: u64,
    /// `system-config` key 7: gives `e_clk`.
    pub transparent_clocks: bool,
    /// Sender skew added on path B ([AB-06], [AB-13]); 0 on path A.
    pub skew_nanos: u64,
}

/// The result of the budget formula.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// `B_µs` before rounding, in nanoseconds.
    pub nanos: u64,
    /// B: `B_µs` × R / 10^6 rounded up to whole samples.
    pub samples: u32,
}

/// Computes the budget of 08 section 6.2:
///
/// ```text
/// B_µs = P + T_tx + h × (t_f + t_fab + t_blk) + (h + 1) × t_link + E + e_clk + m_rx
/// B    = ⌈B_µs × R / 10^6⌉ samples
/// ```
///
/// plus the path B sender skew of [NET-21]. P = N / R is exactly N
/// samples, so B = N + ⌈(`B_µs` − P) × R / 10^6⌉ with integer arithmetic.
/// P in nanoseconds is exact because every packet time is a multiple of 3.
pub fn budget(input: &BudgetInput) -> Budget {
    let hops = u64::from(input.hops);
    let per_hop = wire_nanos(input.frame_bytes) + FABRIC_NANOS + wire_nanos(BLOCKING_FRAME_BYTES);
    let rest = wire_nanos(input.sender_bytes)
        + hops * per_hop
        + (hops + 1) * LINK_NANOS
        + wire_nanos(input.convergence_bytes)
        + clock_error_nanos(input.transparent_clocks)
        + RECEIVER_MARGIN_NANOS
        + input.skew_nanos;
    let n = u64::from(input.packet_time.samples());
    let rate = u64::from(input.rate.hz());
    let packetization = n * 1_000_000_000 / rate;
    let samples = u128::from(n) + (u128::from(rest) * u128::from(rate)).div_ceil(1_000_000_000);
    Budget {
        nanos: packetization + rest,
        samples: u32::try_from(samples).unwrap_or(u32::MAX),
    }
}

/// The frame of an RX half: w from its packet time and channel count.
fn rx_frame(rx: &FlowRx) -> u64 {
    frame_bytes(rx.packet_time, rx.channel_count)
}

/// Returns true when the flow of an RX half also runs on path B. A
/// multicast half says so with its path B group; a unicast half needs the
/// sender's TX half.
fn rx_on_b(rx: &FlowRx, tables: &BTreeMap<DeviceId, DeviceTable>) -> bool {
    rx.group_b.is_some()
        || tables
            .get(&rx.sender)
            .and_then(|t| t.tx.iter().find(|tx| tx.id == rx.id))
            .is_some_and(|tx| tx.ab)
}

/// The master check of [NET-21] (08 section 9).
///
/// For each hardware-class flow in `flows` (the flows that the transaction
/// builds or changes), computes B for each receiver and each path of the
/// flow with:
///
/// - h = 3 ([`MASTER_CHECK_HOPS`]);
/// - `e_clk` from `system-config` key 7;
/// - `T_tx` from the sender's TX halves on that path in `tables`: one frame
///   per (TX flow, destination);
/// - E = `E_rx` from the receiver's other RX halves on that path ([NET-20]);
/// - on path B, the hardware sender skew of [AB-06].
///
/// `tables` holds the result table of every device in the transaction.
/// Returns the largest B, or `None` when no hardware-class flow is checked.
pub fn largest_budget<'a>(
    flows: impl IntoIterator<Item = &'a AssignedFlow>,
    tables: &BTreeMap<DeviceId, DeviceTable>,
    config: &SystemConfig,
    rate: SampleRate,
) -> Option<u32> {
    let mut largest = None;
    for assigned in flows {
        let flow = &assigned.flow;
        if flow.class != LatencyClass::Hardware {
            continue;
        }
        let channels = u16::try_from(flow.channels.len()).unwrap_or(u16::MAX);
        let own_frame = frame_bytes(flow.packet_time, channels);
        let paths: &[bool] = if flow.ab { &[false, true] } else { &[false] };
        for &path_b in paths {
            let sender_bytes = tables.get(&flow.sender).map_or(own_frame, |t| {
                t.tx.iter()
                    .filter(|tx| !path_b || tx.ab)
                    .map(|tx| {
                        let channels = u16::try_from(tx.channels.len()).unwrap_or(u16::MAX);
                        let copies = u64::try_from(tx.destinations.len()).unwrap_or(u64::MAX);
                        frame_bytes(tx.packet_time, channels).saturating_mul(copies)
                    })
                    .sum()
            });
            for receiver in &flow.receivers {
                let convergence_bytes = tables.get(&receiver.device).map_or(0, |t| {
                    t.rx.iter()
                        .filter(|rx| rx.id != assigned.id && (!path_b || rx_on_b(rx, tables)))
                        .map(rx_frame)
                        .sum()
                });
                let b = budget(&BudgetInput {
                    rate,
                    packet_time: flow.packet_time,
                    hops: MASTER_CHECK_HOPS,
                    frame_bytes: own_frame,
                    sender_bytes,
                    convergence_bytes,
                    transparent_clocks: config.transparent_clocks,
                    skew_nanos: if path_b { HARDWARE_SKEW_NANOS } else { 0 },
                });
                largest = largest.max(Some(b.samples));
            }
        }
    }
    largest
}

/// Returns the [NET-21] value for `TxnReply` key 2: the largest B when it is
/// above the system's hardware-class latency (`txn-reply` key 2).
pub fn reported_budget(largest: Option<u32>, config: &SystemConfig) -> Option<u32> {
    largest.filter(|b| *b > config.latency_hardware)
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    const RATES: [SampleRate; 2] = [SampleRate::Hz96000, SampleRate::Hz48000];
    const PATHS: [u32; 4] = [0, 1, 3, 7];
    const NS: [PacketTime; 3] = [PacketTime::N3, PacketTime::N6, PacketTime::N12];

    /// 128 channels from one sender, split evenly into the fewest flows
    /// that the frame rule allows (08 section 6.3). Returns (w of this
    /// flow, `T_tx` bytes).
    fn even_split(packet_time: PacketTime) -> (u64, u64) {
        let max = packet_time.max_channels();
        let flows = 128u16.div_ceil(max);
        let (small, extra) = (128 / flows, 128 % flows);
        let sizes: Vec<u16> = (0..flows).map(|i| small + u16::from(i < extra)).collect();
        let own = frame_bytes(packet_time, sizes[0]);
        (
            own,
            sizes.iter().map(|c| frame_bytes(packet_time, *c)).sum(),
        )
    }

    fn table_budget(rate: SampleRate, packet_time: PacketTime, hops: u32, tc: bool) -> Budget {
        let (frame_bytes, sender_bytes) = even_split(packet_time);
        budget(&BudgetInput {
            rate,
            packet_time,
            hops,
            frame_bytes,
            sender_bytes,
            convergence_bytes: 0,
            transparent_clocks: tc,
            skew_nanos: 0,
        })
    }

    /// 08 section 6.1 term values and the 6.2 worked example.
    #[test]
    fn worked_example() {
        assert_eq!(frame_bytes(PacketTime::N3, 128), 1_238);
        assert_eq!(wire_nanos(1_238), 9_904);
        assert_eq!(wire_nanos(BLOCKING_FRAME_BYTES), 12_336);
        assert_eq!(clock_error_nanos(true), 1_000);
        assert_eq!(clock_error_nanos(false), 10_000);
        assert_eq!(
            table_budget(SampleRate::Hz96000, PacketTime::N3, 3, true),
            Budget {
                nanos: 124_274,
                samples: 12
            }
        );
    }

    /// 08 section 6.3: both budget tables, and the model values before
    /// rounding (to 0.01 µs).
    #[test]
    fn budget_tables() {
        let samples: [[[u32; 3]; 4]; 2] = [
            [[5, 9, 17], [8, 11, 19], [12, 16, 24], [22, 26, 34]],
            [[4, 8, 15], [6, 9, 16], [8, 11, 18], [13, 16, 23]],
        ];
        let micros: [[[u32; 3]; 4]; 2] = [
            [
                [52, 94, 177],
                [83, 115, 198],
                [125, 167, 250],
                [229, 271, 354],
            ],
            [
                [83, 167, 313],
                [125, 188, 333],
                [167, 229, 375],
                [271, 333, 479],
            ],
        ];
        let model_96k: [[u64; 3]; 4] = [
            [4_765, 8_881, 17_112],
            [7_319, 11_435, 19_666],
            [12_427, 16_543, 24_774],
            [22_643, 26_759, 34_990],
        ];
        for (r, rate) in RATES.into_iter().enumerate() {
            for (p, hops) in PATHS.into_iter().enumerate() {
                for (n, packet_time) in NS.into_iter().enumerate() {
                    let b = table_budget(rate, packet_time, hops, true);
                    assert_eq!(
                        b.samples, samples[r][p][n],
                        "{rate:?} h={hops} {packet_time:?}"
                    );
                    // B in µs, rounded half up.
                    let hz = u64::from(rate.hz());
                    let us = (2 * u64::from(b.samples) * 1_000_000 + hz) / (2 * hz);
                    assert_eq!(us, u64::from(micros[r][p][n]));
                    if rate == SampleRate::Hz96000 {
                        assert_eq!((b.nanos + 5) / 10, model_96k[p][n]);
                    }
                }
            }
        }
        assert_eq!(hardware_target(SampleRate::Hz96000), 23);
        assert_eq!(hardware_target(SampleRate::Hz48000), 11);
    }

    /// 08 section 6.3: without transparent clocks, `e_clk` = 10 µs adds 9 µs.
    /// At 96 kHz with N = 3 the four paths give 6, 8, 13 and 23 samples.
    #[test]
    fn without_transparent_clocks() {
        let with: Vec<u64> = PATHS
            .iter()
            .map(|h| table_budget(SampleRate::Hz96000, PacketTime::N3, *h, true).nanos)
            .collect();
        let without: Vec<Budget> = PATHS
            .iter()
            .map(|h| table_budget(SampleRate::Hz96000, PacketTime::N3, *h, false))
            .collect();
        assert_eq!(
            without.iter().map(|b| b.samples).collect::<Vec<_>>(),
            [6, 8, 13, 23]
        );
        for (w, wo) in with.iter().zip(&without) {
            assert_eq!(wo.nanos - w, 9_000);
        }
    }

    /// The largest switch count for which B ≤ `limit`, or `None` when even
    /// a direct cable does not fit.
    fn hop_limit(rate: SampleRate, packet_time: PacketTime, limit: u32, tc: bool) -> Option<u32> {
        (0..64)
            .take_while(|h| table_budget(rate, packet_time, *h, tc).samples <= limit)
            .last()
    }

    /// 08 section 8: hop limits per packet time, with and without
    /// transparent clocks (the two changes that section 6.3 lists).
    #[test]
    fn hop_limits() {
        use PacketTime::{N3, N6, N12, N24};
        let cases = [
            (SampleRate::Hz96000, N3, Some(4), Some(7)),
            (SampleRate::Hz96000, N6, Some(3), Some(5)),
            (SampleRate::Hz96000, N12, None, Some(2)),
            (SampleRate::Hz96000, N24, None, None),
            (SampleRate::Hz48000, N3, Some(3), Some(5)),
            (SampleRate::Hz48000, N6, Some(0), Some(3)),
            (SampleRate::Hz48000, N12, None, None),
            (SampleRate::Hz48000, N24, None, None),
        ];
        for (rate, n, default_fit, target_fit) in cases {
            let latency = SystemConfig::defaults(rate).latency_hardware;
            let target = hardware_target(rate);
            assert_eq!(
                hop_limit(rate, n, latency, true),
                default_fit,
                "{rate:?} {n:?}"
            );
            assert_eq!(
                hop_limit(rate, n, target, true),
                target_fit,
                "{rate:?} {n:?}"
            );
            let (default_no_tc, target_no_tc) = match (rate, n) {
                (SampleRate::Hz96000, N6) => (Some(2), target_fit),
                (SampleRate::Hz48000, N6) => (default_fit, Some(2)),
                _ => (default_fit, target_fit),
            };
            assert_eq!(
                hop_limit(rate, n, latency, false),
                default_no_tc,
                "{rate:?} {n:?}"
            );
            assert_eq!(
                hop_limit(rate, n, target, false),
                target_no_tc,
                "{rate:?} {n:?}"
            );
        }
    }

    /// 08 section 7: each other frame at the receiver's egress adds its
    /// wire time. The informative bound: 128 channels at N = 3 in 32 flows
    /// is 3904 bytes per period (`E_rx` ≤ 31.2 µs), and B stays within 16
    /// samples at 3 switches.
    #[test]
    fn egress_convergence() {
        let base = table_budget(SampleRate::Hz96000, PacketTime::N3, 3, true);
        let other = frame_bytes(PacketTime::N3, 128);
        let converged = budget(&BudgetInput {
            convergence_bytes: other,
            ..input_96k_n3()
        });
        assert_eq!(converged.nanos - base.nanos, wire_nanos(1_238));

        assert_eq!(1_152 + FRAME_OVERHEAD_BYTES * 32, 3_904);
        assert_eq!(wire_nanos(3_904), 31_232);
        let bound = budget(&BudgetInput {
            convergence_bytes: 3_904,
            ..input_96k_n3()
        });
        assert!(bound.samples <= 16);
    }

    fn input_96k_n3() -> BudgetInput {
        BudgetInput {
            rate: SampleRate::Hz96000,
            packet_time: PacketTime::N3,
            hops: 3,
            frame_bytes: 1_238,
            sender_bytes: 1_238,
            convergence_bytes: 0,
            transparent_clocks: true,
            skew_nanos: 0,
        }
    }
}
