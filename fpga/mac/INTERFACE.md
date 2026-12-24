# Tunnel PL Ethernet MAC · interface v1.0

`tunnel_rgmii_mac` is an RGMII Ethernet MAC for 7-series HR banks. It runs at
1000 Mb/s full duplex only. It timestamps PTP event messages at the RGMII
pins and feeds the existing post-MAC adapters `tunnel_net_rx` and
`tunnel_net_tx`. `tunnel_mac` is the same MAC at the GMII boundary, without
I/O primitives. This file is the port and register contract; `README.md`
explains the design, the evidence and the limits.

## Clocks and reset

| Signal | Contract |
| --- | --- |
| `clk` | 125 MHz system and transmit clock, ±100 ppm (IEEE 802.3 transmit clock). All ports except RGMII receive are synchronous to it. It must be the clock that drives the TX ODDRs. |
| `txc_clk` | 125 MHz copy of `clk` for the forwarded TXC. 90 degrees late (2 ns) when the PHY adds no TX delay (`TXC_SHIFT_NS=2`, default); `clk` itself when the PHY adds the TX delay (`TXC_SHIFT_NS=0`). |
| `rgmii_rxc` | PHY receive clock on a clock-capable pin. RXD/RX_CTL must be in the same bank and clock region. |
| `rst` | Active high, synchronous to `clk`, from a register. It clears all state, counters and configuration. It also resets the RXC domain: asynchronous assertion, release on the second RXC edge. |
| IDELAYCTRL | Needed when `USE_IDELAY=1` (default): 200 MHz reference, same `IODELAY_GROUP` (`tunnel_rgmii`). |

All valid/ready transfers occur on the rising edge of `clk` when both are high.

## Parameters

| Parameter | Default | Meaning |
| --- | --- | --- |
| `TS_DEPTH` | 16 | Records per timestamp queue, 1..255 |
| `PS_RX_BYTES`, `PS_TX_BYTES` | 4096 | PS frame buffers, powers of two; RX at least 2048, TX at least 4096 |
| `TXC_SHIFT_NS` | 2 | TXC delay after the data launch edge, 0..7 ns; it enters the TX timestamp constant |
| `USE_IDELAY` | 1 | Fixed IDELAYE2 on RXC and RXD/RX_CTL |
| `RXC_DELAY_TAPS`, `RXD_DELAY_TAPS` | 6, 0 | Fixed taps, 78.125 ps each. 6 is inside the RX window of both ports of the XC7Z020 harness on -2 (2..14) and -1 (2..8) with the DP83867 RX delay off; repeat the sweep for another board or PHY. |

## Ports

| Group | Inputs | Outputs |
| --- | --- | --- |
| RGMII | `rgmii_rxc`, `rgmii_rxd[3:0]`, `rgmii_rx_ctl` | `rgmii_txc`, `rgmii_txd[3:0]`, `rgmii_tx_ctl` |
| PTP time | `ptp_seconds[47:0]`, `ptp_nanoseconds[31:0]`, `ptp_fraction[31:0]`, `ptp_now_ns[79:0]`, `ptp_time_valid`, `ptp_epoch[31:0]`, `ptp_timeline[63:0]`, `ptp_flush` | — |
| AXI4-Lite (12-bit address) | `s_axi_awaddr`, `awvalid`, `wdata`, `wstrb`, `wvalid`, `bready`, `araddr`, `arvalid`, `rready` | `awready`, `wready`, `bresp`, `bvalid`, `arready`, `rdata`, `rresp`, `rvalid` |
| PS receive stream | `m_axis_rx_tready` | `m_axis_rx_tvalid`, `m_axis_rx_tdata[7:0]`, `m_axis_rx_tlast` |
| PS transmit stream | `s_axis_tx_tvalid`, `s_axis_tx_tdata[7:0]`, `s_axis_tx_tlast` | `s_axis_tx_tready` |
| Media receive (to `tunnel_net_rx` `mac_*`) | `media_rx_ready` | `media_rx_valid`, `media_rx_data[7:0]`, `media_rx_last`, `media_rx_frame_ok`, `media_rx_path`, `media_rx_arrival_ns[79:0]`, `media_rx_packet_id[31:0]` |
| Media transmit (from `tunnel_net_tx` `mac_*`) | `media_tx_valid`, `media_tx_data[7:0]`, `media_tx_last`, `media_tx_abort` | `media_tx_ready` |
| Interrupt | — | `irq`: level, `irq_enable` and a timestamp queue is not empty |

The PTP time inputs come straight from `tunnel_disciplined_clock` outputs
`seconds`, `nanoseconds`, `fraction`, `now_ns`, `time_valid`, `epoch`,
`timeline` and `timestamp_flush`, in the `clk` domain. The value present
before edge k is the time of edge k (the clock's pre-edge reading). Frames
are captured with `ptp_time_valid` as it was at capture. `ptp_flush` empties
both timestamp queues and counts the flushed records.

Connect `tunnel_net_rx` with `mac_abort=0`: the MAC always ends a frame with
a last byte. Its `mac_ready` must not stay low; the MAC media lane holds bytes
while it is low but cannot accept more than 64 waiting bytes.

## Streams

- **PS receive:** whole Ethernet frames, destination MAC first, no preamble,
  SFD or FCS, 60..1518 bytes. Only good frames that are not media. Frames
  are stored whole before output; `tlast` marks the last byte. Backpressure is
  allowed. A frame that does not fit is dropped whole and counted.
- **PS transmit:** whole frames, destination MAC first, without FCS,
  14..1518 bytes. The MAC pads to 60 bytes and adds the FCS. Other lengths
  are dropped whole and counted. The MAC stores a whole frame before it
  starts it, so pauses inside a frame are allowed.
- **Media receive:** the `tunnel_net_rx` contract (`fpga/net/README.md`).
  Media frames are IPv4, IHL 5, UDP, not fragmented, destination port
  `media_port`, one optional 0x8100 tag. The verdict on the last byte is good
  FCS, no RX_ER, 64..1522 bytes with FCS. Arrival is the RX timestamp in
  integer nanoseconds. Packet ID is the receive frame number since reset.
- **Media transmit:** the `tunnel_net_tx` contract (`fpga/net_tx/README.md`).
  Media frames have strict priority over PS frames at each frame start.
  Abort or loss of valid inside a frame ends it with TX_ER and no FCS.

## Register map

The AXI4-Lite slave is synchronous to `clk` (use an AXI clock converter from
the PS GP port domain). It has one write and one read outstanding. A write
takes effect on the edge that issues its response; a read is not accepted
while a write is being collected, so a read issued after a write sees it.
Writes need all four byte strobes. A write to a read-only or unknown address,
or a value outside the stated range, returns SLVERR and changes nothing.
Unknown read addresses return SLVERR and zero.

| Address | Access | Field |
| --- | --- | --- |
| 0x000 | R | `0x544d4143` ("TMAC") |
| 0x004 | R | ABI version `0x00010000` (1.0) |
| 0x008 | R | RX_PIPELINE_NS = 52 |
| 0x00c | R | TX_PIPELINE_NS = 8 + TXC_SHIFT_NS |
| 0x010 | RW | Control, reset 0: [0] RX enable, [1] TX enable, [2] media lane enable, [3] RX timestamps, [4] TX timestamps, [5] path (A=0, B=1), [6] IRQ enable. Bits [31:7] must be zero. |
| 0x014 | RW | Media UDP port [15:0]; 0, 319 and 320 are refused |
| 0x018 | RW | RX latency ns [15:0], subtracted from RX timestamps |
| 0x01c | RW | TX latency ns [15:0], added to TX timestamps |
| 0x020 | R | Status: [0] RX record ready, [1] TX record ready, [2] RX queue lost a record (sticky), [3] TX queue lost a record (sticky), [4] `ptp_time_valid` |
| 0x024, 0x028 | R | RX, TX queue level |
| 0x02c, 0x030 | R | RX records lost (queue full), RX records flushed; saturating |
| 0x034, 0x038 | R | TX records lost, TX records flushed; saturating |
| 0x03c | R | [31:24] TS_DEPTH, [23:16] log2 PS_RX_BYTES, [15:8] log2 PS_TX_BYTES |
| 0x040..0x068 | R | RX counters (below) |
| 0x080..0x094 | R | TX counters (below) |
| 0x100..0x12c | R | RX queue head, words 0..11 |
| 0x130 | W | Write 1: pop the RX head. SLVERR when the queue is empty. |
| 0x140..0x16c | R | TX queue head, words 0..11 |
| 0x170 | W | Write 1: pop the TX head. SLVERR when the queue is empty. |

Control and latency values are sampled at each frame start. The queue head
does not change until its pop, so twelve single-word reads are never torn.

Counters are 32-bit and wrap. While RX is enabled, each received frame with
an SFD increments exactly one of the first six RX counters, in this order of
precedence. RX_DV without an SFD increments the preamble counter.

| Address | RX counter | Address | TX counter |
| --- | --- | --- | --- |
| 0x058 | crossing FIFO overflow in the frame | 0x080 | frames sent with FCS |
| 0x048 | RX_ER inside the frame | 0x084 | media frames sent |
| 0x04c | runt: under 64 bytes with FCS | 0x088 | PS frames sent |
| 0x050 | oversize: over 1522 bytes with FCS | 0x08c | media frames aborted (TX_ER) |
| 0x044 | FCS error | 0x090 | PS frames dropped at input (length) |
| 0x040 | good | 0x094 | TX timestamp records made |
| 0x054 | preamble error (RX_DV without SFD) | | |
| 0x05c | frames given to the media lane (good or flagged) | | |
| 0x060 | frames delivered to the PS stream | | |
| 0x064 | good PS frames dropped: PS buffer full | | |
| 0x068 | RX timestamp records made | | |

## Timestamp record

The 374-bit record has the layout of `tunnel_disciplined_clock`
`rx_timestamp_data`. Word n of the head is bits [32n+31:32n]; word 11 holds
bits [373:352] in bits [21:0].

| Bits | Field |
| --- | --- |
| 31:0 | fractional ns (2^-32 ns) |
| 63:32 | nanoseconds within the second |
| 111:64 | PTP seconds48 |
| 112 | valid: `ptp_time_valid` at capture, and the compensated time is in range |
| 176:113 | cookie: [31:0] frame index on its stream since reset; [32] TX source (0 PS, 1 media); other bits zero |
| 192:177 | PTP sequenceId |
| 196:193 | PTP messageType |
| 197 | path (control bit 5) |
| 277:198 | sourcePortIdentity (clockIdentity64, portNumber16) |
| 309:278 | `ptp_epoch` at capture |
| 373:310 | `ptp_timeline` at capture |

RX index: the frame's position on `m_axis_rx`, counting from 0 after reset.
TX index: the frame's position among frames accepted from `s_axis_tx`.

## Timestamp points and constants

| Direction | Point | Value |
| --- | --- | --- |
| RX | RXC rising edge at the FPGA pin that starts the first nibble after the SFD | time at the capture edge − 52 ns − RX latency register |
| TX | TXC rising edge at the FPGA pin with the first nibble after the SFD | time at the launch register edge + 8 ns + TXC_SHIFT_NS + TX latency register |

RX error against the pin time is in (−4, +4] ns in simulation: the capture
edge depends on the RXC/`clk` phase. TX has no quantization. Board, PHY and
clock-buffer delays are not in these constants; set them in the latency
registers after a calibration (`README.md`).

# PS frame port · interface v1.0

`tunnel_mac_frame_port` connects the MAC's PS streams to the PS without
DMA: one received frame and one frame to send, each in a 1536-byte AXI4-Lite
window. It is new and does not change any `tunnel_mac` or
`tunnel_rgmii_mac` port. The PS driver is `tunnel_host::mac::device`.

## Ports

| Group | Inputs | Outputs |
| --- | --- | --- |
| Clock, reset | `clk`, `rst` (the MAC's `clk` and `rst`) | — |
| AXI4-Lite (12-bit address) | as `tunnel_mac` | as `tunnel_mac` |
| From `tunnel_mac` `m_axis_rx_*` | `s_axis_rx_tvalid`, `s_axis_rx_tdata[7:0]`, `s_axis_rx_tlast` | `s_axis_rx_tready` |
| To `tunnel_mac` `s_axis_tx_*` | `m_axis_tx_tready` | `m_axis_tx_tvalid`, `m_axis_tx_tdata[7:0]`, `m_axis_tx_tlast` |
| Interrupt | `mac_irq` (the MAC's `irq`) | `irq`: level, see control |

Use the same `rst` as the MAC: the frame indices below then equal the MAC
timestamp cookies.

## Register map

AXI rules as for `tunnel_mac` (full-word writes, SLVERR for unknown,
read-only and write-only addresses and bad values, SLVERR reads return 0).
A read of the RX window returns its data one cycle later than a register
read; the bus protocol is unchanged.

| Address | Access | Field |
| --- | --- | --- |
| 0x000 | R | `0x544d4650` ("TMFP") |
| 0x004 | R | ABI `0x00010000` |
| 0x008 | RW | Control, reset 0: [0] IRQ while an RX frame is held, [1] pass `mac_irq` to `irq` |
| 0x00c | R | Status: [0] RX frame held, [1] TX busy, [2] `mac_irq` |
| 0x010 | R | Length of the held RX frame (60..1518 bytes), 0 when none |
| 0x014 | R | RX index: the held frame's position on the MAC's PS receive stream since reset (= its RX record cookie) |
| 0x018 | W | Write 1: release the held frame (the index increments). SLVERR when none is held. |
| 0x01c | W | TX send: the frame length, 14..1518. Sends bytes 0..length−1 of the TX window. SLVERR while TX is busy. |
| 0x020 | R | TX index: the index of the next frame sent (= its TX record cookie) |
| 0x024 | R | RX frames dropped because longer than the window (never from `tunnel_mac`) |
| 0x400..0x9ff | R | RX window: word n = frame bytes 4n..4n+3, byte 4n in bits 7:0 |
| 0xa00..0xfff | W | TX window, same layout. SLVERR while TX is busy. |

The port takes the next RX frame from the MAC only after a release; the
MAC holds later frames in its 4 KiB PS buffer and drops (and counts) what
does not fit. TX busy clears when the MAC has accepted the frame's last
byte. Throughput is set by PS register access: about 380 reads per
1518-byte frame. It is for non-media traffic (PTP, ARP, IGMP, control,
discovery), not for bulk data.
