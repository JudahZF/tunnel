# Zynq PS media logic test target

`tunnel_media_axi.sv` wraps the real `tunnel_media_engine` on one clock. It is
synthesizable AXI4-Lite IP for PS-controlled logic tests. The interface begins at
the UDP payload boundary. Software injects the timeline, timestamps, validation
result, and every byte/sample. This target has no Ethernet MAC/PHY, PTP servo,
real-time DMA path, mixer, board pins, or chosen FPGA part.

Default build: C=2, N=3, L=16, R=96000 Hz, ring=16. Core ports and supported
parameter rules come from `../INTERFACE.md`. The UIO roundtrip client requires
these C/N/L/R defaults; IP parameters remain exposed for separately tested builds.
A received frame's `frame_ok` bit is an injected claim that the upstream adapter
validated FCS, IPv4, fragmentation and nonzero UDP checksum. The adapter performs
none of these checks itself.

## AXI behavior and reset

32-bit data, 12-bit byte address, 4-KiB aperture, little-endian register words.
Use aligned 32-bit MMIO accesses. The interconnect must decode the full aperture;
the wrapper cannot detect an address incorrectly aliased by an upstream decoder.
AW and W may arrive in either order. One write is collected independently of
one read. B and R stay valid and stable until accepted. Undefined, unaligned,
read-of-command, and write-of-read-only offsets return `SLVERR` (2); invalid reads
return zero. Valid responses return `OKAY` (0). AXI PROT bits are accepted; PS
access control belongs to the interconnect.

All clocks use `clk`. `aresetn` is active-low synchronous and must be synchronous
to that clock. External reset clears the bus, all queues, staging, snapshots,
time validity and counters. Software RESET sends a one-cycle synchronous reset
to the core and clears the same media state while preserving any accepted AXI
response, including RESET's B response. A read accepted concurrently with RESET
can contain pre-reset state. Wait for RESET's completion before reading state or
re-arming. Counter arithmetic wraps modulo 2^32.

Staging words honor WSTRB, including a zero-strobe no-op. Every command requires
WSTRB=0xf and the documented exact value. A partial command or invalid value is
rejected without side effects. A successful input PUSH copies staging into a
single pending slot and returns `OKAY`; this means **queued**, not completed by
the core. Pending data remains immutable and valid until a core handshake. A
PUSH to an occupied slot returns `SLVERR` and increments `axi_write_error`; it
never replaces a pending command. Poll its status bit until clear before pushing
again. Core configuration errors are reported separately by sticky status and a
counter. `cfg_complete` counts handshakes, including rejected configurations.

Write both halves of each staged 64-bit field, then its commit/PUSH register.
There is no implicit low-word/high-word commit. Stage writes do not alter a
pending command. TIME_COMMIT atomically applies both `now_ns` and `time_valid`.
It is allowed while commands are pending. Software must sequence timeline
changes for the intended test. After a clock step, RESET and re-arm as required
by the core contract.

RX_PUSH copies arrival/path/frame_ok metadata on the **first** byte. It holds
that metadata for the whole packet even if software changes the staging words.
RX_PUSH bit 8 marks the last byte; packet-active clears only when that last byte
reaches the core. Abandon an unfinished packet with RESET. Capture and TX each
have one held output head. Read all fields before POP; they remain coherent and
stable until POP. Test validity before reading a head; empty heads may retain
stale data. A POP on an empty head is rejected.

SNAPSHOT freezes the active 64-bit now_ns and all 12 counters at one edge and
increments snapshot_seq. These read-only words stay frozen until the next
SNAPSHOT or RESET. Use one software owner; concurrent writers or snapshot/pop
consumers are unsupported. Staging reads are not snapshots of active values.

## Register ABI 1.0

Signature 0x544d4531 (`TME1`), ABI 0x00010000, capabilities 0x1f (bit 0 injected
time, bit 1 configuration, bit 2 payload RX, bit 3 capture, bit 4 source/TX).
All reserved command bits must be zero. `S`=staging read/write, `R`=read-only,
`C`=write-only command. Commands contain 1 unless a value is given below.

| Offset | Access | Field |
| --- | --- | --- |
| 0x000 / 004 / 008 | R | signature / ABI / capabilities |
| 0x00c | R | status: cfg_pending[0], rx_pending[1], present_pending[2], source_pending[3], capture_valid[4], tx_valid[5], time_valid[6], cfg_error_sticky[7], rx_packet_active[8] |
| 0x010 / 014 | C | RESET / clear cfg_error_sticky (new simultaneous error wins) |
| 0x018 / 01c / 020 / 024 / 028 | R | channels / packet samples / latency samples / rate Hz / ring slots |
| 0x030 / 034 | S | now_ns low / high |
| 0x038 | C | TIME_COMMIT: 0 applies time with invalid clock; 1 applies time with valid clock |
| 0x040 / 044 / 048 / 04c | S | cfg flow ID / generation (low 16 bits) / activation media samples low / high |
| 0x050 | C | CFG_PUSH; rejects generation bits 31:16 |
| 0x060 / 064 / 068 | S | RX arrival ns low / high / metadata (path bit 0, frame_ok bit 1) |
| 0x06c | C | RX_PUSH: byte[7:0], last[8]; reserved metadata rejected at packet start |
| 0x070 / 074 / 078 | S / S / C | presentation media samples low / high / PRESENT_PUSH |
| 0x080 / 084 / 088 / 08c | S | source 24-bit two's-complement bits (upper 8 zero) / channel[15:0], last[16] / source media samples low / high |
| 0x090 | C | SOURCE_PUSH; rejects reserved source bits |
| 0x0a0 / 0a4 / 0a8 / 0ac | R | sign-extended capture data / channel[15:0], last[16], missing[17] / capture presentation media samples low / high |
| 0x0b0 | C | CAPTURE_POP |
| 0x0b8 / 0bc | R / C | TX head byte[7:0], last[8] / TX_POP |
| 0x0c0 / 0c4 / 0c8 / 0cc | C / R / R / R | SNAPSHOT / snapshot sequence / snapshot now_ns low / high |
| 0x100 / 104 / 108 / 10c | R | frozen received / duplicate / late / lost |
| 0x110 / 114 / 118 / 11c | R | frozen invalid / unknown_flow / wrong_generation / path_mismatch |
| 0x120 / 124 / 128 / 12c | R | frozen tx_error / axi_write_error / cfg_error / cfg_complete |

Activation, packet timestamps, presentation and source times are **media sample
indices**. `now_ns` and RX arrival are **nanoseconds**. Presenting RX frame m
requires `present_time=m+L` and injected now_ns at or after `ceil((m+L)*1e9/R)`.
The test subtracts L when feeding capture samples back to the source stream to
reconstruct exactly the original wire packet. It does not imply a production
latency-removal path.

## Verification commands

From the repository root with the parent-provided Nix tools:

```sh
nix develop --command bash fpga/board/tests/run.sh all
nix develop --command bash fpga/board/tests/client_test.sh
nix develop --command make -C fpga/board/client OUTPUT=/tmp/tunnel-uio-test
nix develop --command make -C fpga/board/client \
  CC=armv7l-unknown-linux-gnueabihf-gcc OUTPUT=/tmp/tunnel-uio-test-arm
```

`run.sh protocol` uses a deliberately controllable **test double**, not media
logic. It checks separate AW/W arrival, B/R backpressure, byte strobes, invalid
accesses and command values, occupied input slots, immutable core-facing fields,
held output heads, coherent snapshots, and reset with all four input slots and
both output heads occupied. It checks held/concurrent B/R responses through
software reset and response cancellation through external reset. Assertions check
valid/ready stability on all four core-facing commands. `run.sh integration`
links the **real RTL** and checks configuration, a 34-byte deterministic RX packet,
duplicate and invalid-frame counters, all six signed capture samples and their
metadata, capture-to-source-to-TX equality, output backpressure, late count,
rejected configuration diagnostics, and missing-frame zeros/flags.
`all` fails if the real core is absent. Build products/logs default to a new
`/tmp/tunnel-board-tests.*`; set BOARD_BUILD_DIR for an explicit destination.

The C client is standard-library/POSIX Linux C with volatile MMIO, compiler
fences and ARM `dmb sy`. Host and ARM builds use strict warnings. It validates
sysfs UIO **name**, map0 **name**, map size and zero page offset before mapping; then
checks the capability signature, exact ABI/capabilities and supported shape
**before its first write**. It accepts only an explicit `/dev/uioX`. It uses UIO
map0, never `/dev/mem`, and has no discovered address, GPIO, clock or pin writes.
`client_test.sh` uses RAM-backed registers to verify signature/ABI/capability/shape
refusals before writes and rejects invalid device/timeout arguments; it opens no
hardware. Polls have per-operation monotonic timeouts (default 1000 ms, max 60000 ms).
Software timeouts cannot recover a CPU MMIO transaction stalled by a broken AXI
interconnect; the PS fabric must provide its normal bus fault/timeout handling.

Board operator commands, **not executed by this implementation agent**:

```sh
/tmp/tunnel-uio-test /dev/uioX --uio-name YOUR_UIO_NAME --map-name YOUR_MAP0_NAME --probe-only
/tmp/tunnel-uio-test /dev/uioX --uio-name YOUR_UIO_NAME --map-name YOUR_MAP0_NAME --timeout-ms 1000
```

Replace uioX and both names explicitly. Probe-only is read-only. The test resets
and arms the core, injects time and deterministic payload, compares capture/TX,
checks and prints all counters, then resets again on success. A failed test
exits without attempting recovery writes; the operator can inspect/reset it.
The client requires page-aligned map0 (sysfs offset=0).
UIO has no way to expose a raw AXI BRESP to this client, so it avoids invalid
commands by polling slot state. Simulation tests the SLVERR paths directly.
No IRQ or continuous stream transport is implemented.

## Vivado and required board inputs

These scripts require an **explicit complete FPGA part** and a **new or empty
output directory**. They use only the wrapper and real `fpga/rtl/*.sv`, exclude
the protocol double, and do not create XDC, choose pins, infer PS addresses, or
program hardware.

```sh
vivado -mode batch -source fpga/board/tcl/package_ip.tcl -tclargs "$FPGA_PART" "$IP_OUTPUT"
vivado -mode batch -source fpga/board/tcl/validate_bd.tcl \
  -tclargs "$FPGA_PART" "$IP_OUTPUT/ip" 25000000 "$BD_OUTPUT"
vivado -mode batch -source fpga/board/tcl/synth_ooc.tcl -tclargs "$FPGA_PART" "$SYNTH_OUTPUT"
```

Packaging produces an AXI4-Lite slave with a 4096-byte register aperture and
associated clock/reset, plus `component.xml`. Block-design validation connects
an external AXI interface and clock/reset, checks the register aperture, and
elaborates the real core with no black boxes. Its local address zero is a test
aperture, not a PS physical address. Synthesis produces an unconstrained
out-of-context checkpoint, functional netlist and utilization/DRC/timing reports.
It emits no bitstream. An unconstrained timing report is **not timing closure**.
Both write `IMPLEMENTATION_GATES.txt` naming the remaining work. Vivado execution
must be checked in the actual licensed board toolchain; Tcl presence alone is
not IP validation.

The board integration owner must supply the board/SoC and full FPGA part, PS
AXI master connection, explicit PS address/aperture, actual common clock and
reset connection, real clock/XDC constraints, verified PS Linux/device-tree
UIO resource and names, bitstream/build/deployment method, and timing budget.
Then run routed implementation, timing checks and physical UIO tests. MAC/PHY,
PTP/time discipline, production control, DMA and real-time throughput remain
separate targets. Passing this logic test does not qualify an Ethernet endpoint.

## Hardware-class PS contract (Qubit 2)

The hardware-class device (`crates/tunnel-device/src/hardware.rs`,
`Device::start_hardware`) opens the PL by UIO name
(`crates/tunnel-host/src/board.rs`). Each name is a `generic-uio`
device-tree node; each map is page-aligned (sysfs offset 0) and at least
4 KiB. The driver checks every block's signature and ABI major before its
first write, never uses `/dev/mem`, and only writes what the block accepts
in its state (UIO cannot report SLVERR). All blocks are AXI4-Lite on the
125 MHz `clk` of the MACs and the clock.

| UIO name | map0 | map1 | Interrupt | Contract |
| --- | --- | --- | --- | --- |
| `tunnel-mac-a` | `tunnel_mac` | `tunnel_mac_frame_port` | the frame port's `irq` (level) | `../mac/INTERFACE.md`, `../mac/README.md` "PS side" |
| `tunnel-mac-b` | `tunnel_mac` | `tunnel_mac_frame_port` | the frame port's `irq` | same; optional (path B TAP not configured) |
| `tunnel-mdio` | `tunnel_mdio` | — | none | `../mdio/README.md` |
| `tunnel-clock` | `tunnel_clock_axi` ("TCK1", caps `0xb`) | — | none | `../clock/README.md` "PS register interface" |
| `tunnel-media` | media control ("TMC1", below) | — | none | this section |

The process maps `tunnel-media` map0 twice: the control thread programs it
and the network thread reads its counters. TAP interfaces `tunnel-a` and
`tunnel-b` are created by the system for the service user; the system sets
their MAC and IPv4 address, and the media control block gets path A's.

### Media control block ABI 1.0 ("TMC1")

The PS control of the PL media path of one flow: the MAC media lane,
`tunnel_net_rx`, `tunnel_media_engine` and `tunnel_net_tx`
(`../INTERFACE.md`, `../net/README.md`, `../net_tx/README.md`). The fields
are those modules' configuration ports; an apply command transfers them
with one `cfg_valid`/`cfg_ready` handshake, and the status bit stays set
until it completes. 32-bit little-endian words, aligned, `WSTRB=0xf`.
Undefined offsets, writes to read-only offsets, an apply while that block
is pending and a settings write while its apply is pending return SLVERR.

| Offset | Access | Field |
| --- | --- | --- |
| 0x000 / 0x004 | R | Signature `0x544d4331` ("TMC1") / ABI `0x00010000` |
| 0x008 | R | Shape: `[15:0]` channels C, `[23:16]` packet samples N |
| 0x00c / 0x010 / 0x014 | R | Latency samples L / rate Hz / fixed internal time D in ns (PROF-12) |
| 0x018 | R | Status: 0/1/2 RX/TX/flow apply pending, 3/4/5 RX/TX/flow apply refused (sticky until the next apply of that block), 6 a flow is armed, 7 PTP time valid |
| 0x01c | RW | Control: bit 0 RX enable (media lane, presentation at the sample edges), bit 1 TX enable (source frames, `tunnel_net_tx`). Reset 0 |
| 0x020 | W | Command: 1 reset the engine (flow, buffers, counters; applied settings stay), 2 apply RX, 3 apply TX, 4 apply flow |
| 0x040 / 0x044 | RW | RX local MAC `[31:0]` / `[47:32]` |
| 0x048 / 0x04c | RW | RX local IPv4 / media UDP port (also the MAC's `media_port`) |
| 0x050 | RW | RX flags: 0 unicast, 1 multicast, 2 untagged, 3 tagged; `[27:16]` VLAN ID |
| 0x054 | RW | RX multicast group |
| 0x060 / 0x064 | RW | TX source MAC `[31:0]` / `[47:32]` |
| 0x068 / 0x06c | RW | TX destination MAC `[31:0]` / `[47:32]` |
| 0x070 / 0x074 | RW | TX source / destination IPv4 |
| 0x078 | RW | TX ports: `[31:16]` destination, `[15:0]` source |
| 0x07c | RW | TX flags: `[5:0]` DSCP, 8 multicast, 9 resolved, 10 UDP checksum zero, 11 tagged; `[31:16]` VLAN TCI |
| 0x080 | RW | TX epoch (opaque, `cfg_epoch`) |
| 0x090 / 0x094 | RW | Flow ID (nonzero) / generation `[15:0]` |
| 0x098 / 0x09c | RW | Activation media time `[31:0]` / `[63:32]`, a multiple of 24 |
| 0x100..0x12c | R | Counters (32-bit, wrap): received, duplicate, late, lost, invalid, unknown flow, wrong generation, path mismatch, TX sent, TX errors, frames presented with missing samples, source frames |

Apply flow follows the engine: the first flow arms at its activation; the
same flow ID with a new generation switches at its activation; another
flow ID is refused until a reset. The PS sequence for a committed table
(`crates/tunnel-host/src/pl`): apply changed RX and TX settings, then
reset (only for a new flow ID) and apply the flow with T as its
activation, then set the control bits. The PS refuses at Stage every table
that the engine cannot run: more than one TX or RX half, a TX and an RX
half with different flow IDs (the engine has one), another rate, packet
time, latency or channel count, channels not in the engine's order, more
than one destination or a path B copy, and an unresolved unicast
destination MAC.

Clock wiring that the PS contract assumes: the media path's `now_ns`,
`time_valid`, `clock_step` and sample edges come from `tunnel-clock`'s
live outputs; `timestamp_flush` goes to both MACs' `ptp_flush`; the
`pps` output goes to a test pin for `../mac/CALIBRATION.md`.

Status: the clock bridge is RTL in `../clock/ps` with a co-simulation; the
media control block is a register contract with a Rust driver and a
model (`crates/tunnel-host/src/pl/model.rs`), not RTL in this repository.
Nothing here has run on a board.
