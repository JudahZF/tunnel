# RX/TX latency calibration of the Qubit 2 MAC

The MAC timestamps PTP event messages at the FPGA's RGMII pins
(`INTERFACE.md`, "Timestamp points"). PTP needs them at the MDI (the cable
side of the PHY). The two latency registers move them there:

| Register | Meaning | Applied |
| --- | --- | --- |
| RX latency (0x018) | MDI → FPGA RXC pin: PHY receive path, RXD/RXC traces, any capture offset not in `RX_PIPELINE_NS` | subtracted from RX timestamps |
| TX latency (0x01c) | FPGA TXC pin → MDI: TXD/TXC traces, PHY transmit path | added to TX timestamps |

No value here is measured. The start values are the DP83867 typical
latencies of the data sheet SNLS484J section 6.9: TRXLAT 288 ns (MDI to
RGMII), TTXLAT 88 ns (RGMII to MDI). They exclude traces, the PHY's RX SFD
variation and unit spread.

## Per-link part: SFD variation

The DP83867 adds an RX latency that changes at each 1000 Mb/s link-up and
stays fixed during the link (section 7.3.2.1). With SYNC_FIFO_CTRL 0x00E9 =
0xDF22 written before the link (the bring-up does this), it reports the
added time in SKEW_FIFO 0x0055: count × 8 ns, bits 7:4 when the link
resolved to leader, bits 3:0 as follower (STS1 bit 14). The bring-up reads
it on each new link (`tunnel_host::mac::phy::Event::LinkUp`), and the
bridge writes RX latency = baseline + variation
(`MacPort::set_link_sfd_variation`). Calibration finds the baseline: the
RX latency without this variation.

## What PTP can and cannot see

Let e_rx = (true MDI→pin latency) − (RX register), and e_tx = (TX
register) − (true pin→MDI latency): the timestamp errors. With a reference
master whose timestamps are at its MDI, a direct cable of delay d, and the
DUT as follower whose servo drives its offset estimate to 0:

```text
offset   θ = DUT time − reference time = −(e_rx + e_tx) / 2
delay    D = meanPathDelay of the DUT    = d + (e_rx − e_tx) / 2
so       e_rx = −θ + (D − d)        e_tx = −θ − (D − d)
new      RX baseline = RX baseline + e_rx      TX = TX − e_tx
```

PTP alone measures only D; θ needs an independent time comparison. Between
two Qubit 2 units the errors of identical hardware cancel in the offset
(only unit spread and an uncompensated SFD variation remain), so the
registers matter mainly against other device classes and other boards.

## Procedure (for the board; not done)

Equipment: a PTP grandmaster with hardware timestamps calibrated to its MDI
and a 1 PPS output; a time-interval counter or oscilloscope; a cable whose
delay d is known (measure it with a TDR, or length × the cable's velocity
factor; about 5 ns/m). The DUT needs a 1 PPS output from the fabric clock
on a test pin: the `pps` output of `../clock/ps/tunnel_clock_axi.sv`
(`../clock/README.md`, "1 PPS"). Its rising edge is 1 to 2 clock
increments after each second, and the bridge records the clock reading at
that edge: take the DUT edge time as the measured edge minus the recorded
nanoseconds and fraction (`BridgeClock::pps_edge`). The output buffer,
pin and trace delays of the PPS path are calibration terms of their own.

1. Program the start values (RX 288, TX 88) and connect the DUT port
   directly to the reference with the known cable. No switch.
2. Make the DUT a follower of the reference (Tunnel domain, the reference
   as grandmaster) and wait until it is locked for at least 60 s.
3. Record at least 16 samples, one per second: θ = reference PPS edge time
   − DUT PPS edge time (positive when the DUT is ahead), and the DUT's
   meanPathDelay. Record the SFD variation of this link (the bring-up's
   `LinkUp` event).
4. Restart auto-negotiation (or pull the cable) and repeat steps 2–3 for at
   least two more link-ups, so that the SFD compensation is checked.
5. Compute: `python3 fpga/mac/tools/latency_calibration.py measurement.json`.
   It prints the new RX baseline and TX values. It fails when the link-ups
   disagree by more than 8 ns (the SFD step): then the per-link
   compensation is wrong and the result is not usable.
6. Program the new values, repeat steps 2–4 once more and check that θ and
   D − d are within ±2 ns. Record the measurement file and the result with
   the board's serial number. Repeat for port B (its traces differ).

`measurement.json`:

```json
{
  "rx_latency_ns": 288, "tx_latency_ns": 88, "cable_delay_ns": 5.1,
  "link_ups": [
    {"sfd_variation_ns": 16, "samples": [{"offset_ns": -2.4, "mean_path_delay_ns": 14.6}]}
  ]
}
```

`rx_latency_ns` is the baseline (without the link's variation).
`python3 fpga/mac/tools/latency_calibration.py --self-test` recovers known
latencies from a synthetic measurement and checks the refusals; the FPGA
qualification runs it.

## Limits

The method assumes a symmetric cable, a reference whose own asymmetry is
known, and a PPS path whose delays are equal or measured. Temperature and
unit spread of the PHY latency are not covered; repeat on several boards
and temperatures before a production value is fixed.
