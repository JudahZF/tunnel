# Bounded runtime layout proof

This is a separate simulation target. It is not part of the packaged Zybo IP or
board images. Existing media, clock, network, build and qualification sources
remain untouched.

The wrapper implements one flow with two C2/N3/96 kHz layouts. The first has
L=16; one future Commit(T) selects L=8. T is divisible by 24. Each layout can map
wire positions to local channels [0,1] or [1,0]. A complete source frame enters
in local channel order; TX uses the layout selected by its source timestamp.
When a packet has already started, a valid commit defers TX generation and
channel order together to the first unstarted N3 packet. This includes a future
packet started before T and commits accepted exactly at T. RX still activates
at the requested T. A small consumed-frame cursor follows the immutable
packetizer; completed and held packet banks also contribute to that cursor.
Scheduled capture emits local channels in order with presentation time attached.
Loopback gives those samples to TX at that SAME presentation time.

Other channel counts, packet times, rates, latencies, duplicate sink entries,
flow IDs, repeated generations, late second commits and third configurations
are refused. A configuration is also refused during unfinished ingress,
capture or source-frame staging. Refusal does not change configuration or data.
Two banks are fixed resources. They are not recycled into a generic flow table.
The source producer supplies the sample timeline; this wrapper does not provide
a physical clock, MAC, DMA or sample-clock deadline guarantee.

## Segment lifecycle

RX selects a layout by packet timestamp, even when a future packet arrives
before T. A decreased latency does not steal old presentations: the new map
starts at T+max(16,8). For each of the two common local sinks, the old map retains
ownership through T+15; new flow samples T..T+7 are not presented. The old map
remains valid for RX until BOTH presentation and old-segment loss decisions end.
Invalid PTP time cannot retire the old map. A later clock step and valid earlier
timeline therefore retain the map, just as the Rust receiver does.
The supported maps cover the same two local sinks. Cross-flow WIRE-27 ownership
and arbitrary sparse channel maps are not implemented by this one-flow target.

`tunnel_layout_rx_segment.sv` is a derived snapshot of the existing immutable
`tunnel_media_engine.sv` RX datapath, staging RAM, validation and capture logic.
Its TX instance is removed. It adds explicit segment end/live inputs, a loss
scheduler enable, and an explicit loss seed. The wrapper keeps ONE logical loss
cursor: finish the old segment before counting new losses, then seed the new
segment at T, including a missing first packet. If the first accepted packet was
already in the future segment, earlier old slots are not armed. There is no time
clamping or counter subtraction. End-of-segment loss uses the original exact
strict-after deadline. After retirement the old bank cannot create future slots.

A clock step discards packet staging, partial source frames, queued TX and held
capture data. Configuration and cumulative counters remain. Old-map retirement
is permanent; a clock step does not restore a map the Rust receiver retired.
The step clears the TX cursor but preserves an already committed deferred TX
activation, matching `TxFlow::restart`.

## Run

```sh
nix develop -c python3 fpga/runtime-layout/tests/run.py \
  --output target/runtime-layout-NEW --jobs 2
```

Use a new or empty evidence directory outside this source tree. The runner uses
real Rust Receiver commits/receives/advances/presentations and TxFlow commits and
sends. A second real receiver with nonzero payload markers checks missing-data
metadata without guessing from zero audio. Rust fixtures record independent map
history, input bytes and exact expected samples, packet bytes and counters.

RTL runs with Verilator `--assert -Wall`, without RTL warning suppression. The
C++20 driver also compiles through the existing strict helper with `-Wall
-Wextra -Werror` and no project warning waivers. Child compiler/simulation
processes receive sanitized search paths; the parent environment is unchanged.
Continuous and bounded-stall runs compare all fixtures and held outputs. VCDs
record at most 16,000 cycles beginning with the invalid-time retirement
regression and covering packet-boundary commits, held TX banks and clock steps.
The VCD uses 1 ps units and 10,000 ps per half-cycle (a 50 MHz fabric tick).
The runner verifies both-edge timestamps. PTP time is injected separately; this
axis does not claim measured clock accuracy or sustained throughput.
Sample/byte/counter fixture mutants and arrival-routing/phantom-old-loss/channel-
map/source-order RTL mutants must fail meaningful comparisons. Additional RTL
mutants remove the retirement time-valid gate, change TX channel order before
the deferred packet boundary, and delay TX generation past that boundary.
Another mutant forgets the cursor after a completed packet; the held-bank
commit and clock-step fixture must reject that change.
Source, spec and vector hashes
are checked before and after every command. The freeze includes all workspace
Cargo manifests and all consumed conformance library modules. Copied wrapper,
immutable TX, oracle and Rust TX inputs demonstrate byte-mutation refusal.
`results.json` records exact command
arguments, tool versions, logs, counts, waveforms, mutations and frozen status.

This closes a bounded two-layout differential proof. It does not establish
runtime N/C/rate tables, flow removal, multiple flows/destinations, board
integration, sustained throughput or physical conformance.
