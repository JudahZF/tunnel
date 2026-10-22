# USB4 Version 2.0 and Tunnel latency

> **Decision, 19 October 2026 (Judah):** USB4 is not a Tunnel mode. Very-low-latency system-to-system links will be a separate protocol, planned elsewhere. No packet time 1 and no latency measurement work in Tunnel for now.

Research note, 19 October 2026. No code or spec changes. Sibling notes in this folder cover video, lighting and USB4 v2 capacity. This note covers latency and time sync. It touches throughput only where throughput changes latency.

Terms used here:

- **Link term**: the part of the latency budget that depends on the link rate (serialization and the frame that blocks a queue).
- **USB4 net**: IP over a USB4 or Thunderbolt cable between two hosts. On Linux this is the `thunderbolt-net` driver.
- **Stamping delay**: the time from packet arrival at the host controller to the moment the OS takes the software receive timestamp.
- **TMU**: the USB4 Time Management Unit, the time sync hardware in every USB4 router.
- **PTM**: PCIe Precision Time Measurement.

## Summary

- On FPGA devices the link is not the dominant term. With packet time 3 on a direct cable, packetization is 31.25 µs of a 47.65 µs budget. 80 Gbps cuts the budget from 5 samples (52 µs) to 4 samples (42 µs). 10 GbE gives the same 4 samples. Packet time 1 on plain 1 GbE gives 2 samples (21 µs). That is a larger gain than any link change.
- Qubit 1 and Qubit 2 (XC7Z010, XC7Z020) have no transceivers and no PCIe block. They cannot use USB4 in any form [X1]. A USB4 Qubit is a new hardware generation.
- On PCs the link term is under 1 % of the 1.5 ms default host latency. Clock error (2 × 100 µs), host scheduling, the 125 µs cycle step and stamping delay dominate.
- USB4 net does not reduce host clock error by default. `thunderbolt-net` has no hardware timestamps, no XDP and no coalescing control. It sets a fixed 128 µs interrupt throttle on both rings [L1, L2]. Under Tunnel packet rates this can add up to 128 µs of one-sided stamping delay (not measured).
- Tuned USB4 net is fast: about 18 to 20 µs round trip after the throttle is removed by a kernel patch [C1]. Linux 7.2 adds USB4STREAM, a raw stream device with a configurable throttle and a busy-poll mode [L3].
- USB4 TMU hardware is very accurate: 2 ns (HiFi) or 4 ns (LowRes) per link, and the spec defines time sync between two hosts [U1 §7.5, §7.6.2]. But Linux does not expose TMU time to software and does not implement inter-domain time sync [L4, L7]. So TMU cannot help Tunnel today.
- The one USB4 path to hardware-quality time on a PC is PCIe PTM through a PCIe tunnel. The USB4 spec names "a USB4 Device that uses PCIe PTM for audio" as a use case [U1 §7.3]. This needs a PCIe-attached Quanta device and custom drivers.
- **Recommendation:** do not add a USB4 mode to the spec now. First measure the unchanged host library over USB4 net against 1 GbE on the same two Linux PCs. Measure the PTP delay spread, the servo offset against a hardware-timestamped reference, cycle lateness and arrival margins.

## Latency budget today

### Hardware class (FPGA), from [08-network.md](../../spec/08-network.md) section 6

Formula: `B_µs = P + T_tx + h × (t_f + t_fab + t_blk) + (h + 1) × t_link + E + e_clk + m_rx`. Values for 96 kHz, packet time N = 3, 128 channels in one flow (frame w = 1238 bytes). The 80 Gbps column is a model only: it uses the same frame size and assumes Ethernet-like switches. USB4 has no switches.

| Term | Meaning | 1 GbE | 80 Gbps | Shrinks with a faster link? |
| --- | --- | ---: | ---: | --- |
| P | Packetization, N / R | 31.25 µs | 31.25 µs | No |
| T_tx | Sender serialization, t(w) | 9.904 µs | 0.124 µs | Yes |
| t_f (per switch) | Store-and-forward of this frame | 9.904 µs | 0.124 µs | Yes |
| t_fab (per switch) | Switch fabric latency | 2.8 µs | 2.8 µs | No (switch property) |
| t_blk (per switch) | One best-effort frame in transmission, t(1542) | 12.336 µs | 0.154 µs | Yes |
| t_link (per link) | Propagation, 100 m | 0.5 µs | ~0 (1 m cable) | No (cable length) |
| E | Egress convergence (section 7) | up to 31.2 µs in the spec example | ÷ 80 | Yes |
| e_clk | Clock error, 2 × bound A | 1 µs (TC) or 10 µs | same | No |
| m_rx | Receiver margin and fixed processing | 5 µs | same | No |
| **Direct cable** | B_µs, then B in samples | 47.65 → 5 smp (52.1 µs) | 37.87 → 4 smp (41.7 µs) | |
| **3 switches** | | 124.27 → 12 smp (125 µs) | 48.61 → 5 smp (52.1 µs) | |

The arithmetic for serialization of the 1238-byte frame (8 × w / rate):

| Link | t(1238 B) | t(1542 B) blocking frame |
| --- | ---: | ---: |
| 1 GbE | 9.904 µs | 12.336 µs |
| 10 GbE | 0.990 µs | 1.234 µs |
| 25 GbE | 0.396 µs | 0.493 µs |
| 80 Gbps | 0.124 µs | 0.154 µs |

On USB4 the frame travels in transport layer packets of 4-byte header plus 1 to 256 bytes payload [U1 §5.1.2]. A 1238-byte frame needs 5 packets, so 20 extra bytes. PAM3 coding and RS-FEC add a few percent more (not computed). The effect is under 0.01 µs.

### Host class (PC), from [02-timing.md](../../spec/02-timing.md) and [09-device-profiles.md](../../spec/09-device-profiles.md)

The spec does not budget host-class flows term by term (08 §6.3). It gives one declared latency: 144 samples (1.5 ms) at 96 kHz, under a 2 ms target. These are the terms that use it:

| Term | Value in the spec | Source | Shrinks with a faster link? |
| --- | --- | --- | --- |
| Packetization (N = 12) | 125 µs | 09 §1.1, 05 ROUTE-37 | No |
| Send handoff | Block of B samples at cycle start; send SHOULD be within 250 µs | TIME-38, TIME-39, PROF-16 | No |
| Serialization (N = 12, 40 ch, 1526 B) | 12.2 µs at 1 GbE | 08 §6.1 formula | Yes: 0.15 µs at 80 Gbps |
| Switch hops | about 25.5 µs per switch at 1 GbE | 08 §6.2 | Mostly |
| Clock error | 2 × 100 µs = 200 µs | 02 §8, bound A | No |
| Receive stamping | Most precise OS stamp; NAPI deferral holds Sync stamps 60 to 90 µs above the floor | TIME-42, TIME-53, TIME-54 | No (driver and OS) |
| Deadline step | Deadline is the cycle start, (L mod B); B = 12 gives 125 µs steps | TIME-43, PROF-15 | No |
| Host scheduling | Not bounded; cycle lateness is reported | PROF-38, PROF-39 | No |
| App buffering | Outside the Tunnel handoff (for example PipeWire offset O ≥ 2Q) | PROF-49 | No |

Evidence from the repo: on one Linux machine over UDP loopback (same clock, no NIC), the minimum arrival margin was 1477 µs of the declared 1500 µs ([results.json](../../plans/2026-10-08-tunnel-sandbox/results.json), `latency_check`). So the stack itself used about 23 µs. The rest of the 1.5 ms is reserve for clock error, real NIC stamping and scheduling. The recent observer patches (TIME-53, TIME-54, delay-floor rules) all fight stamping delay, not the wire.

## What a faster link changes

- **Hardware class:** a faster link removes T_tx, t_f, t_blk and E. On a direct cable that is 9.8 µs of 47.65 µs: one sample less. Through 3 switches it removes about 76 µs: 12 samples become 5 (if 80 Gbps switches existed). 10 GbE already gets most of this: 4 samples direct, 6 through 3 switches.
- **Packet time dominates.** With N = 1 (not in the spec today) at 96 kHz, 128 channels, frame 470 bytes: direct cable 20.68 µs → 2 samples on 1 GbE, 10 GbE or 80 Gbps. Through 3 switches: 8 samples at 1 GbE, 4 at 10 GbE, 3 at 25 or 80 Gbps. The load at N = 1 is 361 Mb/s per direction, which fits 1 GbE.
- **Host class:** a faster link removes about 12 µs of serialization. That is 0.8 % of 1.5 ms. The link does not shrink clock error, stamping delay, the cycle step or scheduling.
- **Honest result:** the link is not the dominant term on either class. A faster link pays only when there are switches, many converging flows, or a much smaller packet time.

## USB4 latency findings

### Transport and routers

- USB4 v2 runs 80 Gbps symmetric or 120/40 Gbps asymmetric with PAM3 [U4]. Each transport layer packet is a 4-byte header and 1 to 256 bytes of payload [U1 §5.1.2]. At 80 Gbps one full packet is about 26 ns on the wire.
- The spec does not give a router or PCIe adapter latency. It says that PCIe adapter buffering "balances the tradeoff between PCIe tunneling performance and PCIe link latency" and is implementation specific [U1 §11.1.3]. Per-hop router latency: **unverified**.
- PCIe itself: a NIC loopback of a 128-byte payload takes about 1000 ns round trip, and PCIe is about 900 ns of that [P1]. Treat a PCIe tunnel as "about 1 µs plus unknown router latency".

### Host-to-host: USB4 net

- `thunderbolt-net` uses the host interface in frame mode: frames of up to 4 KiB, split into tunnelled packets, with end-to-end flow control on by default [L1, U3]. A Tunnel frame (under 1.5 KB) fits one 4 KiB frame.
- It sets `TBNET_THROTTLING` = 128 000 ns on the TX and RX rings [L1]. The host controller applies throttling in 256 ns steps [L2]. The constant is in the source; there is no module parameter and no ethtool coalescing operation. The only ethtool operation is `get_link_ksettings` [L1].
- Consequences: no `get_ts_info`, so only software timestamps. No `ndo_bpf`, so AF_XDP runs only in generic (copy) mode. The driver uses NAPI with `napi_gro_receive` [L1], so socket busy polling may work (**unverified**).
- Measurements (community, first-hand, not vendor data) [C1]: two Strix Halo PCs, kernel 6.17, TCP 1-byte ping-pong: USB4 average 17 to 20 µs, minimum 14 to 17 µs; direct Ethernet 21 to 23 µs; switched Ethernet 32 to 40 µs. A patched `thunderbolt` module with throttle 0 gave `ping -f` round trip 18 to 19 µs, maximum 684 µs. A controller wake of 0.7 ms fell to about 0.2 ms with `pm_qos_resume_latency_us`. Throughput stayed at 10 to 11 Gb/s per direction.
- Note: a throttle is a minimum interval between interrupts, so an idle ping does not see it. Tunnel sends 8 000 to 32 000 packets/s per flow, so under load packets and PTP messages can wait up to 128 µs. This is expected from the design, but **not measured**.
- Kernel bypass over USB4 [C2]: a custom ibverbs module measured about 7 µs one way (`ib_write_lat`, 64 B). Soft RoCE over `thunderbolt-net` measured about 65 µs. A forum user reports 1.5 µs with a custom driver (**unverified**) [C1].
- USB4STREAM (Linux 7.2, `CONFIG_USB4_STREAM`, module `thunderbolt_stream`) [L3]: `/dev/tbstreamX` character devices, configured by configfs. Defaults: 256-entry rings, throttle 8192 ns. A `busy_poll` attribute runs the rings with no interrupts. 4 KiB DATA packets, end-to-end flow control mandatory, no IP and no timestamp API. This machine's kernel (7.2.10) builds it as a module.

### macOS and Windows

- macOS: IP over Thunderbolt ("Thunderbolt Bridge"), DHCP or manual IPv4 [A1]. macOS 26.2 adds RDMA over Thunderbolt 5, Mac to Mac only, enabled in Recovery with `rdma_ctl enable` [A2]. Reported latency fell from 300 µs to under 50 µs; the source is an MLX all-reduce benchmark, not a raw latency test [A2, A3]. TCP over Thunderbolt crashed under load on prerelease software [A2].
- Windows 11: the built-in connection manager includes `USB4P2PNetAdapter.sys`. It assigns a link-local IPv4 address (169.254.0.0/16) on connect [M1, M2]. This matches Tunnel's direct-cable model (08 §2). Timestamping and interrupt moderation of this adapter: **unverified**.

### Comparison

| Path | One-way or round trip | Timestamps | Source |
| --- | --- | --- | --- |
| USB4 net, stock Linux | 17 to 20 µs RTT (TCP ping-pong, idle) | Software | [C1] |
| USB4 net, throttle patched to 0 | 18 to 19 µs RTT (`ping -f`) | Software | [C1] |
| RDMA over USB4 (custom module) | about 7 µs one way | None reported | [C2] |
| Direct Ethernet, kernel stack | 21 to 23 µs RTT (same PCs) | NIC dependent | [C1] |
| 10/25 GbE, AF_XDP zero-copy, busy poll | 6.5 to 10 µs one way, incl. 5 to 10 µs tracing | NIC hardware (PHC) | [P2] |
| PCIe NIC loopback (kernel bypass) | about 1 µs RTT, PCIe about 0.9 µs | Hardware | [P1] |

## Time sync over USB4

### What the USB4 TMU does

- Every router keeps a local time counter. The host router is the grandmaster of its domain. Routers sync by handshakes on each link: LowRes (one message per 1 ms, one direction) or HiFi (every 16 µs) [U3]. USB4 v2 adds an enhanced uni-directional mode [U1, L4].
- Accuracy: Dynamic noise per link at most 2 ns (HiFi) or 4 ns (LowRes). Static offset at most 8 ns per link for bi-directional and enhanced uni-directional handshakes. Convergence within 50 ms, and within 100 µs after a CLx pause [U1 §7.5, Table 7-13].
- Uses: DisplayPort clock recovery, USB 3 timestamp correction, and PTM time restoration for tunnelled PCIe [U1 §11.2.4, U3].
- Inter-domain: the spec defines time sync between two hosts. A connection manager selects one domain as the time source and sets the IDTR and IDTI bits on each inter-domain link [U1 §7.6.2].
- Optional pins: TMU_CLK_OUT sends host router time as a serial stream (recommended every 16 µs). The spec names "synchronizing multiple audio sampling devices" as a use. TMU_CLK_IN can sync a host router to an external source [U1 Appendix D].

### What Linux does with it

- Linux enables the TMU for tunnelling. On two v2 routers it uses enhanced uni-directional MedRes mode, which allows all CLx states. It raises first-level routers to HiFi only when a DisplayPort tunnel starts [L5].
- Linux reads router time only through configuration space, to post time to a new router [L4]. It does not expose TMU time as a PTP hardware clock. I found no IDTR or IDTI definitions in `tb_regs.h` and no TMU code in `xdomain.c` [L7]. So Linux has no inter-domain time sync.
- I found no PTM code and no DROM time-sync request handling in the Linux thunderbolt driver (`tunnel.c`, `tb.c`, `eeprom.c`, `tmu.c`). The PCI core handles PTM itself.
- macOS and Windows use of inter-domain TMU: **unverified**.

### Can USB4 beat software PTP on 1 GbE?

| Method | Expected PC clock error | Status |
| --- | --- | --- |
| Software PTP over 1 GbE (today) | Bound A = 100 µs; Sync stamps 60 to 90 µs above the floor | Spec and repo evidence |
| Software PTP over stock USB4 net | Similar or worse: up to 128 µs one-sided stamp delay under load | Expected, not measured |
| Software PTP over tuned USB4 net (throttle low, busy poll) | Perhaps 10 to 20 µs, from 18 µs RTT with 3 µs deviation [C1] | **Unverified** for PTP |
| USB4 TMU between hosts | 2 to 4 ns per link in hardware | Not usable: no OS access, no Linux inter-domain support |
| PCIe PTM through a USB4 PCIe tunnel | Sub-microsecond class (spec intends it for audio) | Needs a PCIe device; Linux PTM for tunnels not verified |
| NIC with hardware timestamps (PCIe or in a USB4 dock) | Microsecond class with a PHC (for example `igc`, `atlantic` drivers) [L10] | Allowed today by PROF-13 |

There are no hardware timestamps on `thunderbolt-net`. The cheapest way to cut host clock error is not USB4. It is a NIC with hardware timestamps, which PROF-13 already allows. A USB4 dock with such a NIC is PCIe tunnelling, so it keeps those timestamps (**unverified** per dock).

## Options to cut latency

Gains are at 96 kHz. "Host" means host class.

| Option | Estimated gain | Cost | Spec impact |
| --- | --- | --- | --- |
| 1. Run Tunnel unchanged over USB4 net (Linux, macOS, Windows) | Host: about 12 µs serialization, no switches. Under 1 % of 1.5 ms. Can lose time to the 128 µs throttle. | None. Measure only. | None. NET-05 is met. Maybe an informative note in 08 §5 on CLx and runtime PM, like NET-18 for EEE. |
| 2. Cut stamping delay on Linux USB4 net: lower throttle, busy poll | Removes up to 128 µs one-sided stamp delay. May let host clock error fall well below 100 µs (**unverified**). | Kernel patch or upstream module parameter. One CPU core for busy poll. Linux only. | Informative text in 09 §4.4 and §4.5; note in 02 TIME-53. |
| 3. Tighter host sync, then a smaller host latency | If clock error falls from 200 µs to about 20 µs, host latency could fall by about 180 µs (144 → about 127 samples), if scheduling allows. | Measurement, then a new host sub-bound. Hardware-timestamp NICs give it without USB4. | 02 §8 accuracy table and TIME-32; 09 §1.1 class table; 08 §3 key 1 default; 10 §6.3 TM-HOST-03. |
| 4. Packet time 1 for hardware class | Direct cable 5 → 2 samples (52 → 21 µs), on 1 GbE. 3 switches 12 → 8 samples at 1 GbE. Not USB4 specific. | 3 × the packet rate (96 000/s per flow), 18 % header overhead (361 Mb/s for 128 ch), more FPGA packet work. e_clk + m_rx become about 30 % of the budget. | README constants (packet times, 485 channels per flow); 01 frame rule; 02 TIME-03; 05 ROUTE-37; 08 §6.1, §6.3, §8; 09 PROF-03 and Qubit 2 profile; 10 TM-HW-01. |
| 5. Point to point, no switches | Hardware class at 1 GbE: about 25.5 µs per switch (3 switches: 125 → 52 µs). Host: small. | Topology: fan-out is the number of ports; short cables. USB4 forces this. | None. Direct cable is in 08 §2. |
| 6. USB4STREAM raw transport instead of IP | No IP stack; throttle 8 µs or none in busy poll. Perhaps tens of µs less stamping delay. | Linux 7.2+ to Linux only. No multicast, no mDNS, no timestamps API. New PTP mapping. | 01 new transport binding; 02 §4 PTP transport; 06 discovery; 08 §2 network model. High. |
| 7. Quanta device as a PCIe endpoint over USB4 (DMA ring, PTM) | PC to device path about 1 µs plus router latency. PTM gives the PC hardware-quality time. PC latency then set by the OS audio buffer. | Very high: new FPGA with PCIe and transceivers, a USB4 device controller (Intel JHL9480 lists PTM [I1]), drivers for macOS, Windows and Linux. Not possible on XC7Z020 [X1]. | No wire change. New profile in 09 §5 (PC attached through a device); possibly a PTM-synced class in 02 §8; new measurement in 10 §6. |
| 8. AF_XDP and busy polling on the host | On a 10/25 GbE NIC with zero-copy: one-way 6.5 to 10 µs [P2], steadier stamps; tens of µs off the receive path. On USB4 net: generic mode only, small gain. | Per-NIC support, Linux only, one CPU core. | None normative. Informative in 09 §4.4. |

## Risks

- **CLx link power states.** Linux enables CLx by default (`thunderbolt.clx`, default true) on device links. It never enables CLx on inter-domain (host-to-host) links [L6]. Exit times from the spec: CL0s warm-up up to 50 µs, CL1 up to 21 µs, CL2 up to 250 µs, plus 3 × training transition (up to 7 µs at a host router) and retimer terms [U1 Table 4-72, U2]. So one CL0s exit can take about 70 µs. That is more than the whole hardware-class direct-cable budget (52 µs). Bi-directional HiFi time sync blocks low-power entry [U1 §7.3]. Mitigation: `thunderbolt.clx=0` or steady traffic. This is the USB4 version of NET-09 (EEE).
- **Host controller runtime PM.** A forum measurement shows a 0.7 ms wake, cut to 0.2 ms with `pm_qos_resume_latency_us` [C1] (**unverified** on other hardware).
- **Interrupt throttle.** 128 µs in `thunderbolt-net` is a compile-time constant [L1]. Every Linux user needs a patched kernel to change it.
- **Hot-plug.** XDomain login waits `TBNET_LOGIN_DELAY` = 4.5 s and retries up to 60 times [L1]. Link-up takes seconds. Unplug is a link loss. Qubit 2 ships single-link (09 §5.1), so there is no A/B path to ride through it.
- **Firmware and controllers.** Intel, AMD and Apple host routers differ. Windows 11 requires the Microsoft connection manager [M2]. Vendor behaviour for TMU modes, CLx and throttling: **unverified**.
- **Security trade-offs.** The best forum results used `iommu=pt` and `usb4_dma_protection=off` [C1]. Tunnel must not ask users to turn off DMA protection.
- **OS support.** Linux: USB4 net everywhere, USB4STREAM from 7.2. Windows 11: USB4 P2P network adapter. macOS: IP over Thunderbolt, RDMA Mac to Mac on Thunderbolt 5 only. No OS gives software access to TMU time.
- **Stability.** TCP over Thunderbolt crashed two Macs under load on prerelease macOS [A2].

## Recommendation

1. **No USB4 mode in the Tunnel spec now (YAGNI).** On FPGA devices the link is not the dominant term, and Qubit 2 cannot do USB4. On PCs the link term is under 1 %; clock error and scheduling dominate.
2. **Smallest viable first step: measure, change nothing.** Use two Linux PCs with USB4 v2 ports (Thunderbolt 4 is acceptable for a first run). Connect them with a direct USB4 cable and also with direct 1 GbE. Run the unchanged host library on each link in turn. Add a hardware-timestamped link (for example Intel i226 with `ptp4l` and `phc2sys`) as the truth reference for the clock offset.
3. **What to measure first, in order:**
   - The PTP delay spread on each link: median minus minimum of the Sync and Delay_Req delays. This spread drives the TIME-54 weights and the host clock error.
   - The servo offset against the reference, as TM-HOST-03.
   - Cycle lateness (PROF-39) and arrival margins (TM-HOST-02).
   - A UDP round-trip histogram at Tunnel packet rates (8 000 and 32 000 packets/s), not idle ping.
   - The same with the throttle patched from 128 µs to 8 µs, to size the throttle effect.
4. **If the spread is far below 100 µs**, propose a tighter host sub-bound (option 3). It also helps hosts with hardware-timestamp NICs, which may be the larger and cheaper win.
5. **Separate decision, not USB4:** evaluate packet time 1 for hardware class (option 4). It gives the largest FPGA gain and works on 1 GbE.
6. **Long term (bold):** a next-generation Qubit could attach to a PC as a PCIe device over USB4 with PTM (option 7). The USB4 spec names this use. It is the only path that gives a PC hardware-quality time. Decide it with the capacity note's next-generation Qubit question.

## Open questions

- Does the host controller throttle act as a minimum interrupt interval (no delay for isolated packets) or as a fixed delay? Measure under load.
- Does `SO_BUSY_POLL` or `SO_PREFER_BUSY_POLL` work on `thunderbolt-net`?
- Windows `USB4P2PNetAdapter` and macOS Thunderbolt Bridge: interrupt moderation, and timestamp support (`SIO_TIMESTAMPING`, `SO_TIMESTAMP` quality)?
- Does any host or device controller (for example JHL9480) bring out TMU_CLK_OUT on a pin?
- Will Linux add inter-domain time sync (IDTR/IDTI) or a PTP hardware clock for TMU time?
- What is the per-hop latency of a USB4 router for PCIe tunnels? No primary number found.
- Is the enhanced uni-directional MedRes TMU mode that Linux picks on v2 links accurate enough for PTM audio? The spec suggests bi-directional HiFi for that case [U1 §7.3].

## Sources

Tunnel repo (internal): [spec/02-timing.md](../../spec/02-timing.md) (§8, TIME-38 to TIME-45, TIME-53, TIME-54), [spec/08-network.md](../../spec/08-network.md) (§2 to §8), [spec/09-device-profiles.md](../../spec/09-device-profiles.md) (§1, §4, §5), [spec/10-conformance.md](../../spec/10-conformance.md) (§6), [Linux sandbox results](../../plans/2026-10-08-tunnel-sandbox/results.json), git log patches 10 to 21. Qubit platform plan: `../qubit/plans/2026-10-13-qubit-platform-plan.html` (Qubit 2 is an XC7Z020 with 1000BASE-T PHYs on PL pins).

Linux kernel, mainline at commit `c03c1a14507d`, read 19 October 2026:

- [L1] `drivers/net/thunderbolt/main.c`: https://github.com/torvalds/linux/blob/master/drivers/net/thunderbolt/main.c
- [L2] `drivers/thunderbolt/nhi.c` (`tb_ring_throttling`, 256 ns steps): https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/nhi.c
- [L3] `drivers/thunderbolt/stream.c` and `Kconfig` (USB4STREAM): https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/stream.c
- [L4] `drivers/thunderbolt/tmu.c`: https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/tmu.c
- [L5] `drivers/thunderbolt/tb.c` (`tb_enable_tmu`, `tb_increase_tmu_accuracy`): https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/tb.c
- [L6] `drivers/thunderbolt/clx.c`: https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/clx.c
- [L7] `drivers/thunderbolt/tb_regs.h` and `xdomain.c`: https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/tb_regs.h
- [L8] Kernel admin guide, USB4 and Thunderbolt: https://docs.kernel.org/admin-guide/thunderbolt.html
- [L9] Kernel NAPI and busy polling: https://docs.kernel.org/networking/napi.html
- [L10] `igc` PTP and PTM cross-timestamps: https://github.com/torvalds/linux/blob/master/drivers/net/ethernet/intel/igc/igc_ptp.c ; `atlantic` PTP: https://github.com/torvalds/linux/blob/master/drivers/net/ethernet/aquantia/atlantic/aq_ptp.c

USB-IF:

- [U1] USB4 Specification Version 2.0, November 2025 package: https://www.usb.org/document-library/usb4r-specification-v20 (§5.1.2 packet format; §7.3 time sync handshakes and implementation note; §7.5 and Table 7-13 accuracy; §7.6.2 inter-domain setup; §11.1.3 PCIe flow control; §11.2.4 PTM; Table 4-72 CLx timing; Appendix D STLP)
- [U2] USB4 2.0 ECN "Adding Timing Requirements for CLx Exit" (in the [U1] package)
- [U3] USB-IF DevDays 2019, "USB4 Time Synchronization, Host Interface, Connection Manager, TBT3": https://www.usb.org/sites/default/files/D2T1-3%20-%20USB4%20Time%20Sync%20-%20Host%20Interface%20-%20CM%20-%20TBT3.pdf
- [U4] USB Promoter Group, USB4 Version 2.0 announcement: https://www.usb.org/sites/default/files/2022-09/USB%20PG%20USB4%20Version%202.0%2080Gbps%20Announcement_FINAL.pdf

Vendors:

- [I1] Intel JHL9480 Thunderbolt 5 Accessory Controller (PCIe x4 Gen 4, PTM): https://www.intel.com/content/www/us/en/products/sku/225919/intel-jhl9480-thunderbolt-5-accessory-controller/specifications.html
- [X1] AMD Zynq 7000 SoCs (Z-7010 and Z-7020: no transceivers): https://www.amd.com/en/products/adaptive-socs-and-fpgas/soc/zynq-7000.html ; DS190: https://docs.amd.com/api/khub/documents/juMnxca71Tf2gfjmNyjM8A/content
- [M1] Microsoft, USB4 inter-domain connections: https://learn.microsoft.com/en-us/windows-hardware/design/component-guidelines/usb4-interdomain-connections
- [M2] Microsoft, Introduction to the USB4 connection manager in Windows: https://learn.microsoft.com/en-us/windows-hardware/design/component-guidelines/usb4-intro-to-connection-manager
- [A1] Apple, Use IP over Thunderbolt to connect Mac computers: https://support.apple.com/guide/mac-help/ip-thunderbolt-connect-mac-computers-mchld53dd2f5/mac
- [A2] Jeff Geerling, "1.5 TB of VRAM on Mac Studio – RDMA over Thunderbolt 5", 18 Dec 2025 (first-hand, Apple-loaned hardware): https://www.jeffgeerling.com/blog/2025/15-tb-vram-on-mac-studio-rdma-over-thunderbolt-5/
- [A3] MLX pull request 2808, "Thunderbolt RDMA communications backend": https://github.com/ml-explore/mlx/pull/2808

Measurements and papers:

- [C1] Level1Techs forum, "Benchmarking USB4 performance on Strix Halo", Jan to May 2026 (community, first-hand; not peer reviewed): https://forum.level1techs.com/t/benchmarking-usb4-performance-on-strix-halo/245299
- [C2] Hellas AI, "thunderbolt-ibverbs: We have InfiniBand at home", 28 May 2026: https://blog.hellas.ai/blog/thunderbolt-ibverbs/
- [P1] Neugebauer et al., "Understanding PCIe performance for end host networking", SIGCOMM 2018: https://www.cl.cam.ac.uk/research/srg/netos/projects/pcie-bench/neugebauer2018understanding.pdf
- [P2] Castillon du Perron et al., "Understanding Delays in AF_XDP-based Applications", 2024: https://arxiv.org/abs/2402.10513 ; https://hal.science/hal-04458274v1/document
