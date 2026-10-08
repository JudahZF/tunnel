# FPGA media test target

This is a synthesizable, one-flow Tunnel media prototype with a PS-controlled
AXI4-Lite test interface. It accepts a validated UDP payload, schedules signed
24-bit samples, suppresses redundant A/B copies, and builds TX payloads. A Rust
oracle uses the real `tunnel-media` receiver and transmitter to compare RTL
behavior. The test target injects time; it does not implement Ethernet or PTP.

The first configuration is 2 channels, 3 samples per packet, 16 samples of
presentation latency, and 96 kHz. Differential simulation also builds 128
channels. These are single-flow tests. A 128-channel simulation does not prove
the mixer, total FPGA budget, continuous network throughput, or physical timing.

## Build and verify

From the repository root:

```sh
nix develop --command python3 fpga/tools/test_target.py
```

The command fails on any failed check and writes `target/fpga-test/evidence.json`,
source hashes, logs, simulator fixtures, XC7 synthesis statistics, and host/ARM
UIO test binaries. It checks that both ARM programs are static ELF32 ARM
executables and packages them with the test sources in `tunnel-fpga-test.tar.gz`.
The Vivado option also includes packaged IP and reference routing reports.
It runs the Rust/RTL comparisons at both channel counts,
with and without bounded stalls; AXI protocol checks and a real-core register
roundtrip; client refusal checks; strict C builds; an ARMv7 Linux CLI link; and
XC7 technology mapping of both cores and the default AXI target. It opens no
hardware. Use `--output PATH` for a separate run.

Individual commands:

```sh
nix develop --command python3 fpga/sim/run.py
nix develop --command bash fpga/board/tests/run.sh all
nix develop --command bash fpga/board/tests/client_test.sh
```

To package the IP, elaborate a block design, and route it for an **explicit reference part**, use a fresh
output directory and a licensed Vivado installation:

```sh
nix develop --command python3 fpga/tools/test_target.py \
  --output target/fpga-test-reference \
  --vivado /path/to/Vivado/bin/vivado \
  --part YOUR_COMPLETE_FPGA_PART --period-ns 40
```

The test IP uses a 25 MHz reference clock and explicit virtual synchronous I/O
budgets (input 2..5 ns, output 0..5 ns). This checks the standalone IP. It does not check actual board
clocks, PS connections, pins, DDR, or the combined mixer image. Negative setup
or hold slack fails the run. No script writes a bitstream or programs a device.

The 25 MHz reference Zynq-7020 run passed with +13.584 ns setup and +0.094 ns
hold slack. The first 100 MHz run failed setup timing (−9.114 ns). Its zero-delay
virtual inputs also failed hold timing (−0.441 ns). The slower logic-test clock
does not establish continuous 128-channel endpoint throughput. The actual PS
interconnect must provide and verify its own timing budgets. OOC ports have no
board placement or partial routes; their timing remains a reference assumption.

## Source and interfaces

| Location | Purpose |
| --- | --- |
| `rtl/tunnel_media_engine.sv` | Atomic packet RX, validation, deadlines, A/B arbitration, sample presentation and counters |
| `rtl/tunnel_media_tx.sv` | Ordered source samples to wire payload, packet generation and TX stalls |
| `rtl/tunnel_media_modulo.sv` | Constant-modulus timestamp alignment logic |
| `INTERFACE.md` | Clock/reset, stream, time, configuration and validation contract |
| `sim/` | Verilator differential comparison and deterministic stall checks |
| `../crates/tunnel-conformance/src/bin/tunnel-fpga-oracle.rs` | Traces generated with Tunnel's Rust receiver/transmitter and official vectors |
| `board/` | AXI register ABI, IP packaging, protocol/integration tests and Linux UIO client |
| `tools/` | Combined evidence build and reference routed implementation |

Read `INTERFACE.md` before connecting the core and `board/README.md` before
connecting the PS interface. All logic uses one clock. Active configuration
has fixed channels, packet size, rate and latency; a future generation can
change the generation number of that flow. Changing flow/shape, stepping the
clock, or recovery requires reset and re-arm in this prototype.

## Ready for board integration

The AXI test IP and ARM UIO client provide a deterministic first logic test.
The client checks its explicit UIO device, map identity, aperture, signature,
ABI and parameters before writing registers. On a configured board it resets
and arms the core, injects a packet and time, checks signed capture samples,
feeds them to TX, compares payload bytes, checks counters, and resets on success.
It has bounded software polls. It uses no guessed physical addresses.

The board image needs the exact board/revision and FPGA part, its verified PS
preset and DDR setup, PS AXI connection/address, common clock/reset, actual XDC,
and Linux UIO device-tree resource. Then build and route that image, check its
timing, load it with the board's normal procedure, and use the client commands
in `board/README.md`. A reference-device build cannot supply these board facts.

## Remaining endpoint work

This target begins at the UDP payload boundary. An upstream adapter must check
Ethernet FCS, IPv4/fragment rules and the nonzero UDP checksum before publishing
a packet. Production hardware still needs a MAC/PHY path with reliable timestamp
association, PTP discipline and clock-step recovery, control-plane activation,
stream/DMA interfaces, multiple flows, and combined mixer resource/timing proof.
The Zynq PS Linux CLI is a separate host implementation; the UIO client tests
PL logic and does not convert PS GEM into a qualified hardware timing source.

The existing FPGA and Zynq readiness plans remain the broader endpoint design
record. This prototype completes their first injected-time logic milestone.
