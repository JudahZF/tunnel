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
- No ARP and no IGMP in the PL: Linux does them on the TAP interface of
  the PS driver ("PS driver"). The MDIO master is `../mdio`.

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
| `rtl/tunnel_mac_frame_port.sv` | PS frame port: the PS streams through two 1536-byte AXI4-Lite windows, no DMA |
| `tests/` | Verilator bench, RGMII PHY model, primitive models, strict runner |
| `tests/cosim/` | Co-simulation of the Rust PS driver with this RTL, the frame port and `../mdio` |
| `tools/latency_calibration.py`, `CALIBRATION.md` | RX/TX latency calibration procedure and its computation |
| `vivado/` | Qubit 2 timing harness, RGMII constraints (`tunnel_rgmii.tcl`), board pin map, implementation script and runner |
| `evidence/` | Results and cited reports from the runs below |

The timestamp queues are `../clock/rtl/tunnel_timestamp_queue.sv`, used
unchanged. Records have the 374-bit layout of `tunnel_disciplined_clock`, so
one PS decoder serves both.

## Clocking

| Clock | Source | Use |
| --- | --- | --- |
| `clk` 125 MHz | MMCM, 0 degrees, BUFG | TX GMII, all MAC logic, AXI, streams, PTP time inputs |
| `txc_clk` 125 MHz | `clk` itself when the PHY adds the TX delay (`TXC_SHIFT_NS=0`, Qubit 2); same MMCM at 90 degrees for a PHY without TX delay (`TXC_SHIFT_NS=2`) | Forwarded TXC only |
| 200 MHz | same MMCM | IDELAYCTRL reference |
| RXC | PHY, clock-capable pin | IDELAYE2 → BUFIO (IDDR) and BUFR (RXC-domain logic) |

On Qubit 2 the MMCM input is the 25 MHz Ethernet reference (×40, VCO
1000 MHz); see "125 MHz clock" and "Qubit 2 board constraints".

RX clock choice: BUFIO + BUFR, not an MMCM. They follow RXC without lock, so
a PHY that stops or changes RXC on link change does not need lock recovery,
and no extra MMCM is used per port (Qubit 2 has two data ports). The RXC
path to the IDDR varies with process corner (about 1.1 ns fast and 3.7 ns
slow without the clock delay, in exploratory runs not kept as evidence), so
a fixed IDELAYE2 on RXC moves the capture edge into the data eye.
IDELAYCTRL calibrates the tap size.

PHY delay mode: the PHY sends RX data edge-aligned (no PHY RX delay) and the
FPGA delays RXC by `RXC_DELAY_TAPS`; the PHY adds the TX clock delay and the
FPGA forwards TXC edge-aligned. `vivado/tunnel_rgmii.tcl` constrains both
directions per port for the DP83867 and also supports the other modes; see
"Qubit 2 board constraints" for why this mode and the tap value.

Clock-domain crossings: only the receive data crosses, through
`tunnel_mac_cdc_fifo` (Gray pointers with two ASYNC_REG flops, one
registered RAM read), plus the RXC-domain reset (asynchronous assertion,
two-flop release). The XDC bounds both directions with
`set_max_delay -datapath_only 8` and waives the one protocol-safe RAM read.

The PTP time inputs must be in the `clk` domain: `tunnel_disciplined_clock`
runs on `clk` with `REF_HZ=125000000` (see Integration).

## 125 MHz clock (board requirement)

The MAC needs one 125 MHz clock on an MRCC pin. In the one-domain design
it is also the PTP time base: `tunnel_disciplined_clock` runs on the same
clock with `REF_HZ=125000000`, so its stability is the stability of the
free-running time between servo updates and in holdover.

| Item | Requirement |
| --- | --- |
| Frequency | 125.000 MHz ±100 ppm over temperature and life (IEEE 802.3 1000 Mb/s transmit clock). Use ±25 ppm or better; a TCXO is preferred because it is also the PTP time base. |
| Jitter | At most 100 ps peak-to-peak period jitter at the FPGA pin (25 MHz reference or 125 MHz). The Qubit 2 harness timing includes this value on the 25 MHz pin (`set_input_jitter 0.100`). RGMII TX slack is 0.13 to 0.25 ns, so a noisier clock needs a new timing run. |
| Continuity | It must run whenever the PL is configured. If it stops, the MMCM loses lock, and the MAC and the PTP time reset; PS must seed the time again. It must not depend on a PHY being out of reset. |
| Pin | One MRCC pin, LVCMOS at the bank VCCO. One MMCM makes 125 MHz at 0 and 90 degrees and the 200 MHz IDELAYCTRL reference. |

Source options, in order:

1. **Recommended:** one 25 MHz TCXO with a low-additive-jitter LVCMOS
   fan-out buffer to both PHY reference inputs and one FPGA MRCC pin. MMCM:
   multiply by 40 (VCO 1000 MHz), divide by 8 for 125 MHz (0 and 90
   degrees) and by 5 for 200 MHz. The transmit clock is then
   frequency-locked to both PHY references, and one oscillator is the time
   base. Check the PHY reference input specification (normally 25 MHz
   ±50 ppm). This is the Qubit 2 board plan, and the timing harness uses
   exactly these MMCM settings.
2. **Also acceptable:** a dedicated 125 MHz LVCMOS XO or TCXO (±50 ppm or
   better) on the MRCC pin, MMCM 1:1 (not timed in the current harness). The transmit
   clock is then independent of the PHY references, which 802.3 allows.
3. **Not recommended:** a PHY CLK125 output. It stops while that PHY is in
   reset and, on some PHYs, until it is configured (some default to
   25 MHz). It would tie both MACs and the PTP time base to one PHY, and its
   jitter is PHY-specific.
4. **Not recommended:** the 24.576 MHz audio oscillator. Only a fractional
   MMCM setting comes near 125 MHz: 24.576 MHz × 36.875 / 7.25 =
   124.998621 MHz (−11.03 ppm, VCO 906.24 MHz). That is inside 802.3
   tolerance only with an oscillator of ±88 ppm or better. It uses
   fractional dividers (more jitter), shifts the nominal PTP increment by
   11 ppm, and is not timed here.

## Qubit 2 board constraints

One statement for the board designer. Sources: the board plan in the
`board` worktree (`hardware/qubit2/reports/io/pl_pins.csv`), TI DP83867IR data
sheet SNLS484J (June 2026) section 6.9 and sections 8.32/8.44, and the timing
runs below (`evidence/`).

| Item | Requirement |
| --- | --- |
| FPGA | XC7Z020-CLG400, speed grade **-2** (the full design misses 125 MHz on -1 by 0.159 ns) |
| Data A RGMII | Bank 35, VCCO **1.8 V**, LVCMOS18. RXC K17 (L12P MRCC); RXD0..3 M19, M20, M17, M18; RX_CTL L19; TXC C20; TXD0..3 B20, B19, A20, D19; TX_CTL D20 |
| Data B RGMII | Bank 34, VCCO **1.8 V**, LVCMOS18. RXC U18 (L12P MRCC); RXD0..3 Y16, Y17, W14, Y14; RX_CTL T16; TXC T11; TXD0..3 T10, T12, U12, V12; TX_CTL W13 |
| Outputs | TXC/TXD/TX_CTL: DRIVE 8, SLEW FAST |
| Clock | 25 MHz (±50 ppm or better, ≤100 ps p-p period jitter) to N18 (L13P MRCC, bank 34) and to both data PHYs from one 1:4 buffer. One MMCM: ×40, /8 → 125 MHz `clk`, /5 → 200 MHz IDELAYCTRL. One IDELAYCTRL per bank (IODELAY groups `tunnel_rgmii_a`, `tunnel_rgmii_b`). |
| PHY RX delay | **Off.** RGMIICTL (0x0032, extended register) bit 0 RGMII_RX_CLK_DELAY = 0. The data sheet default is 1, so the PS writes it over MDIO after each PHY reset. RX data then arrive edge-aligned (TskewT ±0.5 ns). |
| PHY TX delay | **On, 2.00 ns.** RGMIICTL bit 1 RGMII_TX_CLK_DELAY = 1 (default); RGMIIDCTL (0x0086) bits 7:4 RGMII_TX_DELAY_CTRL = 0111 (2.00 ns). Write it rather than trusting the strap value. |
| FPGA settings | `tunnel_rgmii_mac` with `TXC_SHIFT_NS=0`, `txc_clk` = `clk`, `RXC_DELAY_TAPS=6`, `RXD_DELAY_TAPS=0`. Tap 6 is inside the RX window of both ports on -2 (2..14) and on -1 (2..8). |
| PHY link | Advertise 1000BASE-T full duplex only. The VQFN-48 strap (ANEG_SEL) can only restrict to 100/1000, so the PS clears the 10/100 advertisement over MDIO. PAUSE not advertised. EEE: the DP83867IR has none (SNLS484J has no EEE registers; its MMD access takes DEVAD 31 only), so nothing is written. |
| SFD variation | Write SYNC_FIFO_CTRL (0x00E9, extended) = 0xDF22 before the link; after each 1000 Mb/s link-up read SKEW_FIFO (0x0055): count × 8 ns, bits 7:4 as 1000BASE-T leader, 3:0 as follower (STS1 0x000A bit 14), section 7.3.2.1. The PS adds it to the RX latency register. |
| Calibration start values | RX latency register 288 ns, TX latency register 88 ns (DP83867 typical TRXLAT/TTXLAT, section 6.9). Not measured. Procedure and tool: `CALIBRATION.md`. |
| MDIO | One bus for both PHYs (MDC T20, MDIO U20, different PHY addresses), `../mdio/rtl/tunnel_mdio.sv` with PHY A/B reset E18/T14 and interrupt E19/T15. MDC 2.5 MHz after reset. |
| PCB | RGMII windows above exclude trace skew. Match each port's RXD/RX_CTL to RXC and TXD/TX_CTL to TXC; the remaining budget is the slack below (0.13 ns TX setup is the tightest). |

Why this mode: with the PHY TX delay off, the DP83867 needs TXC 1.0 to 2.6 ns
after the data (TskewR). That 1.6 ns window is smaller than the FPGA output
variation: TX hold misses by 0.21 ns on -2 at a 90 degree TXC, and setup has
only 0.19 ns, so no TXC phase fits. With the PHY RX delay on (2.0 ns,
TsetupT/TholdT ≥ 1.2 ns), only 2 to 3 data taps pass on -2 and none on -1;
with the RX delay off, 13 RXC taps pass on -2. Programmable RX delays of 1.0
and 1.5 ns give 5 and 4 data taps on -2 and none on -1.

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
   reads whole frames on `m_axis_rx` through `tunnel_mac_frame_port` ("PS
   driver"). A DMA could replace the frame port later if non-media traffic
   needs more throughput.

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
later. The MAC adds `TX_PIPELINE_NS` = 8 + `TXC_SHIFT_NS`: 10 ns with a
90 degree TXC, 8 ns on Qubit 2 (PHY TX delay on). There is no quantization.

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
expected messages, and runs all of this twice: `TXC_SHIFT_NS=2` (90 degree
TXC) and `TXC_SHIFT_NS=0` (PHY TX delay on, as on Qubit 2). It then runs Yosys `check -assert` on `tunnel_mac` with a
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

Result on 13 October 2026 (`evidence/sim-results.json`), for each TXC setting: 17 scenarios,
535 received frames, 449 PS frames (177,758 bytes), 144 transmitted frames
(74,433 bytes), 112 RX and 18 TX timestamp records all equal to the model,
68 media payloads through both adapters, 5 lost records counted, 41 full
counter checks, 508,575 system cycles. RX error against the pin time:
−3.973 to +3.957 ns. TX error: 0 (−2 and −1.6 fs rounding in the bench). The three
mutations (RX timestamp +1 ns, TX timestamp +1 ns, one frame byte) fail.
Yosys `check -assert` passes.

## Timing

```sh
nix develop --command python3 fpga/mac/vivado/run.py --output /tmp/tunnel-mac-timing \
  --part xc7z020clg400-2 --part xc7z020clg400-1
```

Each Vivado call runs under `flock /tmp/quanta-vivado.lock` with
`general.maxThreads 4`. `vivado/tunnel_mac_timing_top.sv` is the Qubit 2
harness: two `tunnel_rgmii_mac` ports on the board plan's pins
(`vivado/qubit2_pins.xdc`, from its `pl_pins.csv`; LVCMOS18, banks 34 and 35
at 1.8 V), the 25 MHz reference on N18 with 100 ps peak-to-peak input jitter,
one MMCM (×40, /8, /5), one IDELAYCTRL per bank, and one
`tunnel_disciplined_clock` (`REF_HZ=125000000`) driving both ports' PTP time.
Registers filled by a 64-bit LFSR drive every other input and stand for the
PS bridge and the adapters. `vivado/tunnel_rgmii.tcl` constrains each port
from the DP83867 data sheet (header of that file).

`run.py` routes each part in two configurations:
- `recommended`: PHY RX delay off, PHY TX delay on (2.0 ns), FPGA TXC
  edge-aligned from `clk`. Required to pass.
- `no-phy-delay`: both PHY delays off, FPGA TXC at 90 degrees.
  Informational.

After routing, `implement.tcl` sweeps, per port, the PHY RX delay (0, 0.5,
1.0, 1.5, 2.0, 2.5 ns) against RXC taps and RXD taps (0..31), picks the most
balanced taps for the configuration, and reports. Final run on 13 October
2026 (`evidence/timing-summary.json`), slack in ns:

| Part, configuration | RX taps | WNS | WHS | RX A setup / hold | RX B | TX A setup / hold | TX B | 125 MHz internal |
| --- | --- | ---: | ---: | --- | --- | --- | --- | ---: |
| -2 recommended | RXC 8 | +0.129 | +0.032 | +0.480 / +0.534 | +0.461 / +0.533 | +0.146 / +0.251 | +0.129 / +0.240 | +0.607 |
| -2 no-phy-delay | RXC 8 | +0.189 | **−0.214** | same | same | +0.191 / −0.214 | +0.189 / −0.209 | +0.700 |
| -1 recommended | RXC 5 / 6 | **−0.159** | +0.019 | +0.260 / +0.338 | +0.314 / +0.252 | +0.145 / +0.247 | +0.128 / +0.237 | −0.159 |
| -1 no-phy-delay | RXC 5 / 6 | +0.158 | **−0.249** | same | same | +0.158 / −0.249 | +0.159 / −0.241 | +0.305 |

At the board value of 6 RXC taps: RX setup/hold +0.334/+0.705 ns (-2) and
+0.334/+0.253 ns (-1) on port A; port B is within 0.02 ns.

RX tap windows (taps where RX setup and hold both pass; ports A and B equal
unless shown):

| PHY RX delay | -2 RXC taps | -2 RXD taps | -1 RXC taps | -1 RXD taps |
| --- | --- | --- | --- | --- |
| off (TskewT ±0.5 ns) | **2..14** | none | **2..8** | none |
| 0.5 ns | 0..4 | 0..1 (B: 0) | none | 1 (B: none) |
| 1.0 ns | none | 2..6 | none | none |
| 1.5 ns | none | 9..12 | none | none |
| 2.0 ns (default) | none | 16..18 (B: 16..17) | none | none |
| 2.5 ns | none | none | none | none |

For shifted RX the window is data ±0.8 ns around d before the RXC edge: the
data-sheet TsetupT/TholdT ≥ 1.2 ns at 2.0 ns. Using ±0.8 ns at other
RGMIIDCTL values is an assumption. The RXC IDELAYE2 (present in every
configuration) adds its intrinsic delay to the clock, so the shifted modes
need about 7 more data taps than a design without it. A build without the
clock IDELAY was not run.

The -1 failure is three endpoints in `tunnel_disciplined_clock`: the second
carry compare (17 CARRY4) to the clock enable of `now_ns`. The one-port
harness met -1 with +0.284 ns, so placement with two ports causes it. The
board plan requires -2.

Comparison with the board stream's stub (`hardware/qubit2/reports/io`): its
TX results with the PHY TX delay on (setup +0.130/+0.146, hold +0.240/+0.251
ns, B/A) agree with this run within 0.001 ns. Its RX pass window was 9..12
data taps (it chose 11). That stub used the PHY RX delay with a ±1.0 ns
planning window and no clock IDELAY. With the data-sheet window here, the PHY
RX delay mode passes only 2 to 3 data taps on -2 and none on -1, so this
README recommends the RX delay off with RXC taps instead.

On -2 (`utilization-hierarchy.rpt`): each `tunnel_rgmii_mac` port is about
2,850 to 2,930 LUTs (558 LUTRAM), 3,643 registers and 2 RAMB36;
`tunnel_disciplined_clock` 2,254 LUTs and 2,567 registers; the whole harness
8,081 LUTs, 11,075 registers, 4 RAMB36. Per port: 5 IDDR, 6 ODDR, 6 IDELAYE2,
1 BUFIO, 1 BUFR.

Other checks: DRC reports only ZPS7-1 (no PS7 in the harness). CDC reports
only ASYNC_REG synchronizers (Gray pointers and the RXC resets) and the
waived FIFO registers. Methodology warnings are intended:
TIMING-47 (false paths between the virtual RX launch clock, TXC and the
system clock), XDCH-1 (same-edge RX capture; hold uses the opposite-edge
pairs) and SYNTH-6 (BRAM output not registered).

These are harness results on the board plan's pins. The PS, the adapters,
the PCB traces and real PHYs are absent.

## Integration

**Qualification.** `fpga/tools/test_target.py` runs `tests/run.py`
(step `ethernet-mac-and-ptp-timestamps`) and requires `pass`, `passed` and
`inputs_frozen`. `evidence/frozen-inputs.json` pins `tunnel_net_rx`,
`tunnel_net_tx`, `tunnel_timestamp_queue` and `strict_cpp.py`; a changed pinned
input or a source changed during the run fails. With `--vivado` it also runs
`vivado/run.py` on `--mac-part` (default xc7z020clg400-2, the Qubit 2
grade) and requires non-negative WNS and WHS in the recommended
configuration.
It also runs `tests/cosim/run.py` (step `mac-ps-driver-cosim`), the MDIO
bench `../mdio/tests/run.py` (step `mdio-master-and-phy-model`) and the
calibration tool self-test (step `mac-latency-calibration-tool`).

**PTP time source.** One clock domain: `tunnel_disciplined_clock` runs on
the MAC `clk` with `REF_HZ=125000000` and feeds the MAC time inputs
directly, as in the harness. A follower in a second domain would add a
crossing and a phase error to every timestamp, so it is not used. The clock
module was restructured for 125 MHz with unchanged behaviour
(`../clock/README.md`). On the two-port Qubit 2 harness it meets 125 MHz on
−2 and misses by 0.159 ns on −1 (see Timing). Routed alone with abstract
2 ns input delays, −2 meets and −1 misses by 0.039 ns on command-input paths.

**Qubit 2 board.** See "Qubit 2 board constraints". Instantiate
`tunnel_rgmii_mac` once per port with its own `IODELAY_GROUP`; set `path` per
port for A/B. Per port, connect a `tunnel_mac_frame_port` to the MAC's
`m_axis_rx_*`/`s_axis_tx_*`, its `mac_irq` to the MAC's `irq`, and the same
`clk` and `rst`. One `tunnel_mdio` (`../mdio`) drives MDC/MDIO for both
PHYs and their reset pins. No port of `tunnel_mac` or `tunnel_rgmii_mac`
changed.

**PS side.** AXI4-Lite and both streams are in the `clk` domain: use an AXI
clock converter or a 125 MHz GP interconnect. Linux sees each block through
`generic-uio`; the driver expects these device-tree names:

| UIO name | map0 | map1 | Interrupt |
| --- | --- | --- | --- |
| `tunnel-mac-a`, `tunnel-mac-b` | `tunnel_mac` (4 KiB) | `tunnel_mac_frame_port` (4 KiB) | the frame port's `irq` (level) |
| `tunnel-mdio` | `tunnel_mdio` (4 KiB) | — | none |

## PS driver

The PS software is in `crates/tunnel-host/src/mac` (Rust, UIO through
`tunnel_os::uio`):

- `device`: one port. It checks both blocks' ID and ABI, writes the
  latency registers and enables RX, TX, both timestamp queues and the
  interrupts. It reads held frames from the frame port, sends frames, and
  pops timestamp records.
- `matcher`: matches each record with its frame by cookie (the frame port
  reports the same index), then checks messageType, sequenceId,
  sourcePortIdentity, path and class. Every event frame without a record,
  record without a frame or field mismatch is counted; the MAC's own lost
  and flushed counters are read too. The PTP event rule on frames
  (`frame::event_key`) is the rule of `tunnel_mac_parse`.
- `bridge`: moves non-media frames between the frame port and a Linux TAP
  interface (`tunnel_os::tap`) and publishes timestamps into the table that
  the PTP driver reads (`tunnel_host::ptp::hardware`). TAP, not a raw-socket
  bridge: the PL MAC has no kernel netdev for a raw socket to attach to,
  and a TAP lets the kernel do ARP, IGMP and ICMP while the existing UDP
  sockets work unchanged. The TAP carrier follows the PHY link.
- `phy` and `mdio`: the sans-IO DP83867 bring-up ("Qubit 2 board
  constraints") and its `tunnel_mdio` backend. It configures again after
  every PHY reset (it checks ANAR on each 100 ms poll: every reset kind
  restores it).

Order rules, both needed by the clock state machine: an RX timestamp is in
the table before its frame reaches Linux (the MAC queues the record when it
commits the frame), and a `Delay_Req`'s TX timestamp is published before
the `Delay_Resp` can reach Linux (the bridge drains TX records first; the
PTP driver takes TX timestamps before it reads each datagram).

The hardware-class PTP driver then uses only MAC timestamps: no fallback to
software timestamps. The clock actions go to the fabric clock through
`FabricClock`; its board implementation is `ptp::fabric::BridgeClock`, on
the register bridge `../clock/ps/tunnel_clock_axi.sv` (`../clock/README.md`,
"PS register interface"). `tunnel_host::board` opens these blocks and both
ports by UIO name for `tunnel_device::Device::start_hardware`
(`../board/README.md`, "Hardware-class PS contract").

Verification without hardware:

```sh
nix develop --command python3 fpga/mac/tests/cosim/run.py --output /tmp/tunnel-mac-cosim
```

The Verilated `tunnel_rgmii_mac` (Qubit 2 settings), frame port and
`tunnel_mdio`, with two DP83867 MDIO models, run as a server; the Rust test
`crates/tunnel-host/tests/mac_cosim.rs` drives them through the real
driver, bridge, matchers and bring-up. Result on 13 October 2026: 18 RX
frames byte-exact to Linux, 9 RX timestamps at −0.512 to +3.789 ns from
the pin time (inside (−4, +4] ns plus the nanosecond truncation), 4 TX
frames and 2 TX timestamps exact, a 10-frame burst into the 4-record queue
with 6 records lost and counted by both the MAC and the matcher while all
10 frames reach Linux; both PHYs configured and linked with their SFD
variation (16 and 24 ns), a PHY-made global reset found and repaired; no
AXI SLVERR, MDIO contention or early MDIO frame. Two pin-time mutations
fail the Rust checks. Yosys `check -assert` passes on the frame port (two
384 × 32 RAMs). The Rust unit and model tests (`tests/phy.rs`,
`tests/ptp_hardware.rs`) cover the rest without RTL.

## Not verified here

Simulation and harness timing are not board qualification. Still needed:
PCB trace skew and IBIS simulation of the RGMII nets, board timing with the
real PS and the processing logic (including the frame port and
`tunnel_mdio`), a KSZ9131RNX (second source) constraint set, the PHY
bring-up on real DP83867 silicon, the UIO/TAP driver on the board's Linux
(the co-simulation uses a pipe and a fake TAP), the fabric clock register
bridge in the integrated shell, link-down behavior on real hardware, RX/TX latency calibration
against a reference (`CALIBRATION.md`), PTP accuracy under load, and the
PROF-41 latency measurement. No hardware was accessed.
