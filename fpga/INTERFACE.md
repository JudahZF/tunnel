# Tunnel FPGA media test target · interface v0

The media engine starts at the Tunnel UDP payload boundary. The separate
`net/` adapter validates post-MAC Ethernet, IPv4, fragmentation and nonzero UDP
checksums. The MAC must validate FCS before that adapter publishes a packet.
The separate `clock/` actuator applies PS clock actions and provides media
sample enables. These modules have their own contracts; connecting them does
not supply a MAC, PHY, PS servo, DMA driver or mixer.

One synchronous clock. All valid/ready transfers occur on its rising edge.
Sources hold data and metadata stable while valid is high and ready is low.
Active-high synchronous `rst` clears configuration, queued data and counters.
`clock_step` discards RX staging, retained media, pending capture and both TX
banks. It retains configuration and cumulative counters. Both signals suppress
stream transfers while asserted. Flush upstream queues on the same boundary.
All time inputs use the same externally supplied PTP/media timeline. The first
physical endpoint test must supply a disciplined clock and valid packet timestamps;
the PS-controlled logic test may inject a synthetic timeline.

Top module: `tunnel_media_engine`. Compile-time parameters:
`CHANNELS=2`, `PACKET_SAMPLES=3`, `LATENCY_SAMPLES=16`, `RATE_HZ=96000`,
`RING_SLOTS=16`, `INTERNAL_DELAY_NS=0` (unsigned 64-bit nanoseconds). Packet samples are 3/6/12/24, channels obey the frame rule,
latency is at least 2N, and storage is sufficient for the retained loss decisions.
The default is N=3, C=2, L=16. The differential suite uses 18 profiles, including
all official packing layouts, C128, both rates and nonzero internal delay.

Ports (directions relative to the engine):

| Group | Inputs | Outputs |
| --- | --- | --- |
| Clock | `clk`, `rst`, `clock_step`, `time_valid`, `now_ns[79:0]` | — |
| Configuration | `cfg_valid`, `cfg_flow_id[31:0]`, `cfg_generation[15:0]`, `cfg_activate[63:0]` | `cfg_ready`, `cfg_error` |
| RX UDP payload | `rx_valid`, `rx_data[7:0]`, `rx_last`, `rx_path` (A=0/B=1), `rx_frame_ok`, `rx_empty`, `rx_arrival_ns[79:0]` | `rx_ready` |
| Scheduled capture request | `present_valid`, `present_time[63:0]` | `present_ready` |
| Capture sample stream | `sample_ready` | `sample_valid`, signed `sample_data[23:0]`, `sample_channel[15:0]`, `sample_time[63:0]`, `sample_last`, `sample_missing` |
| TX source sample stream | `tx_sample_valid`, signed `tx_sample_data[23:0]`, `tx_sample_channel[15:0]`, `tx_sample_time[63:0]`, `tx_sample_last` | `tx_sample_ready` |
| TX UDP payload (path A) | `tx_ready` | `tx_valid`, `tx_data[7:0]`, `tx_last` |
| RX status | — | `received_count`, `duplicate_count`, `late_count`, `lost_count`, `invalid_count`, `unknown_flow_count`, `wrong_generation_count`, `path_mismatch_count` (all 32 bits) |
| Local queue/error status | — | `tx_error_count[31:0]` |

RX metadata is held for the entire packet. No payload becomes visible until its
last byte validates. Use the WIRE-28 check order, including reserved flags,
generation before length/deadline, alignment, earliest-arrival and exact hardware
deadline (arrival == deadline passes). Both nanosecond inputs represent the
full PTP seconds48/ns32 range, through 281474976710655999999999 ns. For media
timestamp t, latency L and internal delay D, the receive deadline is
`max(0, ceil((t+L)*1e9/R) - D)`. Deadline equality passes; one ns later is late.
The loss deadline remains `ceil((t+2L)*1e9/R)` and does not subtract D.

An empty UDP datagram is one transfer with `rx_empty=1` and `rx_last=1`.
`rx_data` is ignored and the byte count stays zero. It counts invalid at WIRE-28
step 1. This is an empty event, not a synthetic payload byte. Every nonempty
transfer has `rx_empty=0`. Metadata must remain stable for the entire datagram.
A/B copies may enter the single RX port sequentially. The first valid on-time copy
wins, later on-time copies count as duplicate; a late copy counts as late.

`present_time` is the sample's presentation time. Output channels in order, zero
on missing data, with the requested time attached to every sample. Capture and TX
are independent; the testbench can loop capture into TX. TX requires complete
ordered frames and N aligned consecutive frames; no packet mixes configuration
generations. Two complete packet banks let TX collect the next packet while
serializing the previous one. A full bank applies source backpressure. A
synchronous read prefetch sustains one payload byte per accepted fabric cycle.
Backpressure must not change an in-flight byte or sample.

The first accepted config arms the flow at an activation divisible by 24. A later
accepted config changes generation of the same flow at its activation time.
RX selects it by packet timestamp, including a future packet arriving before T;
TX selects it by the first source sample's time. Retain the old generation through
its loss/presentation window. Packet time, channel mapping and latency changes
are outside this first target; reject unsupported configs rather than silently
reinterpreting state. New flow IDs require reset/re-arm.

Loss follows TIME-47: a missing packet becomes lost strictly after instant(t+2L).
Do not count unarmed slots or stop at the last presentation before its loss window.
When time is invalid, drop RX, start capture requests with missing-data zeros,
and send no media. A held capture sample remains stable until accepted or
flushed. Use `clock_step` for a timeline discontinuity, including a held capture
frame or partial RX/TX packet. The loss cursor re-arms at the first accepted
packet on the new timeline. The AXI ABI 1.0 test wrapper ties `clock_step` and
`rx_empty` low and zero-extends its 64-bit injected nanoseconds. It therefore
uses RESET/re-arm for discontinuities and cannot inject an empty datagram;
the direct RTL suite tests the wider core interface.
