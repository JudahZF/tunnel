# Post-MAC Ethernet / IPv4 / UDP receive boundary

`rtl/tunnel_net_rx.sv` is reusable, synthesizable receive logic for an 8-bit
post-MAC stream. It validates an entire frame before publishing its UDP payload.
It contains no MAC, PHY, board pins, processor addresses, MAC license, PTP servo,
ARP, IGMP, transmit path or network control plane. Endpoint configuration and
joined-group state must come from the integration layer.

The rules come from `spec/01-wire-format.md` WIRE-01/02/03/06/17/20/28 and
`spec/08-network.md` NET-06/08/14. Generic IPv4 and UDP checks follow
[RFC 791](https://www.rfc-editor.org/rfc/rfc791),
[RFC 768](https://www.rfc-editor.org/rfc/rfc768), and the checksum examples in
[RFC 1071](https://www.rfc-editor.org/rfc/rfc1071).

## Interface

One clock, normally 125 MHz for an 8-bit 1 GbE MAC. This frequency is an
integration requirement, not a measured timing result. All transfers occur on
the rising edge when valid and ready are high. Reset is active-high and
synchronous; a reset edge flushes configuration, queued packets and counters.
RAM is not reset. No transfer is made on a reset edge.

| Ports | Contract |
| --- | --- |
| `mac_valid`, `mac_ready`, `mac_data[7:0]`, `mac_last` | Destination MAC is byte 0. No preamble, SFD or FCS bytes. Include Ethernet padding. The first transfer after reset, abort or the preceding last transfer starts a frame. Valid can pause within or between frames. |
| `mac_frame_ok` | Upstream whole-frame FCS/MAC verdict, sampled **only on the transferred last byte**. The MAC must hold that byte until its verdict is known. Earlier values are ignored. This module does not compute Ethernet CRC. |
| `mac_packet_id[31:0]`, `mac_arrival_ns[79:0]`, `mac_path` | Capture on the first byte, then preserve with the frame. Later input values are ignored. Arrival is absolute nanoseconds on the integration's PTP timeline. Packet ID is an opaque diagnostic identity; it is not the Tunnel flow ID. Path A=0, B=1. |
| `mac_abort` | Cancel the current incomplete frame on this edge; queue contents remain. `mac_ready=0` while abort or reset is high. An active abort produces reason 13. An idle abort has no diagnostic. The next transferred byte starts a fresh frame. |
| `cfg_valid`, `cfg_ready`, `cfg_error` | Atomic configuration transaction. Ready only when no frame is active and `mac_valid=mac_abort=0`. Error is a one-cycle response to an invalid transferred config; the previous accepted config remains. Queued frames keep their original admission result and metadata. |
| `rx_valid`, `rx_ready`, `rx_data[7:0]`, `rx_last` | Exact UDP payload, one byte per transfer. Data, last and all metadata stay stable while stalled. Packets remain in arrival order. There is a one-cycle bubble between output packets. |
| `rx_empty` | A zero-byte UDP payload uses one transfer with valid=1, last=1, empty=1; data is ignored. Every nonempty byte has empty=0. This requires the parent-owned media-core `rx_empty` input. |
| `rx_frame_ok`, `rx_arrival_ns[79:0]`, `rx_path`, `rx_packet_id[31:0]`, `rx_dscp[5:0]` | Metadata accompanies every output transfer. Frame-ok is always 1 for published packets, including empty packets. DSCP is the received IPv4 DSCP; it is telemetry, not an admission filter. |
| `accepted_count`, `rejected_count`, `overflow_count` | 32-bit wrapping frame counters. Accepted counts enqueue, before downstream consumption. Rejected counts every reject/active abort; overflow is its queue-full subset. Reset clears all counters. |
| `reject_valid`, `reject_reason[3:0]`, `reject_packet_id[31:0]` | One-cycle event on rejected EOF or active abort. These events have no backpressure; consecutive frame decisions can produce consecutive events. Consumers must sample every cycle or use counters. |

The media-core connection is `rx_valid/data/last/empty/frame_ok/arrival_ns/path`
directly to its matching RX inputs, with its `rx_ready` returned to the adapter.
ID and DSCP are extra metadata for integration diagnostics. Clock validity and
clock-step handling belong to the media/clock integration; reset the adapter
when a timeline change must flush queued old timestamps.

## Admission and configuration

An accepted configuration provides one local unicast MAC/IP/UDP port plus an
optional **exact** joined multicast group in 239/8. Multicast Ethernet address
must equal `01:00:5e` plus the low 23 group bits. MAC/IP pairs must match the same
unicast or multicast endpoint. Broadcast, foreign IP/MAC, wrong port, IPv6,
PAUSE and other EtherTypes are rejected. Sources are not used to identify or
filter a flow (WIRE-03); the UDP pseudoheader still includes the source IP.

`cfg_unicast` and `cfg_multicast` independently enable the two endpoint forms.
`cfg_untagged` admits untagged Ethernet. `cfg_tagged` admits one 0x8100 VLAN tag
with exact `cfg_vlan_id[11:0]`. At least one tag form must be enabled. VLAN ID
4095 is rejected; IDs 0..4094 can be configured. PCP and DEI are ignored. VID 0
is a local receive policy, not permission for a Tunnel sender to send priority
tags (NET-06). Double tagging and 0x88a8 service tags are rejected. Multiple
multicast groups need a wider parent-owned classifier/table; this block admits
one group and one unicast endpoint per configuration.

IPv4 version/IHL must be 4/5: all options are dropped under WIRE-02, including
otherwise valid options. Protocol must be UDP, TTL must be nonzero, the reserved
IPv4 flag must be clear, and MF/fragment offset must be zero. DF can be either
value; setting it is a sender requirement. Header checksum must be valid.
IPv4 total length must be 28..1500 and match the received frame, after admitted
Ethernet padding. UDP length must equal IPv4 length minus 20 and be at least 8.
A zero checksum is accepted unconditionally (WIRE-06); every nonzero checksum
is checked over the IPv4 pseudoheader and complete UDP datagram, including odd
length zero-padding and the 0xffff representation of a computed zero.

Frames excluding FCS are 60..1514 bytes untagged or 60..1518 tagged. For short
frames, Ethernet padding may bring an untagged frame to 60 bytes or a tagged
frame to 60..64 bytes: MACs can pad before or after tag insertion. Above these
minima, frame length must equal Ethernet header length plus IPv4 total length.
Padding is excluded from the UDP checksum and output. No oversized frame can
wrap the bounded input byte counter. A missing last marker needs an explicit
abort or reset; there is no time-based incomplete-frame detector.

The adapter does **not** inspect the Tunnel header, alignment, generation,
sample count or flow map. Even invalid media, short headers and empty datagrams
are forwarded when network-valid. The real media core applies WIRE-28 in its
required order. DSCP/ECN, exact TTL and DF sender settings are not additional
receiver flow filters. The integration layer must apply committed settings and
group changes at the required transaction time; this block has no scheduler.

Reject precedence is an adapter diagnostic policy, separate from WIRE-28:

| Reason | Meaning |
| ---: | --- |
| 1 | Bad upstream FCS/MAC verdict |
| 2 | Truncated, oversized or inconsistent frame/IPv4 length |
| 3 | Unsupported EtherType / stacked tag |
| 4 | VLAN policy mismatch / reserved VID |
| 5 | Destination MAC/IP pair not admitted |
| 6 | IPv4 version/IHL/protocol/TTL/reserved flag invalid |
| 7 | IPv4 fragment |
| 8 | Bad IPv4 header checksum |
| 9 | Destination UDP port mismatch |
| 10 | UDP length mismatch / shorter than its header |
| 11 | Bad nonzero UDP checksum |
| 12 | Packet queue full at frame start |
| 13 | Explicit abort of incomplete frame |
| 14 | No accepted endpoint configuration |

Queue full precedes network parsing diagnostics; then FCS, physical frame
length, configured state, EtherType, VLAN, destination, IPv4 fields, fragment,
IPv4 checksum, IPv4/frame length, port, UDP length and UDP checksum. Abort is an
independent explicit cancellation. A dropped packet publishes no transfer.

## Storage and throughput

`PACKET_SLOTS` supports 2..32, default 4, including non-power-of-two values.
Each slot has 1472 payload bytes plus metadata. Payload storage has one
synchronous read and one write port; it supports block RAM inference without
resetting RAM. The output register holds a byte across arbitrary stalls.

The input accepts one byte every cycle, independently of output readiness.
At frame start, a full queue reserves no RAM; the entire incoming frame drains
and is counted as overflow at EOF. Later output progress does not reverse that
decision. No partial packet is published or queued. Downstream stalls are
bounded by available slots; sustained overload drops whole frames. The queued
count includes the stalled output packet. Queue depth 2 sustains homogeneous
minimum or MTU frames, but alternating minimum/MTU bursts can overflow; depths
3 and 4 pass that tested burst with continuously ready output.

## Run and evidence

From the repository root:

```sh
nix develop --command python3 fpga/net/tests/run.py
cargo clippy --locked -p tunnel-conformance --bin tunnel-fpga-net-oracle -- -D warnings
rustfmt --edition 2024 --check crates/tunnel-conformance/src/bin/tunnel-fpga-net-oracle.rs
```

The runner removes inherited `LD_LIBRARY_PATH`, `NIX_LDFLAGS`,
`NIX_CFLAGS_COMPILE` and `NIX_CFLAGS_LINK` from child environments, matching the
existing simulation runners. It leaves the repository Nix shell/toolchain
selection intact. Use `--fixtures-only` for the Rust oracle or
`--standalone-only` to test the adapter before parent-owned media port changes.
Default evidence is ignored under `fpga/net/.build/`; `--output PATH` overrides
it. `results.json` records exact RTL run counts; build/run/synthesis logs and
`fixtures/manifest.json` give the full case list and provenance.

The Rust generator independently checks Ethernet/IPv4/UDP frames from slices;
there is no existing Tunnel Ethernet parser to call. It anchors checksums with
two fixed vectors and verifies all 22 official media-header vectors through
the real `MediaHeader` API. Media payloads use real `MediaHeader::encode`,
`PayloadShape` and `pack`; downstream results come from real
`Receiver::receive`, including WIRE-28 precedence and path mismatch counters.
The composition harness connects the adapter to actual media RTL, never a
protocol stub. The source corpus also includes independent varied network
payloads whose media results are expected to fail normally.

Builds use Verilator `--assert -Wall` and C++20 `-Wall -Wextra -Werror`, with no
warning suppression. Driver mutations must reject three deliberate payload,
metadata and reject-reason mismatches. Yosys `check -assert` checks the logic
netlist and the runner verifies a 5888-byte clocked payload RAM with exactly one
read and one write port at default depth 4.

Validated results on 8 October 2026:

- 390 independent frame cases: 246 admitted, 144 rejected, 115600 payload
  bytes and four empty datagrams per corpus run. Includes a timestamp with
  bit 72 set and a real Rust late result, so metadata cannot silently truncate.
- 403 scenarios per run: the frame corpus plus 13 reset/abort/overflow/config/
  isolation/throughput scenarios. Depths 2, 3 and 4 each pass continuous and
  stalled output; actual media composition at depth 4 passes both modes.
- Eight runs total: 3224 scenarios, 9506 frame/prefix injections, 8114 completed
  output packets, 5262828 compared output bytes and 1368 observed diagnostics.
  Byte totals include the deliberately consumed prefix before an output reset.
- Three driver mutations rejected, 22 official header vectors and two fixed
  checksum vectors passed. Rust Clippy with warnings denied and rustfmt passed.
- Yosys logic check passed with zero problems. Additional
  `synth_xilinx -family xc7 -top tunnel_net_rx; check -assert; stat` mapping passed
  and used three RAMB18E1 primitives, 900 FDRE cells and 24 RAM32M primitives;
  its log is `.build/xc7-synthesis.log`. These are unconstrained mapping counts.

Simulation and synthesis checks qualify this logic boundary for integration
tests. They do not qualify physical Ethernet, CRC implementation, 125 MHz routed
timing, a board image, PTP accuracy, packet timestamp capture, IGMP reachability,
or an end-to-end audio path. Zybo Z7-10 image generation and board tests remain
parent-owned work.
