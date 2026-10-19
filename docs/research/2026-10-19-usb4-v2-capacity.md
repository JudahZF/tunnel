# USB4 Version 2.0 and Tunnel capacity

> **Decision, 19 October 2026 (Judah):** USB4 is not a Tunnel mode. Very-low-latency system-to-system links will be a separate protocol, planned elsewhere. Tunnel stays at 1 GbE (no 10 GbE profile) and adds a 256×256 high-channel-count mode.

Research note, 19 October 2026. No code or spec changes. Sibling notes in this folder cover video, lighting and USB4 v2 latency. This note covers latency only where it limits capacity.

Terms used here:

- **Capacity**: the number of audio channels (and video bandwidth) that one link or one device can carry per direction.
- **Link rate**: the signalling rate that a standard names (for example 80 Gbps).
- **Achieved throughput**: the rate that software gets in a measurement.
- **USB4 net**: IP over a USB4/Thunderbolt cable between two hosts (Linux `thunderbolt-net`, "USB4NET", formerly Apple ThunderboltIP).
- **PCIe tunnel**: a PCIe link that USB4 carries from a host to a device.

## Summary

- USB4 v2 gives 80 Gbps symmetric, or 120/40 Gbps asymmetric, with PAM3 signalling. It tunnels USB 3 (above 20 Gbps), DisplayPort 2.1 and PCIe 4.0. Thunderbolt 5 is Intel's certified USB4 v2 profile. Intel gives 64 Gbps as the maximum for both its PCIe data and Thunderbolt networking.
- Two paths could carry Tunnel. **USB4 net** carries Tunnel's UDP/IPv4 packets with no change, but only between hosts and only as host class: the driver has no hardware timestamps. A **PCIe tunnel to an FPGA** turns a Qubit into a PCIe device of one PC. That is a local bus, not a network, and it needs a custom driver on each OS.
- The one public Linux USB4 net measurement is about 15.3 Gbit/s (iperf3, Sept 2026, link speed not stated). That is less than a quarter of the 64 Gbps maximum.
- Today Tunnel uses 317 Mb/s for 128 × 128 at 96 kHz. That is 32 % of 1 GbE. 1 GbE can carry about 400 channels per direction at 96 kHz, 24-bit. 10 GbE can carry about 4 000, and the 64 Gbps USB4 v2 maximum about 26 000.
- The link does not limit channel count. These limit it first: the host packet rate (about 200 packets/s per channel at 96 kHz), the Qubit 2 block RAM, and Lambda's 128 × 128 mixer size.
- USB4 has no switches. It is a point-to-point host/router tree, five USB4 router levels deep at most. Passive 80 Gbps cables are about 1 m long. This does not fit Tunnel's model of many devices, switches, multicast, one PTP master and A/B paths. At best, USB4 is a host-attach local link.
- Qubit 1 and Qubit 2 (XC7Z010/XC7Z020) have no serial transceivers and no PCIe block. They cannot do USB4 in any form. A future Qubit would need an FPGA with PCIe Gen3/Gen4 x4 and an external USB4 controller chip (Intel JHL9480 or ASMedia ASM2464PDX).
- **Recommendation:** do not add USB4 v2 to Tunnel or to Qubit 2. Use the spare 1 GbE capacity first. If a product needs more than about 300 channels per link, or video, plan 10 GbE (SFP+) on a next-generation Qubit. The smallest useful USB4 step needs no code: measure the current host library over `thunderbolt-net` between two PCs.

## Findings

### 1. What USB4 v2 provides

| Item | Value | Source |
| --- | --- | --- |
| Symmetric rate | Up to 80 Gbps, PAM3, over existing 40 Gbps passive Type-C cables and new 80 Gbps active cables | USB-IF press release, 18 Oct 2022 [S1] |
| Asymmetric rate | Optional: up to 120 Gbps one way, 40 Gbps the other way (3 TX lanes + 1 RX lane) | [S1], Linux patch "Add support for asymmetric link" [S7] |
| Tunnelled protocols | Enhanced SuperSpeed USB above 20 Gbps; DisplayPort 2.1; PCI Express 4.0 | [S1] |
| PAM3 coding | 11 bits in 7 ternary symbols; 25.6 GBd per lane (was 20 Gbps NRZ) | Synopsys [S10] |
| Thunderbolt 5 | USB4 v2 + DP 2.1 + PCIe Gen 4. 80 Gbps bidirectional, 120 Gbps "Bandwidth Boost". PCIe data 64 Gbps. Thunderbolt networking 64 Gbps ("maximum theoretical"). Passive cables up to 1 m | Intel newsroom [S2], Intel TB5 tech brief [S3] |
| Host-to-host | `thunderbolt-net` creates one Ethernet-like interface per port (`thunderbolt0`). It works with Windows, macOS and Linux peers | Kernel admin guide [S4] |
| Linux support | Initial USB4 v2 and Barlow Ridge support in Linux 6.5. Asymmetric links in a later series. `SPEED_80000` reported for a v2 peer link (net-next, Jan 2026) | LWN [S6], [S7], netdev [S9] |

The paths that could carry Tunnel:

| Path | What Tunnel sees | Fit |
| --- | --- | --- |
| **USB4 net** (IP host-to-host) | An IPv4 interface with MTU 1500 (`alloc_etherdev`). Max MTU 64 KiB. TSO, GRO, SG and checksum offload. **No hardware timestamping** in the driver | Works with the current wire format. Host class only. Hosts only: both ends need a USB4 host router [S4][S5] |
| **PCIe tunnel** to an FPGA endpoint | A PCIe device on the PC. Tunnel media would move by DMA, not as IP datagrams | Large capacity. It is a local bus, not a network. A custom driver is needed on each OS. PCIe tunnelling is off by default on Linux until the user authorizes the device [S4] |
| USB 3 tunnel (USB device class) | A USB device | Limited to USB 3 rates (Intel requires 10 Gbps; 20 Gbps optional) [S3]. No advantage over the PCIe tunnel |
| DisplayPort tunnel | A display stream | Not a data path for audio. Out of scope (see the video note) |
| USB4STREAM (`/dev/tbstreamX`, 2026) | Raw host-to-host byte stream | New and experimental. No IP, so no Tunnel without a new transport [S8] |

### 2. Achieved throughput against link rate

| Measurement | Result | Notes |
| --- | --- | --- |
| Linux USB4 net, iperf3 (TCP), Arrow Lake ↔ Panther Lake, Sept 2026 | ~14.3 Gbit/s before, ~15.3 Gbit/s after descriptor batching | Patch by M. Westerberg [S11]. **The link speed is not stated.** The result uses TCP with TSO/GRO (large segments), not 1500-byte UDP |
| Intel TB5 Thunderbolt networking | 64 Gbps "maximum theoretical" | [S3] footnote 5. This equals the PCIe Gen4 x4 host interface of the controller [S12] |
| macOS TB5 networking | "something like 50–60 Gbps real-world" | J. Geerling, Dec 2025 [S13]. An estimate. No iperf data shown. **Unverified** |
| PCIe tunnel (TB5) | 64 Gbps PCIe (Intel figure) | [S3]. PCIe protocol overhead lowers the payload rate further. **No primary measurement found** |

Conclusion: plan with 64 Gbps as a hard ceiling for any data path over USB4 v2. The real ceiling for Tunnel's 1500-byte UDP packets on Linux is much lower. It is set by the packet rate (section Bottlenecks), and nobody has measured it.

## Capacity table

### Arithmetic

Tunnel v0 frame rule ([01-wire-format.md](../../spec/01-wire-format.md) §4): UDP payload = 16 + B × N × C, with B = 3 bytes (24-bit). The IPv4 packet is 1500 bytes at most, so the audio payload is 1456 bytes at most.

- Channels per flow: C = ⌊1456 / (B × N)⌋. For 24-bit: N = 12 → 40, N = 24 → 20, N = 3 → 161. For a hypothetical 32-bit format (B = 4, not in v0): N = 12 → 30, N = 24 → 15.
- Ethernet wire bytes per packet: w = B × N × C + 86. The 86 bytes are preamble/SFD, the Ethernet header, the 802.1Q tag, IPv4, UDP, the media header, FCS and the inter-frame gap ([08-network.md](../../spec/08-network.md) §6.1).
- USB4 net bytes per packet: the IPv4 packet + 14 (Ethernet header) + 12 (ThunderboltIP frame header, `struct thunderbolt_ip_frame_header` [S5]). USB4 transport and PHY overhead are inside the link figures that this note uses.
- Flow bit rate = 8 × w × R / N. Channels per link = ⌊link / flow rate⌋ × C.
- Check against the spec: 128 channels at 96 kHz in 4 × 32 N = 12 flows → w = 1238 bytes, 32 000 packets/s, **316.9 Mb/s** ([08-network.md](../../spec/08-network.md) NET-05 says "about 317 Mb/s").
- Full flows use about 94 % of the wire for samples. So one channel needs about 2.44 Mb/s at 96 kHz, 24-bit (2.304 Mb/s payload / 0.944).

### Channels per direction (line ceiling, 100 % load, full-size flows)

Host-class packet times: N = 12 at 48/96 kHz, N = 24 at 192 kHz. Packets per second (pps) are in brackets.

| Format | 1 GbE | 10 GbE | 25 GbE | USB4 net, Linux measured (~15 Gb/s) | USB4 v2 maximum (64 Gb/s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 24-bit 48 kHz | 800 (0.08 M) | 8 160 (0.82 M) | 20 440 (2.0 M) | 12 400 (1.2 M) | 52 960 (5.3 M) |
| 24-bit 96 kHz | **400** (0.08 M) | **4 080** (0.82 M) | 10 200 (2.0 M) | 6 200 (1.2 M) | **26 480** (5.3 M) |
| 24-bit 192 kHz | 200 (0.08 M) | 2 040 (0.82 M) | 5 100 (2.0 M) | 3 100 (1.2 M) | 13 240 (5.3 M) |
| 32-bit 48 kHz | 600 | 6 120 | 15 330 | 9 300 | 39 720 |
| 32-bit 96 kHz | 300 | 3 060 | 7 650 | 4 650 | 19 860 |
| 32-bit 192 kHz | 150 | 1 530 | 3 825 | 2 325 | 9 930 |

Hardware class (N = 3, 96 kHz, 24-bit, 161 channels per flow): 1 GbE 322, 10 GbE 4 025, 25 GbE 10 143 channels.

Notes:

- 192 kHz and 32-bit samples are **not in Tunnel v0**. v0 supports 48/96 kHz and 24-bit only ([09-device-profiles.md](../../spec/09-device-profiles.md) PROF-02, WIRE-12). These rows show scale only.
- For planning, use about 75 % of the line ceiling. This leaves room for PTP, control and egress convergence. Then 1 GbE carries about **300 channels per direction at 96 kHz**. Tunnel needs 128 today.
- The two USB4 columns are optimistic. The ~15 Gb/s figure used TCP with large segments. Tunnel sends 1500-byte UDP packets, so its limit is the packet rate, not the bit rate.
- Packet rate per channel with full flows ≈ B × R / 1440: **200 pps per channel at 96 kHz, 24-bit** (100 at 48 kHz, 400 at 192 kHz; ×4/3 for 32-bit). This number sets the host CPU cost. It does not depend on the link.

### Room for video on the same link

Active-picture rates. ST 2110-20 adds a few percent. JPEG XS ratios are "typically up to 10:1" [S14].

| Video | Uncompressed | JPEG XS ~10:1 | Fits with 128 × 128 audio (0.32 Gb/s) on |
| --- | ---: | ---: | --- |
| 1080p60 4:2:2 10-bit | 2.49 Gb/s | ~0.25 Gb/s | XS: 1 GbE. Uncompressed: 10 GbE |
| 2160p60 4:2:2 10-bit | 9.95 Gb/s | ~1.0 Gb/s | XS: 10 GbE (1 GbE is too tight). Uncompressed: 25 GbE or USB4 v2 |
| 2160p60 4:4:4 12-bit | 17.9 Gb/s | ~1.8 Gb/s | XS: 10 GbE. Uncompressed: 25 GbE or USB4 v2 (one stream, maybe three at 64 Gb/s) |

USB4 v2 is the only link in the table that carries several uncompressed 2160p60 streams. Its natural carrier for that is the DisplayPort tunnel, not Tunnel packets. The video note owns this topic.

## Bottlenecks

At 80 Gbps the link is never the first limit. The limits below come first, in this order.

### 1. Host packet rate (PC hosts)

- The host library receives with `recvmmsg` in batches of 16 (`crates/tunnel-os/src/batch.rs`, `BATCH = 16`). It sends **one `sendto` per datagram** (`crates/tunnel-host/src/net/udp.rs`, `send`). It uses no UDP GSO and no `sendmmsg`.
- 1 024 channels at 96 kHz = about 205 000 pps per direction. 4 096 channels = about 820 000 pps. The 64 Gb/s USB4 maximum at 1500 bytes = 5.3 Mpps.
- For scale: Cloudflare measured about 0.37 Mpps on one pinned receive thread and 1.1–1.4 Mpps with four threads and `SO_REUSEPORT`. Those packets were small (32-byte payloads) [S15]. Full 1500-byte packets cost more per packet, so these numbers are an upper bound for Tunnel.
- So one Tunnel network thread will likely saturate between 1 000 and 4 000 channels at 96 kHz, on any link. **Unverified**: Tunnel has no measurement above 128 channels.
- USB4 net adds per-frame costs: one descriptor per frame on a 256-entry ring (`TBNET_RING_SIZE`), and until Sept 2026 one doorbell write per frame [S5][S11].
- Cheap fixes, with no wire change: `sendmmsg` or UDP GSO (`UDP_SEGMENT`) on send, and more than one network thread. A larger fix needs a spec change: allow larger datagrams on point-to-point links. At 96 kHz with N = 12, a 9 000-byte datagram holds 248 channels and a 64 KiB datagram holds 1 819. That cuts the packet rate by 6× and 45×. v0 forbids this (WIRE-01, NET-08, NET-14) because on 1 GbE a large frame blocks a switch port for about 74 µs per hop. On an 80 Gbps point-to-point link, a 9 KB frame takes about 0.9 µs. **YAGNI for now.**

### 2. PipeWire graph and apps

- The Linux card passes isolated checks at 128 channels at 48/96 kHz, but the repo README reports capture gaps under load. Channel count above 128 is not qualified.
- PipeWire allows more than `SPA_AUDIO_MAX_CHANNELS` (64) channels per format through padding [S16]. The graph cost grows with channels × ports × links. **Unverified** above 128 channels for Tunnel.
- Per-sample work (24-bit big-endian to/from float) grows linearly: 1 024 channels at 96 kHz = 98 M samples/s per direction. This is modest for a desktop CPU but not free on the real-time thread. **Unverified.**

### 3. FPGA flow tables and buffer memory (Qubit 2)

- Qubit 2 targets 32 TX and 32 RX flows ([09-device-profiles.md](../../spec/09-device-profiles.md) §5.1). At N = 3, 32 flows × 161 channels = 5 152 channels, so the flow count is not the limit. At N = 12 (40 channels per flow), 32 flows = 1 280 channels.
- Hardware-class jitter buffers sit in block RAM. With a 0.5 ms maximum (48 samples) + 2 × N (N = 3) = 54 samples × 3 bytes per channel: 128 channels ≈ 20 KiB (5 RAMB36), 512 ≈ 81 KiB (18), 1 024 ≈ 162 KiB (36), 4 096 ≈ 648 KiB (144).
- The XC7Z020 has 140 RAMB36 in total [S17]. The mixer plan leaves **16 RAMB36 unallocated** after the eight module units and the static shell (Qubit mixer plan, 24 Sept 2026). So Qubit 2 cannot buffer much more than its 128 × 128 target in block RAM, whatever the link. The DDR media reserve is 8 MiB and is for slow (host-class) flows.

### 4. Qubit 2 processing

- Lambda on Qubit 2 is sized for 128 × 128 network audio at 96 kHz (Qubit README, mixer plan). More link capacity does not give the mixer more channels to process.
- Qubit 2 has two 1000BASE-T ports on PL pins (Qubit platform plan, 13 Oct 2026). Path A + path B, or two separate 1 GbE networks, already give about 800 channels of line ceiling at 96 kHz.

### 5. Timing class

- `thunderbolt-net` has no hardware timestamp support (no `hwtstamp`/`get_ts_info` in the driver [S5]). The USB4 Time Management Unit synchronizes the routers, but Linux does not show it as a PTP clock (`drivers/thunderbolt/tmu.c` [S18]). So USB4 net is **host class only**: 100 µs PTP bound, 2 ms target. It carries no hardware-class (< 0.25 ms) channels. The latency note covers the detail.

**Answer to "what limits channel count at 80 Gbps":** on PCs, the packet rate of the network thread (about 200 pps per channel at 96 kHz) and PipeWire/app capacity. On Qubit 2, block RAM and mixer size. On every Zynq-7000 Qubit, the absence of any USB4-capable I/O.

## Topology fit

| Tunnel needs | Ethernet (today) | USB4 |
| --- | --- | --- |
| Many devices on one network | Switches, VLANs, up to 3 switches for hardware class (NET-03) | No USB4 switches. A host/router tree. Linux limits depth to 5 USB4 router levels (`USB4_SWITCH_MAX_DEPTH 5`; Thunderbolt 6) [S18]. Mac clusters must be cabled as a full mesh [S13] |
| Device-to-device media | Any device to any device | USB4 net needs a host at **both** ends. A Qubit-as-PCIe-device talks only to its host PC |
| Multicast (one flow, many receivers) | IGMP snooping | Each `thunderbolt0..N` is a two-node segment. A sender must copy each packet per link. A PC that bridges links forwards in software |
| One PTP master per system | Multicast Sync to all devices, optional E2E transparent clocks | Each link is a separate segment. The master must send on every link (a multi-port master). Forwarding through a PC makes it a boundary clock, which NET-13 forbids. Spec change needed |
| A/B redundancy (NET-16: no shared element) | Two separate switch networks | Two cables on two ports. A dual-port controller (for example JHL9580, "Port Configuration: Dual" [S12]) is a shared element. True independence needs two controllers. **Unverified** for real PCs |
| Cable reach | 100 m copper per link (budget model) | Passive 80 Gbps: up to 1 m [S2]. Intel requires "universal cables up to 2 meters" at 120 Gbps [S3]. Longer reach needs active or optical cables (40 Gbps optical cables of 3–5 m exist; 80 Gbps optical: **unverified**) |
| Hot plug | Link flap | Linux authorizes PCIe tunnels per device. By default it does not create them until the user approves [S4] |

Fit: USB4 is a **device-to-host local bus**, not a network. It suits one Qubit or one interface that sits next to one PC, like a Thunderbolt audio interface. It does not suit a stage-wide system with one master, multicast and A/B. A "local link" mode would be a new profile: a point-to-point path with no switch budget (h = 0) and host class unless the timing problem is solved.

## Hardware

| Part | USB4 v2 / TB5 ability | Source |
| --- | --- | --- |
| **XC7Z010 / XC7Z020** (Qubit 1 / Qubit 2) | **None.** No GTP/GTX transceivers in CLG400. No PCIe block. Only RGMII 1 GbE on PL pins. Confirmed | DS190 [S17] |
| XC7Z015 / XC7Z012S | 4 GTP at 6.25 Gb/s, PCIe Gen2 x4. Could sit behind a USB4 device controller at Gen2 x4 (~16 Gb/s raw). No 10 GbE (needs 10.3125 Gb/s) | [S17] |
| Artix UltraScale+ AU10P / AU15P (FFVB676) | GTH at 16.3 Gb/s (10 GbE: yes; 25 GbE: no). PCIe Gen4 x4 (compatibility mode) | AMD UltraScale+ selection guide [S19] |
| Zynq UltraScale+ ZU4/ZU5/ZU7 EV | 16 to 24 GTH (16.3 Gb/s), PL PCIe Gen3 x16, PS PCIe Gen2 x4. 10 GbE yes | AMD MPSoC selection guide [S20] |
| Any FPGA, native USB4 | No FPGA vendor USB4 router IP found. Third-party RTL exists only for USB4 v1 (40 Gbps). The USB4 v2 PHY (PAM3) exists as ASIC IP. **No FPGA transceiver with USB4 Gen 4 PAM3 found (unverified)** | Xtremesilica [S21], Synopsys [S10] |
| Intel JHL9580 (Barlow Ridge host) | TB5 host controller, 2 ports, PCIe x4 Gen 4 to the CPU, launched Q3 2024 | Intel ARK [S12] |
| Intel JHL9480 (Barlow Ridge accessory) | TB5 accessory controller, 4 ports, PCIe x4 Gen 4 | Intel ARK [S22] |
| ASMedia ASM2464PD / PDX | USB4 **40 Gbps** device controller, PCIe Gen4 x4 downstream. PDX accepts general PCIe endpoints (not only NVMe) | ASMedia [S23] |
| ASMedia USB4 v2 | 80/120 Gbps PHY shown at Computex 2024. Press reports a controller near the end of 2026. **Unverified** | ASMedia [S24], Tom's Hardware [S25] |

What a Qubit would need for USB4:

1. **FPGA with a PCIe endpoint** (Gen3/Gen4 x4): Artix UltraScale+ AU10P/AU15P or a Zynq UltraScale+ with PL PCIe. Zynq-7000 Z010/Z020 cannot do this.
2. **A USB4 device controller** between the FPGA and the Type-C port: ASM2464PDX (40 Gbps, available now) or JHL9480 (80 Gbps). Whether a small company can buy JHL9480 and certify a Thunderbolt product is **unverified**.
3. **A host driver per OS** for the PCIe function: Linux kernel driver, macOS DriverKit, Windows KMDF. This is the largest cost. Today Tunnel needs no driver, because it uses UDP sockets.
4. Or, for USB4 net instead of PCIe: an SoC with a PCIe root port + a USB4 **host** controller (JHL9580 or ASM4242), with Linux `thunderbolt` + `thunderbolt-net` on the ARM cores. This gives an IP link with no host driver work, but media goes through the ARM kernel stack. That is host class, like Qubit 1. **Unverified** on ARM with discrete controllers.

Compare 10 GbE: the same Artix/Zynq UltraScale+ parts can drive SFP+ 10GBASE-R with GTH. That keeps switches, multicast, A/B, PL MAC timestamps and the hardware class. The spec impact is small (new budget values, since t(w) at 10 Gb/s is 10× smaller).

## Recommendation

1. **Do not add USB4 v2 to Tunnel v0 or to Qubit 2.** Capacity is not the constraint today. 128 × 128 at 96 kHz uses 32 % of 1 GbE. Qubit 2 cannot do USB4 at all.
2. **Use the 1 GbE headroom first.** One 1 GbE link has a ceiling of about 400 channels per direction at 96 kHz (about 300 for planning). Qubit 2 has two data ports.
3. **For more capacity or for video, plan 10 GbE, not USB4.** A future Qubit with GTH transceivers (Zynq UltraScale+ or Artix UltraScale+) and SFP+ ports gets about 4 000 channels per direction at 96 kHz. It keeps the network model. JPEG XS 2160p60 fits beside the audio.
4. **Treat USB4 as an optional host-attach local link.** It may be useful for PC ↔ PC (for example the Superposition Mac ↔ a Linux host) or PC ↔ one interface on a desk. It is host class and point-to-point. It is not a stage network.
5. **First fix the host packet path if channel counts grow.** Add `sendmmsg`/UDP GSO on send and measure above 128 channels. This helps on every link, including 1 GbE.

**Smallest viable first step (no code, no spec change):** connect two Linux PCs with one USB4/Thunderbolt cable. Load `thunderbolt-net`, give `thunderbolt0` static IPv4 addresses on both ends, and run the current host library over it (`tunnel run --interface ...`). Measure at 128, 512 and 1 024 channels, 96 kHz, N = 12:

- late, lost and minimum arrival margin (Status);
- network-thread CPU and cycle lateness;
- PTP offset (host-class bound 100 µs);
- whether multicast PTP (224.0.1.129) and IGMP work on `thunderbolt0`. The driver uses `alloc_etherdev`, so multicast should pass on the two-node segment. **Unverified.**

Repeat on a 1 GbE NIC for comparison. Go further only if a product asks for more than about 300 channels per host link.

## Open questions

1. What link speed did the 15.3 Gbit/s Linux measurement use (40G or 80G)? What do 1500-byte UDP packets achieve over `thunderbolt-net`, in pps and per core?
2. Does any Quanta product need more than 128 × 128 per device in the next two hardware generations? If not, this whole topic is YAGNI.
3. Will Tunnel carry video (product split question 4)? If yes, 10 GbE becomes the deciding constraint before USB4 does.
4. Can a small company buy and certify Intel JHL9480 for a Thunderbolt 5 accessory? When will ASMedia's USB4 v2 device controller ship?
5. Can a multi-port PTP master over separate point-to-point links meet the host-class bound without breaking NET-13 (no boundary clocks)?
6. Would a "local link" profile with larger datagrams (relaxed WIRE-01/NET-08) be worth its spec cost? Answer this only after the host packet path has `sendmmsg`/GSO and a measurement.
7. Does the USB4 TMU time reach the OS on any platform in a form that could give a hardware-class timestamp source? (Latency note.)

## Sources

Internal (read 19 Oct 2026):

- [spec/01-wire-format.md](../../spec/01-wire-format.md) §4 frame rule; [spec/08-network.md](../../spec/08-network.md) §4, §6; [spec/09-device-profiles.md](../../spec/09-device-profiles.md) §1, §5; `crates/tunnel-os/src/batch.rs`; `crates/tunnel-host/src/net/udp.rs`.
- `../quanta/qubit/plans/2026-10-13-qubit-platform-plan.html` (Qubit 2 = XC7Z020-2CLG400I, two PL 1000BASE-T ports); `../quanta/qubit/plans/2026-09-24-qubit-2-mixer-plan.html` (140 RAMB36, 16 unallocated); `../quanta/plans/2026-10-02-quanta-product-split.html` (question 4: video and the 1 GbE assumptions).

External:

- [S1] USB-IF, "USB-IF Announces Publication of New USB4 Specification to Enable USB 80Gbps Performance", 18 Oct 2022. https://usb.org/sites/default/files/2022-10/USB-IF%20USB%2080Gbps%20Announcement_FINAL_v2.pdf
- [S2] Intel Newsroom, "Intel Introduces Thunderbolt 5 Connectivity Standard". https://www.intel.com/content/www/us/en/newsroom/news/intel-introduces-thunderbolt-5-standard.html
- [S3] Intel, Thunderbolt 5 Technology Brief, Sept 2023. https://www.thunderbolttechnology.net/sites/default/files/Thunderbolt_5_TechBrief_2023_09_12.pdf
- [S4] Linux kernel admin guide, "USB4 and Thunderbolt". https://docs.kernel.org/admin-guide/thunderbolt.html
- [S5] Linux `drivers/net/thunderbolt/main.c` (ring size, MTU, features, frame header, E2E). https://github.com/torvalds/linux/blob/master/drivers/net/thunderbolt/main.c
- [S6] LWN, "thunderbolt: Initial USB4 v2 support". https://lwn.net/Articles/934424/
- [S7] LWN, "thunderbolt: USB4 v2 asymmetric switching and more"; patch 09/10. https://lwn.net/Articles/946634/ , https://patches.linaro.org/project/linux-usb/patch/20231005092729.3595447-10-mika.westerberg@linux.intel.com/
- [S8] LWN, "thunderbolt: Introduce USB4STREAM", Apr 2026. https://lwn.net/Articles/1070063/
- [S9] netdev, "net: thunderbolt: ... bonding" v3 (SPEED_80000), Jan 2026 (list mirror). https://ratatoskr.run/netdev/2026/01/11345333/t
- [S10] Synopsys, "PAM-3 Tech Enhances USB4 v2 Implementation". https://www.synopsys.com/articles/pam3-technology-implementation-usb4-v2.html
- [S11] linux-usb, "thunderbolt / net: Allow batching of descriptors", M. Westerberg, 2 Sept 2026 (list mirror; iperf3 numbers in patch 2/2). https://ratatoskr.run/linux-usb/2026/09/17496414/t
- [S12] Intel ARK, JHL9580 Thunderbolt 5 Controller. https://www.intel.com/content/www/us/en/products/sku/225921/intel-jhl9580-thunderbolt-5-controller/specifications.html
- [S13] J. Geerling, "1.5 TB of VRAM on Mac Studio - RDMA over Thunderbolt 5", Dec 2025. https://www.jeffgeerling.com/blog/2025/15-tb-vram-on-mac-studio-rdma-over-thunderbolt-5/
- [S14] JPEG committee, JPEG XS overview. https://jpeg.org/jpegxs/
- [S15] Cloudflare, "How to receive a million packets per second", 2015. https://blog.cloudflare.com/how-to-receive-a-million-packets/
- [S16] PipeWire `spa/include/spa/param/audio/raw.h` (`SPA_AUDIO_MAX_CHANNELS`). https://gitlab.freedesktop.org/pipewire/pipewire/-/blob/master/spa/include/spa/param/audio/raw.h
- [S17] AMD DS190, Zynq-7000 SoC Data Sheet: Overview, v1.11.1. https://docs.amd.com/v/u/en-US/ds190-Zynq-7000-Overview
- [S18] Linux `drivers/thunderbolt/tb.h` (`USB4_SWITCH_MAX_DEPTH`) and `tmu.c`. https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/tb.h , https://github.com/torvalds/linux/blob/master/drivers/thunderbolt/tmu.c
- [S19] AMD UltraScale+ FPGAs Product Selection Guide. https://docs.amd.com/api/khub/documents/Fz8MLna3N2KIo_xWN_Iv3w/content
- [S20] AMD Zynq UltraScale+ MPSoC Product Selection Guide. https://docs.amd.com/api/khub/documents/2rKzwvn3YbmuIyp_BKxBGA/content
- [S21] Xtremesilica, USB 4.0 IP core. https://xtremesilica.com/products/usb4
- [S22] Intel ARK, JHL9480 Thunderbolt 5 Accessory Controller. https://www.intel.com/content/www/us/en/products/sku/225919/intel-jhl9480-thunderbolt-5-accessory-controller/specifications.html
- [S23] ASMedia, ASM2464PD product page and USB controller list (ASM2464PDX). https://www.asmedia.com.tw/product/802zX91Yw3tsFgm4/C64ZX59yu4sY1GW5.html , https://www.asmedia.com.tw/products-list/d8cyq6FXzaUH8XJa/C64ZX59yu4sY1GW5.html
- [S24] ASMedia, Computex 2024 USB 80/120Gbps PHY release. https://www.asmedia.com.tw/news-main/1E9ZZEEyq5sNCshB.html
- [S25] Tom's Hardware, "ASMedia and Via Labs are developing USB4 v2 controllers". https://www.tomshardware.com/peripherals/usb/asmedia-and-via-labs-are-developing-usb4-v2-controllers-still-18-months-away-from-launch
