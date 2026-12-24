# FPGA logic and Zybo test builds

The FPGA sources provide a single-flow media engine, post-MAC network adapters,
an RGMII Ethernet MAC with PTP timestamps, a fabric clock actuator, and an
AXI4-Lite logic-test interface. The Rust oracles use the real Tunnel APIs and
committed vectors.
Each module has a strict simulation runner and a documented boundary. The
results are in the README of each folder.

## Build and verify

From the repository root, use a new evidence directory:

```sh
nix develop --command python3 fpga/tools/test_target.py \
  --output target/fpga-qualification
```

The command checks vector drift, all media profiles with bounded VCDs,
the bounded layout transition and four-flow burst, network receive and transmit
composition, the RGMII MAC with both adapters, the MDIO master against a
DP83867 model, the co-simulation of the Rust MAC PS driver and PHY bring-up
with the MAC/frame-port/MDIO RTL, the latency calibration tool, clock
actions and timestamps, the combined AXI bench, protocol and real-core register tests, client refusal paths,
strict Rust/C builds, static ARM executables, and XC7 mapping. It records source/spec hashes,
logs and coverage in `evidence.json`, then packages sources, reports and ARM
programs in `tunnel-fpga-test.tar.gz`. A changed source or failed check fails
qualification. The command accesses no hardware.

For finished board images, repeat `--board-build HARDWARE_DIR IMAGE_DIR` for
each matching pair. Qualification checks the closed source/artifact manifests,
replays the actual generated reset wrapper against the vendor reset model,
and verifies the image's hardware chain and all packaged hashes before and
after the component suite. `--board-vendor` selects the vendor installation.
Older images without this reset proof and manifest chain are refused.

Each project C++ driver also compiles separately with C++20, `-Wall`, `-Wextra`
and `-Werror` through `tools/strict_cpp.py`. This check bypasses Verilator's
makefile warning suppressions. Only installed Verilator headers use system
include paths; project drivers retain all warnings.

Individual checks:

```sh
nix develop --command python3 fpga/sim/run.py --waves --output /tmp/tunnel-media
nix develop --command python3 fpga/net/tests/run.py --output /tmp/tunnel-net-rx
nix develop --command python3 fpga/net_tx/tests/run.py --output /tmp/tunnel-net-tx
nix develop --command python3 fpga/clock/tests/run.py --output /tmp/tunnel-clock
nix develop --command python3 fpga/mac/tests/run.py --output /tmp/tunnel-mac
nix develop --command python3 fpga/mdio/tests/run.py --output /tmp/tunnel-mdio
nix develop --command python3 fpga/mac/tests/cosim/run.py --output /tmp/tunnel-mac-cosim
nix develop --command python3 fpga/runtime-layout/tests/run.py --output /tmp/tunnel-layout
nix develop --command python3 fpga/multiflow/tests/run.py --output /tmp/tunnel-multiflow
nix develop --command python3 fpga/board/test-shell/tests/run.py --output /tmp/tunnel-bench --jobs 2
nix develop --command bash fpga/board/tests/run.sh all
```

For packaged IP, block-design validation and routed reference timing, add
`--vivado /path/to/Vivado/bin/vivado --part YOUR_COMPLETE_PART --period-ns 40`.
This also routes the two-port RGMII MAC + disciplined clock harness on the
Qubit 1 CLG400 pin plan at 125 MHz on `xc7z020clg400-2` (`--mac-part` selects
other parts; the Qubit 1 grade, -1, misses by 0.159 ns, see `mac/README.md`). Every Vivado call takes
`/tmp/quanta-vivado.lock`.
`tools/implement_ooc.tcl` also accepts a fourth CHANNELS argument for a separate
C128 reference route. Its virtual I/O budgets are input 2..5 ns and output
0..5 ns. A bounded post-route physical optimisation pass runs if needed.
Negative setup or hold slack fails. These reports describe standalone IP;
actual board timing requires the PS, clocks, pins and constraints in that image.

## Source and interfaces

| Location | Purpose |
| --- | --- |
| `rtl/` | Atomic media RX, scheduled capture, A/B merge, loss counters and two-bank TX |
| `INTERFACE.md` | Full time range, streams, configuration, delay and flush contract |
| `sim/` | Official-vector replay, Rust comparison, backpressure and bounded waveforms |
| `net/` | Ethernet/IPv4/UDP receive validation and whole-packet admission |
| `net_tx/` | UDP-to-Ethernet framing, configured endpoints and checksums |
| `mac/` | RGMII 1000 Mb/s MAC, PTP event timestamps at the pins, PS frame port, latency calibration |
| `mdio/` | Clause 22 MDIO master with DP83867 extended access, PHY reset and interrupt pins |
| `clock/` | PS clock actions, sample enables, snapshots and RX/TX event queues |
| `runtime-layout/` | Bounded C2/N3 sink-map and L16→L8 transition with old-segment retention |
| `multiflow/` | Shared UDP router, packet TX arbitration and four N12 flows carrying 128 channels |
| `board/` | AXI ABI 1.0, IP packaging, real-core tests and Linux UIO client |
| `board/zybo-z7-10/` | Confirmed Z7-10 board inputs and manual-timeline image build |
| `board/test-shell/` | Combined clock/network bench, AXI client and image build |
| `tools/` | Qualification bundle, reference routing and Zybo image build |

The media engine has compile-time N/C/L/rate/D and one identity-mapped flow.
Generation commits retain the old map through its presentation/loss window.
Runtime shape changes, channel maps, flow removal and multiple-flow routing
remain implementation work. Passing all packing vectors verifies separately
built shapes; it does not add runtime flow-table support.

`runtime-layout/` and `multiflow/` are separate bounded simulation targets. The
board images keep the C2/N3/L16 media IP.

## Zybo Z7-10 logic image

The board target is the user-confirmed Zybo Z7-10, `xc7z010clg400-1`
(`board/zybo-z7-10/`). The PCB revision is unconfirmed. Observer's separate
physical test identifies the shared board's PS PHY as RTL8211F at MDIO
address 0. Tunnel images are physically untested.

## Endpoint integration still required

Nothing here has run on a board. The MAC, the MDIO master, the clock with its
PS register bridge (`clock/ps/tunnel_clock_axi.sv`) and the Rust PS drivers are
verified in simulation and co-simulation only. The Qubit 2 shell
(`qubit/shell/qubit2`) instantiates them and holds the RTL of the media control
block ("TMC1", `board/README.md`).

Open gates:

- a real PHY, board timing of the frame port and MDIO, and a measured latency
  calibration. The onboard Zybo PHY is on PS MIO, so Zybo images cannot use the
  MAC, and the UIO test does not make PS GEM a hardware timing source;
- runtime flow tables, multiple flows and destinations;
- DMA and audio streams, physical test outputs and continuous load checks;
- a combined mixer resource and timing build;
- physical measurements of accuracy, latency class and on-board behaviour.
