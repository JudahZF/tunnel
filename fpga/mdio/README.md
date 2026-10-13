# MDIO master for the Qubit 2 data PHYs

`rtl/tunnel_mdio.sv` is an IEEE 802.3 Clause 22 MDIO master with an
AXI4-Lite slave. It also does the DP83867 extended register access in
hardware (REGCR 0x0D / ADDAR 0x0E, DEVAD 31), drives the PHY reset pins and
reads the PHY interrupt pins. On Qubit 2 both data PHYs share one MDIO bus
(MDC T20, MDIO U20, bank 34) at different PHY addresses; PHY A reset/interrupt
are E18/E19, PHY B T14/T15 (board plan `hardware/qubit2/README.md`).

The PHY bring-up procedure runs on the PS: `tunnel_host::mac::phy` (a
sans-IO state machine) through `tunnel_host::mac::mdio` (this register map).

Source for every PHY value here: TI DP83867IR/CR data sheet SNLS484J
(February 2015, revised June 2026).

## Ports and parameters

| Port | Contract |
| --- | --- |
| `clk`, `rst` | All logic and AXI. `rst` is synchronous, from a register. |
| AXI4-Lite, 12-bit address | Same rules as `../mac/INTERFACE.md`: one write and one read outstanding, writes need all four strobes, SLVERR for unknown or read-only addresses and bad values (nothing changes), SLVERR reads return 0. |
| `mdc` | MDC output. Low while idle. |
| `mdio_o`, `mdio_t`, `mdio_i` | Connect to an `IOBUF` (`T=1` releases the line). The board pulls MDIO up (the data sheet requires a pull-up). `mdio_i` passes a two-flop synchronizer. |
| `phy_reset_n[PHYS-1:0]` | PHY `RESET_N`, active low. Held low (PHYs in reset) from `rst` until the PS releases them. |
| `phy_int_n[PHYS-1:0]` | PHY `INT/PWDN_N` inputs (open drain), two-flop synchronized. |

| Parameter | Default | Meaning |
| --- | --- | --- |
| `CLK_HZ` | 125 000 000 | `clk` frequency. It sets the minimum and reset divider. |
| `PHYS` | 2 | Number of reset outputs and interrupt inputs, 1..8 |

## Register map (ABI 1.0)

| Address | Access | Field |
| --- | --- | --- |
| 0x000 | R | `0x544d4449` ("TMDI") |
| 0x004 | R | ABI `0x00010000` |
| 0x008 | R | [31:16] PHYS, [15:0] minimum divider |
| 0x00c | RW | Divider [9:0]: MDC = `CLK_HZ` / (2 × divider). Minimum gives at most 25 MHz (3 at 125 MHz, 20.8 MHz); reset value gives at most 2.5 MHz (25 at 125 MHz); maximum 1023. Refused while busy. |
| 0x010 | RW | PHY reset [PHYS-1:0]: 1 holds that PHY's `RESET_N` low. Reset value: all 1. |
| 0x014 | R | Status: [0] busy, [1] done (the last command finished), [2] no response (the last read saw MDIO high in the second turnaround bit: no PHY at that address, or it is in reset or within 195 µs after reset), [8+n] PHY n interrupt asserted |
| 0x018 | W | Command: [15:0] write data, [20:16] register (must be 0 for extended operations), [25:21] PHY address, [27:26] operation (0 read, 1 write, 2 extended read, 3 extended write), [31:28] zero. Refused while busy. |
| 0x01c | RW | Extended register address [15:0] for operations 2 and 3. Refused while busy. |
| 0x020 | R | Result [15:0]: the data of the last read (0xFFFF with no response) |

An extended operation is four frames to the same PHY address (data sheet
section 7.4.2.1): write REGCR = 0x001F, write ADDAR = address, write REGCR =
0x401F (data, no post increment), then read or write ADDAR. The PHY keeps
REGCR = 0x401F afterwards. Clause 22 has no write acknowledgement: a write to
an absent address completes normally.

## Timing

One frame: 32 preamble ones, ST 01, OP, PHYAD, REGAD, TA, 16 data bits, then
one idle bit with MDIO released (65 bit times). The master changes MDIO one
`clk` cycle after MDC falls and samples it on the `clk` edge before MDC rises
(the synchronized value is the pin two cycles earlier). The DP83867 changes
its output 0..10 ns after the previous rising edge (section 6.8, T1). At
125 MHz and the minimum divider: setup 16 ns and hold 32 ns for
station-driven bits (data sheet minimum 10 ns each, T2/T3), 48 ns MDC period,
and the PHY's bit is sampled at least 22 ns after it changes. At the reset
divider a frame takes 26 µs and an extended operation 104 µs. Board trace
delay is not in these numbers; it is small against the default 200 ns half
period.

After `RESET_N` rises the DP83867 needs 195 µs before MDIO access (section
6.7, T1); the reset pulse must be at least 1 µs (T4). The bring-up waits
1 ms for each.

## Verification

```sh
nix develop --command python3 fpga/mdio/tests/run.py --output /tmp/tunnel-mdio
```

`tests/mdio_tb.cpp` drives `tunnel_mdio` with two DP83867 models
(`tests/dp83867_model.h`, addresses 1 and 3, different RGMIIDCTL straps) on
one open-drain bus. Time is in femtoseconds; the PHY output changes 10 ns
(or 0 ns) after each MDC rising edge. On every bit it checks the MDC period
(at most 25 MHz), setup and hold of station-driven bits (at least 10 ns) and
that no two drivers overlap.

| Scenario | Checks |
| --- | --- |
| AXI contract | ID/ABI/shape and reset values; SLVERR for unknown, read-only and write-only addresses, partial strobes, dividers 2 and 1024, reset bit above PHYS, reserved command bits, extended commands with a register field; commands, divider and address refused while busy; nothing changes |
| Reset and settle | No answer while in reset and within 195 µs after; then PHYIDR1/2 = 0x2000/0xA231 on both PHYs; absent address has no answer |
| Basic access | Every modeled register equals the model on both PHYs; writable masks (ANAR 0xFFFF → 0xBDFF); read-only PHYIDR1; the other PHY unchanged |
| Extended access | RGMIICTL and both RGMIIDCTL strap values; an extended write is exactly the four data-sheet frames; readback; a basic register through REGCR/ADDAR; REGCR afterwards |
| Resets | BMCR[15] resets only 0x00..0x0F; CTRL[15] resets the extended registers; PHY B's reset pin resets only PHY B; PHY A answers meanwhile |
| Link and interrupt | PHYSTS at 1000 full duplex and without link; BMSR latched-low link bit; PHY B interrupt bit |
| Speeds | Dividers 3, 25 and 1023 with PHY delays 0 and 10 ns; exact MDC period |

Result on 13 October 2026: 7 scenarios, 73 operations, 85 answered PHY
frames, 5 unanswered reads, 8,060 MDC rising edges, 6,784 setup checks; minimum setup
16 ns, hold 32 ns, period 48 ns. Two mutations fail as required (an expected
PHY ID changed; a PHY model that releases MDIO one bit late is reported as
contention). Yosys `check -assert` passes on `tunnel_mdio`.

The co-simulation in `../mac/tests/cosim/` runs the Rust bring-up through
this RTL against the same model.

## Not verified here

No board, PHY or JTAG was accessed. Not covered: the IOBUF and pad timing,
the MDIO/MDC traces and pull-up, the real PHY's register behaviour beyond the
data sheet, and Vivado timing of this block (it has no I/O timing constraint
yet; MDC is a slow fabric output).
