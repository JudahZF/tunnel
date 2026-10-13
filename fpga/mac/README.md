# PL Ethernet MAC with PTP timestamps (RGMII, 1000 Mb/s)

This directory holds the hardware-class network boundary for Qubit 2
(Zynq-7000 XC7Z020, 1000BASE-T PHY on PL pins over RGMII). It is an Ethernet
MAC that timestamps PTP event messages at the RGMII pins and connects the
existing post-MAC adapters (`../net/`, `../net_tx/`) to a PHY.

Reason: the Zynq-7000 GEM can overwrite an IEEE 1588 event timestamp before
software reads it (AMD UG585; `plans/2026-10-08-tunnel-zynq-ps-readiness.html`).
Tunnel's hardware class needs hardware timestamps for PTP event messages on
send and receive (spec 02 TIME-31, section 8) and Qubit 2 must meet PROF-41
(spec 09 section 5.1). This MAC uses bounded queues that never overwrite a
record; a lost record is counted.

`INTERFACE.md` is the port, register and record contract.

## Scope

- 1000 Mb/s full duplex only. No 10/100 Mb/s, no half duplex, no carrier
  extension. Configure the PHY (over MDIO) to advertise 1000BASE-T full
  duplex only. When the link runs at another speed, RXC is 2.5 or 25 MHz and
  no frame is received correctly; frames count as errors.
- No PAUSE (NET-10): the MAC never sends PAUSE and does not act on it. A
  received PAUSE frame is ordinary non-media traffic for the PS.
- Frames up to 1522 bytes with FCS, one 802.1Q tag (NET-08, NET-14).
- PTP over UDP/IPv4 only (spec 02 section 4): event messages are UDP
  destination port 319, versionPTP 2, messageType 0..3. Two-step only: the
  MAC does not rewrite Sync or correctionField. A hardware-class master may
  use two-step (TIME-10).
- No MDIO master, no ARP, no IGMP. The PS owns these.

## Structure

| File | Purpose |
| --- | --- |
| `rtl/tunnel_rgmii_mac.sv` | Top: RGMII I/O + `tunnel_mac` |
| `rtl/tunnel_rgmii_rx.sv` | RXC IDELAYE2 → BUFIO (IDDR) and BUFR (fabric); RXD/RX_CTL IDELAYE2 + IDDR |
| `rtl/tunnel_rgmii_tx.sv` | ODDR data/control; ODDR-forwarded TXC |
| `rtl/tunnel_mac.sv` | GMII MAC top: RXC-domain reset, crossing, RX, TX, two timestamp queues, AXI4-Lite |
| `rtl/tunnel_mac_rx_front.sv` | RXC domain: preamble/SFD removal, crossing FIFO writes |
| `rtl/tunnel_mac_cdc_fifo.sv` | 16-entry Gray-pointer FIFO, registered read, no read backpressure |
| `rtl/tunnel_mac_rx.sv` | FCS check, length rules, FCS removal, classification, media lane, PS lane, RX events |
| `rtl/tunnel_mac_tx.sv` | PS buffer, source arbitration, preamble/SFD, padding, FCS, gap, TX events |
| `rtl/tunnel_mac_parse.sv` | Streaming header classifier (media, PTP event, PTP identity) |
| `rtl/tunnel_mac_time_offset.sv` | Captured PTP time ± compensation, with second borrow/carry |
| `rtl/tunnel_mac_crc.sv` | IEEE 802.3 CRC-32 byte step |
| `tests/` | Verilator bench, RGMII PHY model, primitive models, strict runner |
| `vivado/` | Timing harness top, RGMII XDC, pin map, implementation script and runner |
| `evidence/` | Results and cited reports from the runs below |

The timestamp queues are `../clock/rtl/tunnel_timestamp_queue.sv`, used
unchanged. Records have the 374-bit layout of `tunnel_disciplined_clock`, so
one PS decoder serves both.

## Clocking

| Clock | Source | Use |
| --- | --- | --- |
| `clk` 125 MHz | MMCM, 0 degrees, BUFG | TX GMII, all MAC logic, AXI, streams, PTP time inputs |
| `txc_clk` 125 MHz | same MMCM, 90 degrees | Forwarded TXC only |
| 200 MHz | same MMCM | IDELAYCTRL reference |
| RXC | PHY, clock-capable pin | IDELAYE2 → BUFIO (IDDR) and BUFR (RXC-domain logic) |

The MMCM input can be the PHY's 125 MHz reference output or a 125 MHz
oscillator; it must meet the 802.3 ±100 ppm transmit clock tolerance. The
Qubit 2 plan's 24.576 MHz oscillator cannot make exactly 125 MHz with one
MMCM.

RX clock choice: BUFIO + BUFR, not an MMCM. They follow RXC without lock, so
a PHY that stops or changes RXC on link change does not need lock recovery,
and no extra MMCM is used per port (Qubit 2 has two data ports). The RXC
path to the IDDR varies with process corner (about 1.1 ns fast and 3.7 ns
slow without the clock delay, in exploratory runs not kept as evidence), so
a fixed IDELAYE2 on RXC moves the capture edge into the data eye.
IDELAYCTRL calibrates the tap size.

Assumed PHY mode: no PHY internal delays (Linux `phy-mode = "rgmii"`).
RX data is edge-aligned with ±0.5 ns skew at the FPGA pins; the FPGA delays
RXC by `RXC_DELAY_TAPS` (6 taps on the harness pins). TX uses the 90 degree
TXC, so data is centre-aligned at the PHY with a 1.0 ns setup and hold
window (RGMII v2.0 TsetupR/TholdR). `vivado/tunnel_rgmii.xdc` states these
numbers; replace them with the chosen PHY's datasheet values and the board's
trace skew, then repeat the tap sweep.

Clock-domain crossings: only the receive data crosses, through
`tunnel_mac_cdc_fifo` (Gray pointers with two ASYNC_REG flops, one
registered RAM read), plus the RXC-domain reset (asynchronous assertion,
two-flop release). The XDC bounds both directions with
`set_max_delay -datapath_only 8` and waives the one protocol-safe RAM read.

The PTP time inputs must be in the `clk` domain. `tunnel_disciplined_clock`
does not yet meet 125 MHz on its own; see Integration.

## Receive

1. RXC domain: IDDR captures RXD/RX_CTL; RX_DV = RX_CTL rise, RX_ER = rise
   XOR fall. The front removes any number of 0x55 bytes and the 0xd5 SFD and
   writes `{end, error, byte}` entries. A frame with RX_DV but no clean SFD
   writes only an end entry with a preamble-error flag. The preamble writes
   nothing, so byte 0 enters an empty FIFO.
2. System domain: CRC-32 over all bytes; the FCS is good when the residue is
   0xdebb20e3. A five-byte delay removes the FCS and holds the last data byte
   until the verdict is known. Good = no RX_ER, no FIFO overflow, 64..1522
   bytes with FCS, good FCS. Every frame with an SFD increments one counter.
3. The classifier reads the header while it streams. Media: IPv4 IHL 5, UDP,
   no fragment, destination port = `media_port` (decided at byte 37, or 41
   with a tag). PTP event: same IPv4/UDP rules, port 319, versionPTP 2,
   messageType 0..3; it captures messageType, sequenceId and
   sourcePortIdentity.
4. Media lane: bytes wait in a 64-entry FIFO until the media decision. Media
   frames go to `tunnel_net_rx` with the verdict on the last byte, so a bad
   frame is flagged before the adapter can publish it; the adapter rejects it
   (reason 1). Other frames are discarded here. Arrival = RX timestamp.
5. PS lane: a 4 KiB store-and-forward buffer. Only good non-media frames are
   committed; a frame that does not fit is dropped whole and counted. The PS
   reads whole frames on `m_axis_rx`; a DMA (for example AXI DMA S2MM through
   a width converter) attaches here, and the Linux bridge for non-media
   traffic attaches to that DMA later.

## Transmit

Media frames from `tunnel_net_tx` are sent cut-through with strict priority
at each frame start. PS frames are stored whole first (14..1518 bytes; other
lengths are dropped and counted). Each frame gets 7 bytes 0x55, SFD 0xd5,
data, zero padding to 60 bytes and the FCS, then at least 12 idle bytes. If
`tunnel_net_tx` aborts or drops valid inside a frame (reset or clock step),
the MAC sends one TX_ER byte and ends the frame without FCS.

## Timestamps

Capture points are fixed by the RTL pipeline. The constants are exact in
the zero-delay simulation; physical delays are calibration terms.

**RX.** Point: the RXC rising edge at the FPGA pin that starts the first
nibble after the SFD (RXC edge j). Pipeline: IDDR outputs at j+1, GMII
register at j+2, FIFO write at j+3 (edge W). The first `clk` edge strictly
after W samples the Gray pointer (S1). S1+1 is the second synchronizer flop,
S1+2 registers the entry and S1+3 captures the PTP time. Latency is
3 × 8 + 3 × 8 + δ = 48 + δ ns, δ in (0, 8] by phase. The MAC subtracts
`RX_PIPELINE_NS` = 52, so the error against the pin time is in (−4, +4] ns.
Byte 0 always enters an empty FIFO, so FIFO backlog adds no error.

**TX.** Point: the TXC rising edge at the FPGA pin that carries the first
nibble after the SFD. The MAC captures the time on the `clk` edge A that
registers byte 0. The ODDR launches it at A+1; TXC rises `TXC_SHIFT_NS`
later. The MAC adds `TX_PIPELINE_NS` = 8 + 2 = 10 ns. There is no
quantization.

**Not in the constants (calibrate):** PHY latency between the MDI and the
RGMII pins (datasheet or measurement), RXC IDELAY and BUFR insertion against
the MMCM-compensated `clk` (a fixed shift of the RX phase window), ODDR/OBUF
delays and PCB traces. Write the RX and TX totals to the latency registers
(0..65535 ns each). The PTP servo cannot see a fixed RX/TX asymmetry; half
of it becomes clock offset.

**Arithmetic limits.** Compensation subtracts or adds nominal nanoseconds,
while the timeline advances by the disciplined increment. The error is
(constant + latency) × frequency offset: 26 ps for 52 ns at 500 ppm, 0.5 ns
for 1 µs at 500 ppm. Results that would fall before 0 s or past the 48-bit
seconds range are marked not valid.

**Matching.** Each record carries sequenceId, messageType and
sourcePortIdentity from the frame, plus a cookie: the frame's index on
`m_axis_rx` (RX) or among frames accepted on `s_axis_tx` (TX). A driver
counts frames on its stream and matches by cookie, then checks the PTP
fields. Records also carry `ptp_timeline` and `ptp_epoch` at capture, so
records from before a seed, step or epoch change can be rejected.
`ptp_flush` (from `tunnel_disciplined_clock` `timestamp_flush`) discards
queued records and counts them.

**Bounded queues.** Each direction has a `TS_DEPTH` queue. A full queue
keeps its oldest records; each further event increments a saturating lost
counter and sets a sticky status bit. The PS reads twelve words of the head
and pops it; the head does not change before the pop.

Spec 02 section 8 allows 0.5 µs absolute offset for hardware class with
transparent clocks. The ±4 ns RX quantization is small against that bound;
board calibration error is not yet known.

## Verification

```sh
nix develop --command python3 fpga/mac/tests/run.py --output /tmp/tunnel-mac
```

The runner clears `LD_LIBRARY_PATH`, `NIX_LDFLAGS`, `NIX_CFLAGS_COMPILE` and
`NIX_CFLAGS_LINK` in child processes. It builds with Verilator
`--assert -Wall` and C++20 `-Wall -Wextra -Werror`, compiles the driver again
with `../tools/strict_cpp.py`, runs the bench, requires the exact coverage
counts below, checks that three expectation mutations fail with the
expected messages, and runs Yosys `check -assert` on `tunnel_mac` with a
check that both PS buffers infer as one-read/one-write 4096 × 9 RAMs.

The bench drives the RGMII pins of `tunnel_rgmii_mac` with zero-delay models
of IDDR, ODDR, BUFIO, BUFR and IDELAYE2. It instantiates the unchanged
`tunnel_net_rx` and `tunnel_net_tx` in a media loop. All expectations are
independent: CRC-32, Ethernet/IPv4/UDP/PTP frames and checksums, the
timeline and the pipeline rule above. Time is in femtoseconds; the timeline
advances 8 ns + 200 ppm per edge, so the fraction field changes every edge.
The PHY model changes RXD/RX_CTL 2 ns before each RXC edge. This stands in
for the delayed capture clock of the real edge-aligned interface and avoids
a zero-delay race; RXC edge times are the pin reference.

| Scenario | Checks |
| --- | --- |
| AXI contract | SLVERR for unknown/read-only addresses, bad values, partial strobes, empty pops; configuration unchanged |
| PS lengths | 28 good non-media frames, 60..1518 bytes, back to back: broadcast ARP, other EtherTypes, non-media UDP, IPv4 options, a fragment, TCP; bytes exact |
| Bad frames | 3 FCS errors (2 PS-class, 1 media-class), 4 runts, 2 oversize (1523 and 3004 bytes with FCS), 2 RX_ER, 3 preamble errors; nothing reaches the PS; flagged media frames rejected by `tunnel_net_rx` with reason 1; exact counters |
| Media loop | 8 payloads (0..1472 bytes) through `tunnel_net_rx` → `tunnel_net_tx` → TX; arrival_ns equals the exact RX timestamp; output frames byte-exact |
| PTP RX | Sync/Delay_Req, untagged and tagged, unicast and multicast, with Follow_Up/Delay_Resp on 320, Announce on 319 and versionPTP 1 (none timestamped); every record exact |
| PTP TX | Sync/Delay_Req/Follow_Up and small padded frames; 13- and 1519-byte frames dropped; every TX record exact |
| Latency and second boundary | 60 µs RX/TX latency registers across a second boundary: 8 RX borrows and 4 TX carries |
| Line rate | Two runs (nominal RXC, +100 ppm): 120 RX frames each with the minimum 12-byte gap (30 media), 12 PS TX frames in parallel; minimum TX gap exactly 12 bytes |
| RXC ±100 ppm | 80 PTP frames with independent RXC drift; every record exact and within (−4, +4] ns of the pin time |
| Queue overflow | RX: 7 events into 4 slots, the first 4 kept in order, 3 counted lost; TX: 6 into 4, 2 lost. A read issued during a pop write returns the new head |
| Flush | Two queued records discarded and counted |
| PS buffer full | 6 × 1000-byte frames with the PS stalled: 4 kept intact, 2 dropped whole |
| Media abort | `tunnel_net_tx` clock step inside a frame: TX_ER on the wire, abort counted |
| Crossing overflow | RXC 2 % fast: a 1500-byte frame overflows the crossing FIFO and is dropped and counted; the next frame passes |

Result on 13 October 2026 (`evidence/sim-results.json`): 17 scenarios,
535 received frames, 449 PS frames (177,758 bytes), 144 transmitted frames
(74,433 bytes), 112 RX and 18 TX timestamp records all equal to the model,
68 media payloads through both adapters, 5 lost records counted, 41 full
counter checks, 508,575 system cycles. RX error against the pin time:
−3.973 to +3.957 ns. TX error: 0 (−2 fs rounding in the bench). The three
mutations (RX timestamp +1 ns, TX timestamp +1 ns, one frame byte) fail.
Yosys `check -assert` passes.

## Timing

```sh
nix develop --command python3 fpga/mac/vivado/run.py --output /tmp/tunnel-mac-timing \
  --part xc7z020clg400-1 --part xc7z020clg400-2 --rxc-taps 6
```

Each Vivado call runs under `flock /tmp/quanta-vivado.lock` with
`general.maxThreads 4`. `vivado/tunnel_mac_timing_top.sv` places real RGMII
pins and a 125 MHz input on HR bank 35 (`vivado/timing_pins.xdc`, an example
map, LVCMOS25). An MMCM makes the three clocks. Registers filled by a 64-bit
LFSR drive every other MAC input, and all MAC outputs fold into one probe
pin. Those registers stand for the PS bridge, the disciplined clock and the
adapters. The script places and routes, writes reports, and sweeps the RXC
tap count on the routed design.

Final run on 13 October 2026 (`evidence/timing-summary.json`), 6 RXC taps,
slack in ns:

| Part | WNS | WHS | RX setup / hold | TX setup / hold | 125 MHz internal | RXC→clk crossing |
| --- | ---: | ---: | --- | --- | ---: | ---: |
| xc7z020clg400-1 | +0.153 | +0.037 | +0.256 / +0.283 | +0.153 / +0.099 | +0.316 | +3.924 |
| xc7z020clg400-2 | +0.188 | +0.036 | +0.256 / +0.735 | +0.188 / +0.133 | +0.564 | +5.780 |

RXC taps that meet both RX setup and hold: 3..9 on −1, 3..14 on −2 (sweep in
each `result.json`). Without the clock delay, RX setup fails at the fast
corner (−0.185 ns at 0 taps). An exploratory run with the PHY RX delay on
(centre-aligned ±1.0 ns) left only 0.17 ns of total RX window at any data
tap on −1, so that mode is not used.

`tunnel_rgmii_mac` on −1 (`utilization-hierarchy.rpt`): 2,858 LUTs (2,300
logic, 550 LUTRAM, 8 SRL), 3,418 registers, 2 RAMB36 (the PS RX and TX
buffers), no DSP; 5 IDDR, 6 ODDR, 6 IDELAYE2, 1 BUFIO, 1 BUFR. The two
16-record timestamp queues are 560 and 553 LUTs of that. −2 is the same.

Other checks: DRC reports only ZPS7-1 (no PS7 in the harness). CDC reports
only ASYNC_REG synchronizers (Gray pointers and the RXC reset) and the waived
FIFO register. Methodology warnings are intended: TIMING-47 (false paths
between the virtual RX launch clock, TXC and the system clock), XDCH-1
(same-edge RX capture; hold uses the opposite-edge pairs), SYNTH-6 (BRAM
output not registered) and XDCB-5 (constraint runtime).

These are harness results. The PS, the disciplined clock, the adapters and
a real board pin map and PHY are absent, and the RX/TX margins depend on the
assumed PHY numbers.

## Integration

**Shared tooling (not changed here).** `fpga/tools/test_target.py` can add
one step, `python3 fpga/mac/tests/run.py --output OUTPUT/mac`, record its
`results.json`, and fail on a non-zero exit. Its source hash list already
covers `fpga/mac`. With `--vivado`, it can also run
`fpga/mac/vivado/run.py --part PART`. The repository README check list and
module table can list `mac/`.

**PTP time source.** The MAC needs the PTP time in its 125 MHz `clk`
domain. `tunnel_disciplined_clock` routed alone at `REF_HZ=125000000` on
xc7z020clg400-2 misses setup by 0.831 ns (its own
`clock/tests/synth_ooc.tcl`; worst path `nanoseconds_q32` to its clock
enable, 24 logic levels; `evidence/clock-125mhz-xc7z020-2.json`). Before a
Qubit 2 image, the clock owner must pipeline that update, or the image must
run the clock in a slower domain and carry time into `clk` with a
follower. This MAC does not add either.

**Qubit 2 board.** Per data port: RXC on an SRCC/MRCC pin; RXD[3:0] and
RX_CTL in the same bank and clock region (BUFIO and BUFR reach); TXC,
TXD[3:0] and TX_CTL in the same bank for matched delays: 12 pins. Shared:
one 125 MHz input on an MRCC pin (PHY CLK125 or an oscillator; the 24.576
MHz audio oscillator cannot make exactly 125 MHz), PHY reset, and MDC/MDIO
(PS GEM MDIO through EMIO, or a PL MDIO master that is not part of this
work). One MMCM serves both ports (125 MHz, 125 MHz at 90 degrees, 200 MHz).
Each port uses one BUFIO, one BUFR, six IDELAYE2, five IDDR and six ODDR;
each clock region with IDELAYs needs an IDELAYCTRL. HR bank VCCO 2.5 V
(LVCMOS25) is assumed; a 3.3 V PHY interface needs LVCMOS33 and a new run.
PHY settings: no RX or TX internal delay, 1000BASE-T full duplex only, EEE
off (NET-09), PAUSE not advertised (NET-10). Instantiate
`tunnel_rgmii_mac` once per port; set `path` per port for A/B.

**PS side.** AXI4-Lite and both streams are in the `clk` domain. A Linux
driver needs: an AXI clock converter or a 125 MHz GP interconnect, AXI DMA
(with an 8-to-32-bit stream width converter) for `m_axis_rx`/`s_axis_tx`,
the timestamp queue reads and pops, and an interrupt from `irq`.

## Not verified here

Simulation and harness timing are not board qualification. Still needed:
a PHY choice and its delay settings, the Qubit 2 pin map and bank voltage,
board timing with the real PS, clocks and both data ports, MDIO setup,
a DMA and Linux driver for the PS streams and timestamp queues, link-down
behavior on real hardware, RX/TX latency calibration against a reference,
PTP accuracy under load, and the PROF-41 latency measurement. No hardware
was accessed.
