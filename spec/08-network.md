# 08 Network

Status: **draft 0.1**, 2 October 2026. Part of the [Tunnel v0 specification](README.md). Terms, identifiers and constants are defined in README.md.

This document defines what Tunnel needs from the network: the network model, the system network settings, switch and host settings, the worst-case latency budget model, the egress convergence term, hop limits per packet time, and the master's preflight checks.

Related documents:

- [01-wire-format.md](01-wire-format.md): media packets, ports, DSCP, TTL and multicast addressing.
- [02-timing.md](02-timing.md): the PTP profile and the accuracy bounds that these network rules support.
- [03-redundancy.md](03-redundancy.md): two independent paths.
- [05-authority-and-routing.md](05-authority-and-routing.md): flow building, declared latency and telemetry.
- [10-conformance.md](10-conformance.md): the timing measurement method.

## 1. Summary

- Media and PTP get strict priority: DSCP 46 first, DSCP 34 next, all other traffic below.
- No jumbo frames, no Energy-Efficient Ethernet and no PAUSE flow control on audio paths.
- IGMP snooping with exactly one querier per VLAN. PTP multicast is never filtered.
- The hardware-class target (under 0.25 ms) holds over a direct cable or up to 3 switches with 3-sample packets.
- The master checks each hardware-class flow against the budget model and reports when the system latency does not cover it. It runs a preflight that measures the network.

## 2. Network model

| Network | Addressing | Media | PTP |
| --- | --- | --- | --- |
| Direct cable | IPv4 link-local (169.254.0.0/16) or static | Unicast | Multicast on the link |
| One VLAN (one IPv4 subnet) per path | DHCP or static | Unicast, or multicast inside the subnet | Multicast inside the subnet |
| Routed subnets | DHCP or static | Unicast only between subnets | Multicast, routed between the subnets (NET-01) |

**[NET-01]** Every device of a system MUST receive the master's PTP multicast (224.0.1.129) on each path that it uses. If a system spans routed subnets, the routers MUST route 224.0.1.129 between them, and the system's PTP TTL (section 3) MUST be at least the number of router hops plus 1. Delay_Req and Delay_Resp are unicast and need no multicast routing.

**[NET-02]** The master MUST build a flow between devices in different IPv4 subnets as a host-class flow. The latency budget in this document covers layer 2 paths only, and PTP through routers without transparent clocks does not meet the hardware-class accuracy bound.

**[NET-03]** The hardware-class latency target applies to layer 2 paths of up to 3 switches that meet section 4.

## 3. System network settings

`system-config` ([cddl/control.cddl](cddl/control.cddl)) is the one definition of the per-system settings. The device that creates a system sets the defaults ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)). A device gets them in a transaction after it registers (`[6, system-config]`, DISC-21), and a client changes them with SetSystemConfig ([05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-67). The PTP domain is not in `system-config`: it comes with system creation and adoption, and is fixed for the life of the system.

| Setting | Default | Range | Carried in | Used by |
| --- | --- | --- | --- | --- |
| PTP domain | 84 | 0 to 127 | `create-system` key 1, `adopt-secret` key 3 | [02-timing.md](02-timing.md), section 4 |
| Declared latency, hardware class | 16 samples at 96 kHz, 8 at 48 kHz | 6 samples or more | `system-config` key 0 | [05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-40 |
| Declared latency, host class | 144 samples at 96 kHz, 72 at 48 kHz | 24 samples or more | `system-config` key 1 | [05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-40 |
| Media multicast range | 239.84.0.0/16 | A prefix of length 8 to 30 inside 239.0.0.0/8 | `system-config` key 2 | [01-wire-format.md](01-wire-format.md), section 5.2 |
| PTP DSCP (event and general) | 46 (EF) | 0 to 63 | `system-config` key 3 | [02-timing.md](02-timing.md), section 4 |
| Media DSCP | 34 (AF41) | 0 to 63 | `system-config` key 4 | [01-wire-format.md](01-wire-format.md), section 1 |
| Control and product DSCP | 0 | 0 to 63 | `system-config` key 5 | [04-control-protocol.md](04-control-protocol.md) CTL-02, [07-product-channel.md](07-product-channel.md) PROD-02 |
| PTP multicast TTL | 1 | 1 to 255 | `system-config` key 6 | [02-timing.md](02-timing.md), section 4; NET-01 |
| Transparent clocks | false | true when every switch on the system's paths is an E2E transparent clock, or the paths are direct cables | `system-config` key 7. Senders omit the key when it is false, and receivers read an absent key as false. So each config has one encoding. | [02-timing.md](02-timing.md), section 8; section 6 |

The route policy ([05-authority-and-routing.md](05-authority-and-routing.md) section 8.6) is per-system state too, but it is not a network setting and not in `system-config`. It is in `device-table` key 6, and a client changes it with SetRoutePolicy (ROUTE-82). It persists and moves to a new master in the same way as `system-config` (ROUTE-81, ROUTE-26).

**[NET-04]** Every device MUST use the `system-config` values of its committed table. A new value takes effect at the commit time T of its transaction ([05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-53). The PTP domain never changes.

## 4. Switch and network requirements

These rules apply to every switch port and link that carries Tunnel media or PTP (an "audio path").

| ID | Setting | Requirement | Why |
| --- | --- | --- | --- |
| **[NET-05]** | Link rate | MUST be 1 Gb/s or faster on every link of an audio path. | The budget model and the 128 × 128 at 96 kHz load (about 317 Mb/s per direction) assume 1 Gb/s. |
| **[NET-06]** | QoS classification | Switches MUST classify by DSCP (trust DSCP) and MUST NOT re-mark DSCP 46 or 34. | Devices mark packets with DSCP only. They do not send 802.1Q priority tags. |
| **[NET-07]** | QoS queues | Egress ports MUST serve DSCP 46 in the highest strict-priority queue and DSCP 34 in the next strict-priority queue. All other traffic MUST be in lower queues. | PTP must not wait behind media, and media must not wait behind best-effort traffic, except for one frame already in transmission. |
| **[NET-08]** | Jumbo frames | Devices and switches MUST NOT send frames larger than 1522 bytes on an audio path. Jumbo frames MUST be off on every port of an audio path. | A strict-priority frame still waits for a frame already in transmission. One 9 KB frame blocks a 1 Gb/s port for about 74 µs or more per hop, which breaks the hardware-class budget. |
| **[NET-09]** | Energy-Efficient Ethernet (802.3az) | MUST be off on every port and device interface of an audio path. | Waking a link from low-power idle adds up to about 16.5 µs (1000BASE-T), at random. |
| **[NET-10]** | PAUSE flow control (802.3x) | MUST be off on every port of an audio path. | A PAUSE frame stops all queues of a port, including the strict-priority queues. |
| **[NET-11]** | IGMP snooping | MUST be on in every VLAN that carries Tunnel media multicast. Each such VLAN MUST have exactly one active IGMP querier. | Without a querier, snooping switches stop forwarding groups after the membership timeout (about 260 s with default timers). |
| **[NET-12]** | Unregistered multicast | Switches MUST NOT filter 224.0.1.129 (PTP) or 224.0.0.0/24 (link-local, including mDNS). | Some switches drop multicast that has no IGMP member, or treat 224.0.1.x specially. PTP must always reach every device. |
| **[NET-13]** | PTP support in switches | E2E transparent clocks are RECOMMENDED. Boundary clocks and peer-to-peer transparent clocks MUST NOT be active in the system's PTP domain. | E2E transparent clocks remove queueing error. A boundary clock regenerates Announce without the Tunnel TLV, so devices behind it never find their master. Peer-to-peer mode does not work with E2E. |
| **[NET-14]** | MTU | Every link MUST carry 1500-byte IPv4 packets (frames up to 1522 bytes with an 802.1Q tag). | One media packet is one frame ([01-wire-format.md](01-wire-format.md), section 4). |
| **[NET-15]** | Rate limits | Storm control and multicast rate limits SHOULD be off on audio ports, or set above the media load. | A 128-channel receiver gets about 317 Mb/s of media, much of it multicast. |
| **[NET-16]** | A/B paths | Path A and path B MUST NOT share any switch or link. | A shared element defeats redundancy, and joins the two networks. |

## 5. Host requirements

**[NET-17]** Windows ignores IP_TOS. A host-class installer on Windows MUST create a QoS policy that marks the host library's media packets with the media DSCP and its PTP packets with the PTP DSCP.

**[NET-18]** A host SHOULD turn off Energy-Efficient Ethernet on the network interface that it uses for Tunnel.

**[NET-19]** A host firewall MUST allow the Tunnel UDP ports (media, control, product channel), the PTP ports 319 and 320, and the multicast groups that the device joins.

## 6. Latency budget model

The model gives the worst-case one-way latency of a hardware-class flow, handoff to handoff, from a packet's first sample at the sender to the time the receiver needs it. The master uses it to check declared latency (section 9). The model and its assumptions come from the network research of 2 October 2026 in the plan.

### 6.1 Terms

| Term | Meaning | Value |
| --- | --- | --- |
| R | System rate | 96 000 or 48 000 samples per second |
| N | Packet time of the flow | 3, 6, 12 or 24 samples |
| h | Number of switches on the path | 0 for a direct cable |
| w | Bytes on the wire for one media frame: 3 × N × C + 86 | 86 = preamble and SFD 8, Ethernet header 14, 802.1Q tag 4, IPv4 20, UDP 8, media header 16, FCS 4, inter-frame gap 12 |
| t(w) | Wire time of a frame: 8 × w / link rate | 9.904 µs for w = 1238 at 1 Gb/s |
| P | Packetization: N / R | 31.25 µs for N = 3 at 96 kHz |
| T_tx | Sender serialization: the sum of t(w) over every media frame that the sender sends on that path at one packet boundary, with this flow's frame last. Every TX flow of the sender counts, whatever its packet time, because the boundaries of all packet times meet every 24 samples. | One frame per (TX flow, destination) |
| t_f | t(w) of this flow's frame | |
| t_fab | Switch fabric latency, per switch | 2.8 µs |
| t_blk | One best-effort frame already in transmission at each egress: t(1542) | 12.336 µs |
| t_link | Propagation per link (100 m of cable) | 0.5 µs |
| E | Egress convergence (section 7) | |
| e_clk | Clock error between sender and receiver: 2 × bound A for hardware class ([02-timing.md](02-timing.md), section 8) | 1 µs with transparent clocks (`system-config` key 7), 10 µs without |
| m_rx | Receiver margin, including fixed processing at both ends | 5 µs |

### 6.2 Formula

```text
B_µs = P + T_tx + h × (t_f + t_fab + t_blk) + (h + 1) × t_link + E + e_clk + m_rx
B    = ⌈B_µs × R / 10^6⌉ samples
```

Each switch adds t_f + t_fab + t_blk + t_link: about 25.5 µs for a 1238-byte frame. B is rounded up to whole samples.

Worked example: 96 kHz, N = 3, 128 channels in one flow (C = 128, w = 1152 + 86 = 1238), 3 switches, E = 0:

```text
P       = 3 / 96 000                      =  31.250 µs
T_tx    = t(1238)                         =   9.904 µs
3 hops  = 3 × (9.904 + 2.8 + 12.336)      =  75.120 µs
4 links = 4 × 0.5                         =   2.000 µs
e_clk + m_rx                              =   6.000 µs
B_µs                                      = 124.274 µs
B       = ⌈124.274 × 0.096⌉ = ⌈11.93⌉     =  12 samples (125.0 µs)
```

### 6.3 Budget tables

128 channels from one sender, 24-bit, split evenly into the fewest flows that the frame rule allows (1 flow at N = 3, 64 + 64 at N = 6, 4 × 32 at N = 12, so every frame is 1238 bytes; "evenly" means that flow sizes differ by at most 1, for example 5 × 18 + 2 × 19 at N = 24), 1 Gb/s, E = 0. Each cell is B in samples and B in microseconds. "Fails" means the hardware-class target is missed: under 0.25 ms means at most 23 samples at 96 kHz and at most 11 samples at 48 kHz.

96 kHz (the target is defined at this rate; this table matches the plan):

| Path | N = 3 | N = 6 | N = 12 |
| --- | --- | --- | --- |
| Direct cable | 5 smp · 52 µs | 9 smp · 94 µs | 17 smp · 177 µs |
| 1 switch | 8 smp · 83 µs | 11 smp · 115 µs | 19 smp · 198 µs |
| 3 switches | 12 smp · 125 µs | 16 smp · 167 µs | 24 smp · 250 µs · fails |
| 7 switches | 22 smp · 229 µs | 26 smp · 271 µs · fails | 34 smp · 354 µs · fails |

Model values before rounding, for checking an implementation of the formula (µs): direct cable 47.65, 88.81, 171.12; 1 switch 73.19, 114.35, 196.66; 3 switches 124.27, 165.43, 247.74; 7 switches 226.43, 267.59, 349.90.

48 kHz:

| Path | N = 3 | N = 6 | N = 12 |
| --- | --- | --- | --- |
| Direct cable | 4 smp · 83 µs | 8 smp · 167 µs | 15 smp · 313 µs · fails |
| 1 switch | 6 smp · 125 µs | 9 smp · 188 µs | 16 smp · 333 µs · fails |
| 3 switches | 8 smp · 167 µs | 11 smp · 229 µs | 18 smp · 375 µs · fails |
| 7 switches | 13 smp · 271 µs · fails | 16 smp · 333 µs · fails | 23 smp · 479 µs · fails |

N = 24 misses the target on every path (its packetization alone is 250 µs at 96 kHz).

The tables use e_clk = 1 µs (transparent clocks or direct cables). Without transparent clocks, e_clk = 10 µs adds 9 µs to every value before rounding. At 96 kHz with N = 3 this gives 6, 8, 13 and 23 samples for the four paths, so N = 3 still meets the target through 7 switches. The changes to section 8 are: 96 kHz N = 6 fits the default declared latency through 2 switches (not 3), and 48 kHz N = 6 fits the target through 2 switches (not 3).

The flow builder splits channels into consecutive slices of the frame rule limit ([05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-36), for example 80 + 48 at N = 6, not evenly. The master's check (NET-21) uses the real flow sizes, so its B can be one sample above these tables.

Host-class flows are not budgeted with this model. Operating system scheduling and software timestamps dominate their latency. They use the system's host-class latency (`system-config` key 1). A client MAY tune it from arrival margin telemetry with SetSystemConfig.

## 7. Egress convergence

All senders packetize on the same media time boundaries ([02-timing.md](02-timing.md), section 2.4). Frames from different senders therefore leave at almost the same instant, and frames for the same receiver meet at its switch port and wait for each other. Every 24 samples, the boundaries of all packet times line up.

**[NET-20]** In the model, each other media frame that meets this flow's frame at an egress port, in the same packet period, adds its wire time at that hop: about 10 µs for a 1238-byte frame.

```text
E = Σ over hops j  Σ over other media frames f that meet this frame at hop j:  t(w_f)
```

The master cannot see the network topology. It estimates E at the receiver's last hop, where every flow to that receiver meets:

```text
E_rx = Σ over the receiver's other RX flows on the same path:  t(w_f)
```

Each of those frames is counted once. Flows to other receivers that share an inter-switch link can add more. The master cannot see that cross traffic. It shows up in the arrival margin telemetry ([05-authority-and-routing.md](05-authority-and-routing.md), telemetry).

Informative: the receiver's link bounds E_rx. A 96 kHz receiver whose RX flows all use N = 3 and carry 128 channels in total gets at most 1152 + 86 × F bytes per packet period from F flows. With F = 32 that is 3904 bytes, so E_rx ≤ 31.2 µs. Then B ≤ 16 samples at 3 switches, which the default hardware-class declared latency covers.

## 8. Hop limits per packet time

The largest number of switches for which B fits, with 128 channels from one sender and E = 0. "None" means that even a direct cable does not fit.

| Rate | N | Fits the default hardware-class declared latency | Fits the hardware-class target (under 0.25 ms) |
| --- | ---: | --- | --- |
| 96 kHz | 3 | 4 switches (B ≤ 16) | 7 switches (B ≤ 23) |
| 96 kHz | 6 | 3 switches | 5 switches |
| 96 kHz | 12 | None | 2 switches |
| 96 kHz | 24 | None | None |
| 48 kHz | 3 | 3 switches (B ≤ 8) | 5 switches (B ≤ 11) |
| 48 kHz | 6 | Direct cable only | 3 switches |
| 48 kHz | 12 | None | None |
| 48 kHz | 24 | None | None |

Hardware-class flows use N = 3 ([05-authority-and-routing.md](05-authority-and-routing.md), flow building). With N = 3, the default declared latency covers up to 4 switches at 96 kHz.

## 9. How the master uses the model

Every hardware-class flow uses the system's hardware-class latency (`system-config` key 0, [05-authority-and-routing.md](05-authority-and-routing.md) ROUTE-40). The master does not set a latency per flow. It checks each flow against the model and reports a shortfall.

**[NET-21]** When the master builds or changes a hardware-class flow, it MUST compute B for each receiver and each path of the flow, with h = 3, e_clk from `system-config` key 7, T_tx from the sender's TX flows on that path in the result table (on path B: the TX halves with `flow-tx` key 5 true), E = E_rx from the receiver's RX flows on that path in the result table (on path B: the RX flows whose TX half has key 5 true, because a unicast RX half has no path B marker), and, for path B, the sender skew allowed by [03-redundancy.md](03-redundancy.md) (AB-06) added to B_µs. If the largest B of a transaction is above the system's hardware-class latency, the master MUST still commit the transaction, and MUST return that B in TxnReply key 2 to the client that asked for it.

**[NET-22]** A client SHOULD show TxnReply key 2 as a warning. If B is also above the hardware-class target (23 samples at 96 kHz, 11 samples at 48 kHz), the client SHOULD say that the path cannot meet the target at any latency.

Arrival margin telemetry shows when a flow runs close to its deadline. A change of declared latency causes a short gap or skip on every flow of that class ([02-timing.md](02-timing.md), section 9.2), so a client changes it only with SetSystemConfig.

## 10. Preflight checks

The master measures the network with these checks. Data comes from Status telemetry ([05-authority-and-routing.md](05-authority-and-routing.md)), from what the master itself receives, and from a short test flow.

**Test flow.** The master hosts one internal source endpoint for preflight ([05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-60). It sends silence and is not offered to clients for routing. For a test, the master commits a flow from this endpoint to the devices under test with a normal transaction. The test flow uses the smallest packet time that the master and each receiver support, the largest channel count that the frame rule allows for it (so frames are full size), the Don't Fragment bit, and an RX map with no sinks. The master removes the flow after 10 s.

| Check | What it measures | Data | Pass |
| --- | --- | --- | --- |
| PF-1 PTP lock | Every device receives the master's PTP (multicast reach, its join of 224.0.1.129, no boundary clock in the path) and meets its accuracy bound. | Clock state and offset in Status from every adopted device, for 60 s. | Every device is locked, and its largest absolute offset is within bound A for its class. |
| PF-2 Foreign PTP | Other PTP masters, other Tunnel systems or boundary clocks on the system's PTP domain. | Announce messages with versionPTP 2 and the system's domainNumber that the master receives and that fail the sdoId test of check 1, or checks 2 to 6, of a valid Tunnel Announce ([02-timing.md](02-timing.md), TIME-22 and TIME-23). | None in the last 60 s. Otherwise a warning that lists each source clockIdentity and IPv4 address. |
| PF-3 Master class | Whether the system has hardware-class accuracy. | The master's latency class and the capabilities of master-capable devices. | Warning if the master is host class while a hardware-class master-capable device is adopted ([02-timing.md](02-timing.md), TIME-33). |
| PF-4 IGMP querier | Exactly one IGMP querier in the master's VLAN on each path. | IGMP general queries that the master receives, by source address, over the last 260 s. | One source per path. Error if none and the path carries multicast flows. Warning if more than one. |
| PF-5 Delivery and MTU | IGMP snooping forwards the groups, nothing filters the multicast, and 1500-byte packets pass on every path. | Test flow on each path: multicast to the receivers that share the master's subnet (`lan` of [05-authority-and-routing.md](05-authority-and-routing.md) ROUTE-36), unicast to the others. The master can send multicast only inside its own subnet ([01-wire-format.md](01-wire-format.md) WIRE-19). Status counters of each receiver. | received equals the number of packet periods in the test, and lost and late are 0, at every receiver. |
| PF-6 DSCP | The network keeps the media DSCP mark end to end. | The DSCP of test flow packets as each receiver sees them (`rx-more` key 2 in Status). | Equal to the system's media DSCP at every receiver that reports it. Warning for a receiver that does not report it. |
| PF-7 Arrival margin | Real latency against declared latency. This catches missing priority queues, jumbo frames, EEE, PAUSE frames and convergence. | Minimum arrival margin and late counts of every committed flow, from Status, for 60 s. | late is 0, and the minimum arrival margin is at least max(5 µs, L / 10). |
| PF-8 Path independence | Path A and path B are not joined (A/B systems only). | A test flow on path A only. The path mismatch count of each A/B receiver ([03-redundancy.md](03-redundancy.md), AB-11; `status` key 6). | 0 at every receiver. |

**[NET-23]** When a client sends RunPreflight ([05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-71), the master MUST run checks PF-1 to PF-8 (PF-8 only in systems with A/B flows) and report each result as pass, warning or error, with the measured values, in Query kind preflight (`preflight-result` in [cddl/control.cddl](cddl/control.cddl)). A run takes about 60 s.

**[NET-24]** The master MUST run PF-2 and PF-4 at all times. Query kind preflight MUST return their current results, also when no run is in progress. Clients poll it to see changes.

**[NET-25]** A preflight MUST NOT change any committed flow other than its test flow. The test flow MUST NOT deliver audio to any sink.

Endpoints cannot observe jumbo frames, EEE or PAUSE frames directly. These faults show up as low margins in PF-7. Installers check those settings on the switches (section 4).
