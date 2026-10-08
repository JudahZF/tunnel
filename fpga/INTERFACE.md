# Tunnel FPGA media test target · interface v0

This target implements the first differential-simulation milestone from
`plans/2026-10-08-tunnel-fpga-readiness.html`. It starts at the Tunnel UDP payload
boundary. An upstream adapter must validate Ethernet FCS, IPv4, fragmentation
and a nonzero UDP checksum before asserting `rx_frame_ok`. This target does not
contain a MAC, PHY, PTP servo, Linux DMA driver or mixer.

One synchronous clock. All valid/ready transfers occur on its rising edge.
Sources hold data and metadata stable while valid is high and ready is low.
Active-high synchronous `rst` clears configuration, queued data and counters.
All time inputs use the same externally supplied PTP/media timeline. The first
physical endpoint test must supply a disciplined clock and valid packet timestamps;
the PS-controlled logic test may inject a synthetic timeline.

Top module: `tunnel_media_engine`. Compile-time parameters:
`CHANNELS=2`, `PACKET_SAMPLES=3`, `LATENCY_SAMPLES=16`, `RATE_HZ=96000`,
`RING_SLOTS=16`. Packet samples are 3/6/12/24, channels obey the frame rule,
latency is at least 2N, and storage is sufficient for the retained loss decisions.
The initial acceptance target is N=3, C=2, L=16; 128 channels are a separate build.

Ports (directions relative to the engine):

| Group | Inputs | Outputs |
| --- | --- | --- |
| Clock | `clk`, `rst`, `time_valid`, `now_ns[63:0]` | — |
| Configuration | `cfg_valid`, `cfg_flow_id[31:0]`, `cfg_generation[15:0]`, `cfg_activate[63:0]` | `cfg_ready`, `cfg_error` |
| RX UDP payload | `rx_valid`, `rx_data[7:0]`, `rx_last`, `rx_path` (A=0/B=1), `rx_frame_ok`, `rx_arrival_ns[63:0]` | `rx_ready` |
| Scheduled capture request | `present_valid`, `present_time[63:0]` | `present_ready` |
| Capture sample stream | `sample_ready` | `sample_valid`, signed `sample_data[23:0]`, `sample_channel[15:0]`, `sample_time[63:0]`, `sample_last`, `sample_missing` |
| TX source sample stream | `tx_sample_valid`, signed `tx_sample_data[23:0]`, `tx_sample_channel[15:0]`, `tx_sample_time[63:0]`, `tx_sample_last` | `tx_sample_ready` |
| TX UDP payload (path A) | `tx_ready` | `tx_valid`, `tx_data[7:0]`, `tx_last` |
| RX status | — | `received_count`, `duplicate_count`, `late_count`, `lost_count`, `invalid_count`, `unknown_flow_count`, `wrong_generation_count`, `path_mismatch_count` (all 32 bits) |
| Local queue/error status | — | `tx_error_count[31:0]` |

RX metadata is held for the entire packet. No payload becomes visible until its
last byte validates. Use the WIRE-28 check order, including reserved flags,
generation before length/deadline, alignment, earliest-arrival and exact hardware
deadline (arrival == deadline passes). Receiver internal D is zero in this target.
A/B copies may enter the single RX port sequentially. The first valid on-time copy
wins, later on-time copies count as duplicate; a late copy counts as late.

`present_time` is the sample's presentation time. Output channels in order, zero
on missing data, with the requested time attached to every sample. Capture and TX
are independent; the testbench can loop capture into TX. TX requires complete
ordered frames and N aligned consecutive frames; no packet mixes configuration
generations. Backpressure must not change an in-flight byte or sample.

The first accepted config arms the flow at an activation divisible by 24. A later
accepted config changes generation of the same flow at its activation time.
RX selects it by packet timestamp, including a future packet arriving before T;
TX selects it by the first source sample's time. Retain the old generation through
its loss/presentation window. Packet time, channel mapping and latency changes
are outside this first target; reject unsupported configs rather than silently
reinterpreting state. New flow IDs require reset/re-arm.

Loss follows TIME-47: a missing packet becomes lost strictly after instant(t+2L).
Do not count unarmed slots or stop at the last presentation before its loss window.
When time is invalid, drop RX, present zeros and send no media. Flush outstanding
media with reset and re-arm for this target; a production clock-step/control
adapter remains a separate integration gate.

Artifact ownership for parallel implementation:
- RTL agent: `fpga/rtl/**` only.
- Verification agent: `fpga/sim/**`,
  `crates/tunnel-conformance/src/bin/tunnel-fpga-oracle.rs` only.
- Board integration agent: `fpga/board/**` only.
- Parent: this interface, root build/config/docs, `fpga/tools/**`, reports and
  integration fixes after each agent completes.
