# 01 Wire format

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026. Part of the [Tunnel v0 specification](README.md). Terms, identifiers and constants are defined in README.md.

This document defines the media packet: its UDP/IPv4 transport, the 16-byte media header, the payload, the frame rule, addressing, and the checks a receiver applies before it accepts a packet. A media packet carries audio (type 0) or DMX (type 1). Video does not use the media packet: a video flow sends standard RTP packets, defined in section 9.

In this document, N is the period of a flow (`flow-tx` and `flow-rx` key 2): the packet time of an audio flow, or the DMX tick of a DMX flow. C is the number of channels in the flow: audio channels, or universes.

Related documents:

- [02-timing.md](02-timing.md): media time, timestamps, presentation time, late packets and the counters that use them.
- [03-redundancy.md](03-redundancy.md): sending on path A and path B, and merging the copies.
- [05-authority-and-routing.md](05-authority-and-routing.md): how the master builds flows, assigns flow IDs and multicast groups, and commits layout changes (staged commit).
- [08-network.md](08-network.md): switch settings, MTU and QoS on the network.

## 1. Transport

| Item | Value |
| --- | --- |
| Network layer | IPv4, no options |
| Transport | UDP |
| Destination port | The port in the flow's destination entry. Default: media port 5140. |
| Source port | Audio: the sender's media port (recommended). DMX: any port. |
| IPv4 Don't Fragment bit | Set |
| DSCP | Audio: the system's media DSCP, default 34 (AF41). DMX: the system's DMX DSCP, default 26 (AF31). |
| ECN | 0 (Not-ECT) |
| IPv4 TTL | 1 for multicast, 64 for unicast |
| UDP checksum | Computed, or 0 on hardware-class senders |

**[WIRE-01]** A sender MUST send each media packet as one UDP/IPv4 datagram in one Ethernet frame. It MUST set the IPv4 Don't Fragment bit. It MUST NOT include IPv4 options.

**[WIRE-02]** A receiver MUST drop IPv4 fragments that are addressed to its media port. A receiver MAY drop media packets that carry IPv4 options.

**[WIRE-03]** A sender MUST send to the destination socket address (IPv4 address and port) that its committed flow table gives for the destination and path. A sender SHOULD use its own media port as the UDP source port of audio packets. For DMX and video packets, a sender MAY use any source port, for example one socket per DSCP. A receiver MUST NOT use the source address or the source port to identify a flow. The flow ID identifies the flow. (The path A and path B copies of a packet come from different source addresses.)

**[WIRE-04]** A sender MUST set the DSCP of each audio packet to the system's media DSCP (`system-config` key 4, default 34), the DSCP of each DMX packet to the system's DMX DSCP (key 8, default 26), and the ECN field to 0. With the defaults, the IPv4 TOS byte is `0x88` for audio and `0x68` for DMX. The system's DSCP values are system settings (`system-config`, see [08-network.md](08-network.md), section 3).

**[WIRE-05]** A sender MUST set the IPv4 TTL to 1 for multicast media and to 64 for unicast media.

**[WIRE-06]** A host-class sender MUST compute the UDP checksum. A hardware-class sender MAY set the UDP checksum to 0 (no checksum, as IPv4 allows). A receiver MUST accept a checksum of 0. A receiver MUST drop a packet whose non-zero UDP checksum is wrong.

## 2. Media header

The media header is 16 bytes. It follows the UDP header. All fields are big-endian.

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-------+-------+---------------+-------------------------------+
|version| type  |     flags     |       layout generation       |  bytes 0-3
+-------+-------+---------------+-------------------------------+
|                            flow ID                            |  bytes 4-7
+---------------------------------------------------------------+
|                                                               |  bytes 8-15
+                    media timestamp (u64)                      +
|                                                               |
+---------------------------------------------------------------+
|    payload (audio: 3 x N x C bytes, DMX: 512 x C bytes) ...   |  byte 16 on
```

| Byte offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0, bits 7-4 | 4 bits | version | 0 |
| 0, bits 3-0 | 4 bits | type | 0 = audio, 1 = DMX. Values 2 to 15 are reserved. |
| 1 | 1 byte | flags | Bit 0 (mask `0x01`): path, 0 = A, 1 = B. Bits 1 to 7 are reserved. |
| 2 | 2 bytes | layout generation | Unsigned 16-bit. |
| 4 | 4 bytes | flow ID | Unsigned 32-bit. Never 0. |
| 8 | 8 bytes | media timestamp | Unsigned 64-bit media time of the first sample in the packet (audio) or of the tick start (DMX). |

The diagram numbers bits from the most significant bit, as RFCs do. In the tables and the text, bit 0 of a byte is its least significant bit.

**[WIRE-07]** Byte 0 MUST be `(version << 4) | type`. A v0 sender MUST send version 0, with type 0 for an audio flow and type 1 for a DMX flow. So byte 0 of every v0 audio packet is `0x00`, and byte 0 of every v0 DMX packet is `0x01`. The flags, the layout generation and the flow ID have the same meaning for both types.

**[WIRE-08]** A sender MUST set the path bit to the path that the copy is sent on. A flow that is sent on path A only has the path bit set to 0. A sender MUST set the reserved flag bits to 0. A receiver MUST ignore the reserved flag bits. A future change that alters the meaning of the payload MUST use a new version or type, not a flag bit.

**[WIRE-09]** The layout generation MUST be the generation of the flow's committed TX layout that applies to the packet's media timestamp (section 6). Generation arithmetic is modulo 2^16: after 65 535 comes 0. Receivers compare generations for equality only.

**[WIRE-10]** The flow ID MUST be the ID that the master assigned to the flow. The path A and path B copies of a packet carry the same flow ID. A sender MUST NOT send flow ID 0.

**[WIRE-11]** The media timestamp MUST be the media time of the first sample in the packet (audio) or the media time of the tick start (DMX), as defined in [02-timing.md](02-timing.md), section 9. It is a multiple of the flow's period N: the packet time (audio) or the DMX tick (DMX). The header has no sequence number. Loss detection and A/B merge use the media timestamp. A 64-bit media time does not wrap in practice (about 6 million years at 96 kHz).

## 3. Payload

### 3.1 Audio payload

The payload of an audio packet holds N samples for each of C channels. N is the flow's packet time. C is the number of channels in the flow. The channel at flow position `c` (0-based) is element `c` of the flow's ordered channel list (`flow-tx` key 3 in [cddl/common.cddl](cddl/common.cddl)).

The payload is sample-major (interleaved): all C channels of sample 0, then all C channels of sample 1, and so on.

```text
offset(s, c) = 16 + 3 × (s × C + c)        s = 0 … N−1,  c = 0 … C−1
UDP payload length = 16 + 3 × N × C
```

```text
| s0 c0 | s0 c1 | … | s0 c(C−1) | s1 c0 | s1 c1 | … | s(N−1) c(C−1) |
   3 B     3 B          3 B        3 B     3 B             3 B
```

**[WIRE-12]** A sender MUST encode each sample as a 24-bit two's complement integer, big-endian (most significant byte first). The range is −8 388 608 (`0x800000`) to 8 388 607 (`0x7FFFFF`). Samples MUST be in sample-major order, and positions MUST follow the order of the flow's channel list.

**[WIRE-13]** If a source channel has no signal, the sender MUST send zeros for it. A sender MUST NOT leave a position out of the payload.

**[WIRE-14]** The UDP payload length of an audio packet MUST equal `16 + 3 × N × C`, and the UDP payload length of a DMX packet MUST equal `16 + 512 × C`, where N and C come from the flow layout that applies to the packet.

### 3.2 DMX payload

The payload of a DMX packet holds C universes of 512 bytes each. The universe at flow position `c` (0-based) is element `c` of the flow's ordered channel list.

```text
offset(c, s) = 16 + 512 × c + (s − 1)      c = 0 … C−1,  s = 1 … 512
UDP payload length = 16 + 512 × C
```

**[WIRE-30]** Each universe in a DMX payload MUST be slots 1 to 512 of a DMX512 packet with start code 0, in slot order, one byte per slot. The start code is not sent. Universes MUST follow the order of the flow's channel list. A sender MUST send all 512 slots of every position. It MUST send 0 in the slots that the source does not use, and in every slot of a universe for which the source has no data yet. A DMX flow carries DMX512 start-code-0 data only: no other start codes, no RDM and no show control.

## 4. Frame rule and channel limits

One media packet is one Ethernet frame. The IPv4 packet MUST NOT be larger than 1500 bytes, so the payload is at most 1500 − 20 (IPv4) − 8 (UDP) − 16 (media header) = 1456 bytes.

Audio:

| Packet time N | Maximum channels C = ⌊1456 / (3 × N)⌋ | Payload at maximum C | IPv4 packet at maximum C | Packet period at 96 kHz | Packet period at 48 kHz |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 3 | 161 | 1449 bytes | 1493 bytes | 31.25 µs | 62.5 µs |
| 6 | 80 | 1440 bytes | 1484 bytes | 62.5 µs | 125 µs |
| 12 | 40 | 1440 bytes | 1484 bytes | 125 µs | 250 µs |
| 24 | 20 | 1440 bytes | 1484 bytes | 250 µs | 500 µs |

DMX: a universe is 512 bytes, so a DMX flow holds at most ⌊1456 / 512⌋ = 2 universes.

| Universes C | Payload | IPv4 packet | Bytes on the wire ([08-network.md](08-network.md) section 6.1) | Packet period (DMX tick) |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 512 bytes | 556 bytes | 598 bytes | 23.0 ms (2208 samples at 96 kHz, 1104 at 48 kHz) |
| 2 | 1024 bytes | 1068 bytes | 1110 bytes | 23.0 ms |

**[WIRE-15]** An audio flow MUST have at least 1 and at most ⌊1456 / (3 × N)⌋ channels. A DMX flow MUST have 1 or 2 universes. A video flow MUST have exactly 1 stream. The master splits larger channel sets into consecutive flows ([05-authority-and-routing.md](05-authority-and-routing.md), flow building). A device MUST reject a staged flow layout that breaks this rule.

**[WIRE-16]** Every link on a media path MUST carry 1500-byte IPv4 packets without fragmentation (see [08-network.md](08-network.md)).

Device limits (TX flows, RX flows, unicast destinations per flow) are declared in capabilities. See [09-device-profiles.md](09-device-profiles.md).

## 5. Addressing

This section applies to audio and DMX flows. Video flows follow the same rules with the video port in place of the media port (section 9.2).

### 5.1 Unicast

**[WIRE-17]** For a unicast destination, the sender MUST send to the receiver's media socket address on that path, as given in the destination entry of the flow. A receiver registers its media socket address for each path with the master ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)).

### 5.2 Multicast

The master assigns multicast groups from the system's media multicast range (default 239.84.0.0/16). An IPv4 multicast group maps to the Ethernet address `01:00:5E` plus the low 23 bits of the group address. Inside 239.84.0.0/16 every group maps to a different Ethernet address.

**[WIRE-18]** On one path, a multicast group MUST carry exactly one flow. The master MUST NOT assign two groups in use in the system that map to the same Ethernet multicast address. The path A group and the path B group of a flow MAY be the same address, because the paths are separate networks.

**[WIRE-19]** The master MUST use multicast only for receivers that are in the sender's IPv4 subnet on that path. Receivers in another subnet get unicast destinations. v0 does not route media multicast.

**[WIRE-20]** A receiver listens for multicast media on its own media port. The master MUST set the destination port of a multicast flow to the media port of its receivers. The master MUST NOT put receivers with different media ports in one multicast flow.

**[WIRE-21]** A receiver MUST join the group of each multicast RX flow (`flow-rx` key 7 on path A, key 8 on path B) on the interface of that path. It MUST join when it validates and accepts the Stage that adds the flow, so that the network forwards the group before the commit time. It MUST also join the groups of its stored flows after it restores its flow table at start-up. It MUST leave a group when no committed, held (WIRE-25) or staged RX map uses it any more: T + L after the commit that removes the last flow that uses it, where L is that flow's declared latency, and at once when a staged change that added it is cancelled or expires. Devices MUST support IGMPv2 and SHOULD support IGMPv3; they answer in the version that the querier uses.

Every device also joins the PTP group 224.0.1.129 ([02-timing.md](02-timing.md), section 4).

## 6. Sending

**[WIRE-22]** For each committed audio or DMX TX flow and each of its destinations, a sender MUST send one packet every period N (every packet time for audio, every DMX tick for DMX) while its time is valid ([02-timing.md](02-timing.md), TIME-37). It MUST send packets for silent channels too, and DMX packets whose data did not change. Receivers count a missing packet as lost.

**[WIRE-23]** A committed layout change takes effect at its commit media time T ([05-authority-and-routing.md](05-authority-and-routing.md), staged commit). T is a multiple of 24 samples, so it is on a packet boundary for every audio packet time ([02-timing.md](02-timing.md), section 2.4). T need not be on a DMX tick boundary: a DMX flow changes at its first tick at or after T. The sender MUST use the new layout (channel list, channel count, period and generation) for every packet whose media timestamp is at or after T, and the old layout for every packet whose media timestamp is before T. A new TX flow starts with its first packet whose timestamp is at or after T (for audio, the packet whose timestamp is T). A removed TX flow ends with its last packet whose timestamp is before T (for audio, the packet whose timestamp is T − N).

**[WIRE-24]** If a sender applies a commit after T (a late commit), it MUST switch at the first packet that it has not started yet. A packet is started when the sender has put any of its samples into it (a host-class sender with a cycle B smaller than N fills a packet over several cycles). A DMX packet is started when the sender has taken the source state for it ([02-timing.md](02-timing.md) section 9.5). If the commit changes the packet time, the switch point MUST also be a packet boundary of both the old and the new packet time: the sender rounds it up to the next such boundary, and sends the old layout until then. A late removal ends the flow with the packet before the switch point. The sender MUST NOT resend packets. A late switch point need not be a multiple of 24.

## 7. Receiving

### 7.1 RX maps

For each RX flow, a receiver holds the committed maps (`flow-rx` in [cddl/common.cddl](cddl/common.cddl)) together with their activation media times. A new map's activation time is its commit time T. The map that **applies** to a packet is the held map with the latest activation time that is at or before the packet's media timestamp. If no held map has an activation time at or before the timestamp, no map applies.

A receiver installs the new maps of a transaction when it accepts the Commit, with activation time T ([05-authority-and-routing.md](05-authority-and-routing.md) ROUTE-51 and ROUTE-53). It does not wait for T. A packet with a timestamp at or after T can arrive before instant(T): a host-class sender sends at the start of its cycle (TIME-39), and the clocks of the sender and the receiver differ by up to 2 × A ([02-timing.md](02-timing.md) section 8). The drop rules accept such a packet from instant(T − N) (step 8 below). Selection by timestamp makes it find the new map.

**[WIRE-25]** After a layout change at T, a receiver MUST keep the previous map until both of these have happened: its presentation time has passed T + L, and the receiver has made the lost decision ([02-timing.md](02-timing.md) TIME-47) for the last slot before T, just after instant(t_last + 2 × L). t_last is the timestamp of that slot: T − N for audio, the last tick start before T for DMX. L and N are the declared latency and the period of the previous map. Packets with timestamps before T are then checked against the old layout, and packets at or after T against the new one. So a late copy of a slot before T counts as late, not as unknown flow.

**[WIRE-26]** If a receiver applies a commit after T, it MUST still give the new map the activation time T.

A change to the RX map only (which sinks the positions go to) needs no new generation. The receiver selects the map by timestamp, so the change takes effect at T.

**[WIRE-27]** A receiver MUST present flow position `p` to every sink channel that the applicable map pairs with `p` (`rx-map`). It MUST discard positions that the map does not list. In the RX maps of one table, a sink channel MUST NOT be the target of more than one map entry. A device MUST reject a Stage whose result table breaks this rule (`BAD_REFERENCE`, ROUTE-52). A sink channel gets at most one sample for each presentation time. When a commit at T moves a sink channel from a flow with declared latency L_old to a flow with a smaller L_new, both maps target the sink for presentation times from T + L_new to T + L_old − 1. For each such presentation time, the receiver MUST present the sample of the map with the earlier activation time, and drop the other. This is the rule of TIME-41 for a latency change inside one flow: presentation never goes back in time. A DMX sink universe follows the DMX rule instead: it never gets the data of a tick after the data of a newer tick ([02-timing.md](02-timing.md) section 9.5).

### 7.2 Drop rules

**[WIRE-28]** A receiver MUST apply the checks below, in this order, to each UDP datagram on its media port. At the first failed check it MUST drop the datagram and add 1 to the counter in the last column. It MUST NOT present any sample from a dropped datagram. One exception: a DMX packet that fails step 9 (late) is counted late, and is then presented or dropped as [02-timing.md](02-timing.md) section 9.5 says.

| Step | Check | Counter if the check fails |
| ---: | --- | --- |
| 1 | The UDP payload is at least 16 bytes. | invalid |
| 2 | Version is 0. | invalid |
| 3 | Type is 0, or 1 on a device that lists DMX in capabilities key 8. | invalid |
| 4 | The flow ID is not 0, the receiver has a committed RX map for it, a map applies to the media timestamp, and the type matches the essence of the applicable map (0 for audio, 1 for DMX). | unknown flow |
| 5 | The layout generation equals the generation of the applicable map. | wrong generation |
| 6 | The media timestamp is a multiple of the applicable map's period N. | invalid |
| 7 | The UDP payload length is `16 + 3 × N × C` (audio) or `16 + 512 × C` (DMX), with N and C from the applicable map. | invalid |
| 8 | The packet is not early: it arrives at or after instant(timestamp − N) ([02-timing.md](02-timing.md), section 9.3). | invalid |
| 9 | The packet arrives no later than its deadline ([02-timing.md](02-timing.md), section 9.3). | late (per flow) |
| 10 | No copy of this (flow ID, media timestamp) was accepted before ([03-redundancy.md](03-redundancy.md), section 4). | duplicate (per flow) |
| — | All checks pass: the receiver accepts the packet. | received (per flow) |

The order matters. The generation check (step 5) comes before the checks that use N and C (steps 6 and 7), because N and C can change with the generation. The late check (step 9) comes before the duplicate check (step 10), so every copy that arrives after its deadline is counted late.

The flow ID names one essence for the life of the flow, so a packet whose type does not match its flow's essence belongs to no known flow (step 4).

**[WIRE-29]** A receiver MUST keep the per-flow counters (received, late, lost, duplicate, minimum arrival margin) that [02-timing.md](02-timing.md) and [03-redundancy.md](03-redundancy.md) define, and report them in Status ([05-authority-and-routing.md](05-authority-and-routing.md), telemetry). This includes video RX flows ([02-timing.md](02-timing.md) section 9.6). A receiver SHOULD keep the device counters invalid, unknown flow and wrong generation, and report them in Status (`status` key 6). These device counters also count the video drops of section 9.4.

## 8. Worked example

One packet of flow 42 (`0x0000002A`), layout generation 7, path A, packet time N = 3, C = 2 channels, at 96 kHz. The media timestamp is 171 840 000 048 000 (`0x00009C499E293B80`): PTP time 1 790 000 000 s + 500 000 000 ns (see [02-timing.md](02-timing.md), section 2.3).

| Sample | Position 0 | Position 1 |
| ---: | --- | --- |
| 0 | 1 193 046 (`0x123456`) | −1 193 046 (`0xEDCBAA`) |
| 1 | 1 (`0x000001`) | −1 (`0xFFFFFF`) |
| 2 | 8 388 607 (`0x7FFFFF`) | −8 388 608 (`0x800000`) |

UDP payload, 34 bytes (16 + 3 × 3 × 2):

```text
0000  00 00 00 07 00 00 00 2a 00 00 9c 49 9e 29 3b 80   header
0010  12 34 56 ed cb aa 00 00 01 ff ff ff 7f ff ff 80   payload
0020  00 00                                             payload
```

| Bytes | Value | Field |
| --- | --- | --- |
| `00` | version 0, type 0 | version, type |
| `00` | path A | flags |
| `00 07` | 7 | layout generation |
| `00 00 00 2a` | 42 | flow ID |
| `00 00 9c 49 9e 29 3b 80` | 171 840 000 048 000 | media timestamp |
| `12 34 56` `ed cb aa` | sample 0, positions 0 and 1 | payload |
| `00 00 01` `ff ff ff` | sample 1, positions 0 and 1 | payload |
| `7f ff ff` `80 00 00` | sample 2, positions 0 and 1 | payload |

The UDP length field is 42 (8 + 34) and the IPv4 total length is 62. The path B copy of this packet is identical except byte 1, which is `01`.

## 9. Video packets

A video flow carries one video stream as standard RTP packets: SMPTE ST 2110-22 (constant bit-rate compressed video) with the JPEG XS payload format of RFC 9134. A video packet has no media header. Tunnel manages the flow (routes, multicast groups, ports, staged commit) and gives the RTP clock ([02-timing.md](02-timing.md) sections 2.5 and 9.6). SMPTE ST 2110-20 (uncompressed video) is not supported: one stream does not fit a 1 GbE link. Video flows are never A/B ([03-redundancy.md](03-redundancy.md) section 8).

The format of a video flow is the `video-format` ([cddl/common.cddl](cddl/common.cddl)) of its source stream. A route needs equal formats at both ends ([05-authority-and-routing.md](05-authority-and-routing.md) section 8.1), so this is also the format of every sink stream that the flow reaches. A receiver takes the frame rate of a video flow from the format of its sink streams.

### 9.1 Transport

| Item | Value |
| --- | --- |
| Network layer | IPv4, no options |
| Transport | UDP, then RTP (RFC 3550) |
| Destination port | The port in the flow's destination entry: the receiver's video port for unicast, the sender's video port for multicast. Default: video port 5143. |
| Source port | Any port (WIRE-03) |
| IPv4 Don't Fragment bit | Set |
| DSCP | The system's video DSCP, default 26 (AF31) |
| ECN | 0 (Not-ECT) |
| IPv4 TTL | 1 for multicast, 64 for unicast |
| UDP checksum | As for media packets (WIRE-06) |
| UDP payload | At most 1460 bytes (the standard UDP size limit of ST 2110-10) |
| RTP payload type | 96 |
| RTP SSRC | The flow ID |
| RTP clock | 90 kHz, from media time ([02-timing.md](02-timing.md) section 2.5) |
| RTP payload | ST 2110-22 with RFC 9134 (JPEG XS) |

**[WIRE-31]** A sender MUST send each video packet as one RTP packet (RFC 3550) in one UDP/IPv4 datagram in one Ethernet frame. WIRE-01, WIRE-02, WIRE-05 and WIRE-06 apply to video packets, with the video port in place of the media port. The UDP payload MUST NOT be larger than 1460 bytes, the standard UDP size limit of ST 2110-10. A sender MUST NOT use the extended UDP size limit of ST 2110-10. So the IPv4 packet is at most 1488 bytes, and every frame is within the 1522 bytes of [08-network.md](08-network.md) NET-08.

**[WIRE-32]** In each video packet, a sender MUST set the RTP version to 2, the payload type to 96 and the SSRC to the flow ID. It MUST set the RTP timestamp to rtp_v(k) of the packet's frame k ([02-timing.md](02-timing.md) section 2.5). It MUST set the marker bit, the sequence number and the RFC 9134 payload header as RFC 9134 and RFC 3550 say. The flow ID is unique in the system, so the sender does not choose a random SSRC and needs no SSRC collision handling. The copies of a packet to several unicast destinations are identical. Tunnel does not use RTCP.

**[WIRE-33]** The stream MUST match the `video-format` of its source stream: codec, width, height, frame rate and the RFC 9134 format parameters (key 5). Its rate on the wire, counted as [08-network.md](08-network.md) §6.1 counts bytes on the wire (preamble, SFD, Ethernet header, 802.1Q tag, IPv4, UDP, RTP, FCS and inter-frame gap), MUST NOT be above the peak bit rate of key 4. The master admits the flow with that rate ([05-authority-and-routing.md](05-authority-and-routing.md), link admission).

**[WIRE-34]** A sender MUST set the DSCP of each video packet to the system's video DSCP (`system-config` key 9, default 26) and the ECN field to 0. With the default, the IPv4 TOS byte is `0x68`.

### 9.2 Addressing

**[WIRE-35]** A sender MUST send each video packet to the destination socket address that its committed flow table gives (WIRE-03). For a unicast destination, this is the receiver's video socket address on path A: its path A address and its video port (`device-addresses` key 5). For a multicast flow, it is the flow's group and the sender's video port. A receiver listens for video on its own video port. The master MUST set the destination port of a multicast video flow to the video port of its receivers, and MUST NOT put receivers with different video ports in one multicast video flow. WIRE-18, WIRE-19 and WIRE-21 apply to video flows: the groups come from the same media multicast range. A video flow uses path A only: it has no path B destination and no path B group. A receiver identifies the flow by the SSRC. It MUST NOT use the source address or the source port to identify a flow.

### 9.3 Sending

**[WIRE-36]** For each committed video TX flow and each of its destinations, a sender MUST send every frame of the stream while its time is valid ([02-timing.md](02-timing.md), TIME-37), also when the picture does not change. WIRE-23 and WIRE-24 apply to video flows, with the frame start t_f(k) in place of the media timestamp and the frame in place of the packet: the sender uses the new layout for every frame whose start is at or after T. A new video flow starts with its first frame whose start is at or after T. A removed video flow ends with its last frame whose start is before T. A late commit switches at the first frame of which the sender has sent no packet. [02-timing.md](02-timing.md) section 9.6 gives when the packets of a frame are sent.

### 9.4 Receiving

RX maps of video flows follow section 7.1, with the frame start t_f(k) of a packet's frame in place of its media timestamp: the map that applies to a packet is the held map with the latest activation time at or before t_f(k). A video packet has no layout generation, so the receiver selects the map by frame only. WIRE-26 and WIRE-27 apply to video RX maps. WIRE-25 applies without its lost decision: a receiver keeps the previous map until its presentation time has passed T + L, because a video receiver decides each frame at its presentation time.

**[WIRE-37]** A receiver MUST apply the checks below, in this order, to each UDP datagram on its video port. At the first failed check it MUST drop the datagram and add 1 to the counter in the last column. It MUST NOT present any part of a dropped datagram.

| Step | Check | Counter if the check fails |
| ---: | --- | --- |
| 1 | The datagram is an RTP packet with version 2, and has at least the 4-byte RFC 9134 payload header after the RTP header. | invalid |
| 2 | The payload type is 96. | invalid |
| 3 | The SSRC is not 0, and the receiver has a committed RX map of a video flow with this flow ID. | unknown flow |
| 4 | The RTP timestamp is rtp_v(k) of a frame k at the flow's frame rate. The packet's frame k is the nearest such frame to its arrival ([02-timing.md](02-timing.md) TIME-56). | invalid |
| 5 | A map applies to t_f(k). | unknown flow |
| 6 | The packet is not early: it arrives at or after instant(t_f(k − 1)) ([02-timing.md](02-timing.md) section 9.6). | invalid |
| 7 | The packet arrives no later than the presentation time of frame k ([02-timing.md](02-timing.md) section 9.6). | late (per flow, once per frame) |
| — | All checks pass: the receiver accepts the packet into frame k. | The frame counters of [02-timing.md](02-timing.md) section 9.6 |

A video receiver does not drop packets by RTP sequence number. It uses the sequence numbers, the marker bit and the RFC 9134 payload header to find whether a frame is complete ([02-timing.md](02-timing.md) section 9.6).
