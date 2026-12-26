# Lighting control over Tunnel

> **Decision, 19 October 2026 (Judah):** Tunnel carries lighting natively as state flows: hold last state on loss, latest value wins, PTP-scheduled DMX output at Quanta gateways. The IO role converts to and from Art-Net (preferred to sACN) for third-party nodes. The master sets the queue for each essence type per system. This note's analysis stands; its recommendation (option c) is superseded.

Research note, 19 October 2026. Read-only: no code or spec changed. Question: should Tunnel carry lighting control data (DMX512, sACN, Art-Net, RDM, timecode) for Photon, and if so, how?

Context: the product split puts "control protocols for mixers, intercom or lighting" out of Tunnel scope (section 04). It also asks whether Tunnel carries only audio, or also control and video later (open question 4). The Photon role plan (15 July 2026) has Photon emit sACN and Art-Net to external DMX/RDM gateways, isolated from the real-time audio datapath.

Citation keys [S1]–[S10] refer to Sources. Spec links point into this repo.

## Summary

- **Art-Net changes three things for Tunnel (Findings 7).** ArtPoll and ArtSync are broadcast, so they reach every Tunnel device in the subnet. ArtDmx is unicast, so IGMP does not help, and each subscribing node gets its own copy. Art-Net has no source priority, so Photon backup needs a plan of its own.
- **Photon uses Tunnel media time as its show clock.** It computes the look for media time *t*, as the audio does. This gives a fixed audio-to-light offset without a wire change. The remaining error is ArtSync jitter plus the DMX frame time.
- **Lighting is small next to audio.** One universe at 44 Hz is 22 528 B/s of slot data. One 96 kHz audio channel is 288 000 B/s, so one audio channel carries the payload of about 12.8 universes. 1024 universes over sACN use about 255 Mb/s on the wire. 128 audio channels use about 317 Mb/s.
- **The main benefit of a native type is small in practice.** All gateways can start DMX frames on the same PTP tick (within 0.5 µs on hardware class). But DMX itself spreads one universe over 22.7 ms on the cable, and ArtSync already releases all universes on one packet. Measure ArtSync spread before you build anything.
- **Reject the product channel for frame data (option b).** It is reliable and ordered, so one lost frame delays newer state by 50 ms or more. It also runs on path A only. Use it later for show-control events (for example "go cue 12 at media time *t*") in a Photon namespace.

## Findings

### 1. DMX512-A (ANSI E1.11)

Edition read: E1.11-2008 (R2018) [S2]. The current edition is E1.11-2024 [S1]; this note did not check it for changes.

- Serial data at 250 kbit/s (245 to 255), bit time 4 µs [S2, Table 6]. Each slot is 1 start bit, 8 data bits and 2 stop bits [S2, 3.37, 3.39]: 11 bits, so 44 µs per slot.
- A packet is a reset sequence (BREAK, MARK AFTER BREAK, START code) and then up to 512 data slots. Transmitter BREAK is 92 µs or more; MAB is 12 µs or more [S2, Table 6].
- A full packet takes 92 + 12 + 513 × 44 = 22 676 µs. E1.11 gives "minimum update time for 513 slots 22.7 ms" and "maximum refresh rate 44 updates/s" [S2, Table 6].
- Break-to-break time is 1204 µs minimum and 1.00 s maximum [S2, Table 6]. A receiver that sees no reset sequence within the maximum has lost data [S2, 9.2].
- E1.11 does not define loss-of-data behaviour. A note says that a device should stay operating for at least 60 s and wait for the signal [S2, 9.2]. So lighting expects **hold last look**, not silence.
- Slot 512 starts about 104 + 512 × 44 = 22 632 µs after the BREAK. Within one universe, fixtures at the end of the address range get data about 22.5 ms after fixtures at the start.

### 2. RDM (ANSI E1.20)

Edition read: E1.20-2010, from a third-party copy [S4]. The current edition is E1.20-2025 [S1].

- RDM shares the DMX cable. It is half-duplex request/response. Packets use the alternate START code 0xCC [S4].
- The controller waits up to 2.8 ms for a response; the responder answers within 2 ms; the controller declares a response lost after 3 ms [S4, Tables 3-2 and 3-4]. These times include 704 µs of system delay for in-line devices [S4, Table 3-2 note 2].
- Discovery uses a binary search with collisions on the line [S4, section 7]. A gateway must run it locally. Network latency cannot fit inside the 2.8 ms window, so IP transports put a proxy in the gateway.
- Consequence for Tunnel: RDM is bidirectional, low rate and event-driven. It is control traffic, not a stream.

### 3. sACN (ANSI E1.31)

Edition read: E1.31-2016 [S3]. E1.31-2018 and E1.31-2025 supersede it. E1.31-2025 adds IPv6 [S1]. This note did not check later changes to sync.

- UDP, port 5568. Multicast group `239.255.{universe high byte}.{universe low byte}`. Universes 1 to 63 999 [S3, 6.2.7, 9.1 and Table 4].
- Data packet: 638 bytes of UDP payload for 512 slots plus the START code (octets 0 to 637) [S3, Table 1]. Sync packet: 49 bytes [S3, Table 2].
- Priority 0 to 200, default 100. Receivers use the highest priority source. Merge at equal priority is up to the receiver; E1.31 discourages order-dependent arbitration [S3, 6.2.3].
- **Universe synchronization:** a data packet names a sync address. A synchronized receiver holds the data until a sync packet arrives on that address, then acts on it [S3, 6.2.4.1, 11]. A receiver starts to synchronize at the first sync packet and stops if none arrives for 2.5 s [S3, 11.1]. **Sync is release-on-arrival.** The packets carry no timestamp (no timestamp field in [S3]). The spread between receivers is the spread of network delivery plus receiver processing.
- Rate: a source must not exceed the E1.11 maximum refresh rate unless the user configures it [S3, 6.6.1]. A source sends unchanged data 3 times, then a keep-alive every 800 to 1000 ms [S3, 6.6.2].
- Network data loss: no packets from a source for 2.5 s (`E131_NETWORK_DATA_LOSS_TIMEOUT`) [S3, 6.7.1, Appendix A]. Universe discovery is sent on universe 64 214 every 10 s [S3, Appendix A].

### 4. Art-Net 4 and RDMnet (ANSI E1.33)

Art-Net 4, Document Revision 1.4dp, 23 October 2025 [S5]:

- UDP port 0x1936 (6454) for source and destination. Port-Address is 15 bits, so 32 768 universes [S5, "Port-Address"].
- ArtDmx header is 18 bytes, followed by 2 to 512 data bytes [S5, ArtDmx packet definition]. ArtDmx must be unicast to subscribers. Broadcast is never allowed [S5, "Unicast Subscription"].
- A gateway that outputs DMX512 accepts at most 44 Hz [S5, "Refresh Rate"]. Unchanged data repeats about every 4 s; Artistic Licence recommends 800 to 1000 ms to match sACN [S5, ArtDmx].
- ArtSync is broadcast. It releases the buffered ArtDmx. Nodes fall back to non-synchronous mode after 4 s without ArtSync [S5, ArtSync]. Like sACN, it has no timestamp.
- Merge: up to two sources, HTP or LTP. If both sources fail, the output holds the last merge result [S5, "Data Merging"].
- ArtTimeCode carries hours, minutes, seconds and frames with a type: 24, 25, 29.97 drop-frame or 30 fps [S5, ArtTimeCode]. Resolution is one frame.
- ArtRdm must be unicast [S5, revision notes].

RDMnet, from ETC's reference-library documentation [S6, S7, S8] (ETC implements E1.33; this note did not read the E1.33 text):

- RDM commands travel over IP through a **broker**. Controllers and devices each hold one TCP connection to the broker [S6].
- Clients find brokers with DNS-SD service `_rdmnet._tcp`, normally over mDNS, filtered by a scope string [S7].
- LLRP is a UDP multicast recovery protocol on `239.255.250.133` and `239.255.250.134`. It works on devices with bad IP settings [S8].

### 5. Timecode

- SMPTE ST 12-1 defines time and control code. The latest edition is dated 20 February 2014 [S10]. LTC is an audio-band signal, so it can travel as one Tunnel audio channel today (**unverified** against the ST 12-1 text, which is behind a paywall).
- MIDI Time Code uses Quarter Frame and Full messages, plus optional user-bit messages [S9]. The common description of four quarter-frame messages per frame, eight for one full time, is **unverified** (the specification needs a login).
- Inside a Quanta system, Tunnel media time is a better timeline than timecode. It counts samples since the PTP epoch ([02 §2.2](../../spec/02-timing.md)) and does not wrap. Timecode matters at the system edge only, for external show-control gear.

### 6. What Tunnel offers, and where lighting does not fit

Fits:

- Media time and presentation: a receiver presents sample *t* at instant(*t* + *L*), in phase on every receiver ([TIME-40](../../spec/02-timing.md)). Hardware-class clocks are within 0.5 µs of the grandmaster with transparent clocks ([09 §1.1](../../spec/09-device-profiles.md)).
- A/B merge is by (flow ID, media timestamp) only ([03 §4](../../spec/03-redundancy.md)). It works for any payload type.
- Staged commit at a media time ([05 §9](../../spec/05-authority-and-routing.md)) would make a patch change atomic across gateways.
- Network rules already protect media from other traffic. DSCP 46 and 34 use strict priority; all other traffic is below them ([NET-07](../../spec/08-network.md)). The budget allows one best-effort frame per hop (`t_blk`, [08 §6.1](../../spec/08-network.md)). The timing test already runs DSCP 0 traffic at 90 % of line rate ([10 §6.2](../../spec/10-conformance.md)).

Does not fit:

- **Concealment.** A receiver presents zeros for missing samples ([TIME-48](../../spec/02-timing.md)). For lighting, zeros mean blackout. Lighting needs hold last look ([S2, 9.2], [S5, "Data Merging"]).
- **Late data.** Tunnel drops late packets ([TIME-46](../../spec/02-timing.md)). For lighting, a late value is still the newest state and should usually apply.
- **Packet time and frame rule.** Packet times are 3, 6, 12 and 24 samples ([README Constants](../../spec/README.md)). A lighting tick is about 23 ms, or 2208 samples at 96 kHz. The payload is 24-bit samples ([WIRE-12](../../spec/01-wire-format.md)).
- **Channel model.** A channel is "one mono audio signal" ([README Terminology](../../spec/README.md)). A universe is 512 bytes of state.
- **Egress convergence.** All packet times line up every 24 samples ([08 §7](../../spec/08-network.md)). Lighting frames sent at media DSCP on a tick boundary would add to `T_tx` and `E` of every hardware-class audio flow. 64 universes are 32 frames of 1110 bytes, 8.9 µs each at 1 Gb/s, about 284 µs in total. That is more than the whole 167 µs default hardware-class latency.
- **Qubit 2.** The PL engine handles 24-bit samples; the A9 runs control and the product channel ([09 §5.1](../../spec/09-device-profiles.md)). Qubit 2 ships without A/B (same table). So A/B for lighting is not available on the first hardware in any option.

### 7. Art-Net on a Tunnel network (decision of 19 October 2026)

Photon prefers Art-Net to sACN. Compared with sACN, this changes the following for Tunnel:

- **Broadcast.** ArtPoll and ArtSync are broadcast [S5]. Every device in the subnet receives them, including every Tunnel device. IGMP snooping ([NET-11](../../spec/08-network.md)) does not filter broadcast. The rate is low (ArtSync at most 44/s), so the load is small. But the Qubit PL MAC must pass or drop broadcast without any effect on media timing (**unverified**; see open question 3).
- **Unicast data.** ArtDmx is unicast to subscribers [S5]. If two nodes subscribe to one universe, Photon sends two copies. The console link load in the data-rate table assumes one subscriber per universe. IGMP snooping and multicast rules do not apply to ArtDmx.
- **No source priority.** sACN has per-source priority (0 to 200) for a backup console [S3]. Art-Net has only a two-source HTP or LTP merge in the node [S5, "Data Merging"]. Photon backup is therefore a Photon design question. Tunnel A/B does not help, because Art-Net is not on Tunnel.
- **Addressing.** Art-Net's traditional scheme is the 2.x.x.x and 10.x.x.x networks; Art-Net 4 also allows DHCP and custom addresses [S5] (exact text **unverified**). Tunnel uses link-local, DHCP or static addresses ([08 §2](../../spec/08-network.md)). If the Art-Net nodes use another subnet in the same VLAN, a Photon device needs an address in both subnets.

## Data-rate table

Assumptions: 44 Hz, full 512-slot universes, sent every frame (no change suppression). On-wire overhead matches the budget model of [08 §6.1](../../spec/08-network.md): preamble and SFD 8, Ethernet header 14, 802.1Q tag 4, IPv4 20, UDP 8, FCS 4, inter-frame gap 12 = 70 bytes, plus the protocol header.

Per universe:

| Format | Bytes on wire per frame | Arithmetic | kbit/s per universe |
| --- | ---: | --- | ---: |
| DMX slot data only | 512 | 512 × 8 × 44 | 180.2 |
| sACN data packet | 638 + 70 = 708 | 708 × 8 × 44 | 249.2 |
| Art-Net ArtDmx | 18 + 512 + 70 = 600 | 600 × 8 × 44 | 211.2 |
| Tunnel native sketch, 2 universes per frame | (16 + 1024 + 70) / 2 = 555 | 555 × 8 × 44 | 195.4 |

Two universes per frame is the most that fits: ⌊1456 / 512⌋ = 2 ([01 §4](../../spec/01-wire-format.md)).

Systems:

| Universes | sACN packets/s | sACN Mb/s | Art-Net Mb/s | Slot data Mb/s | Native sketch Mb/s (packets/s) | Audio channels needed for the slot data (a′, 96 kHz) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 44 | 0.25 | 0.21 | 0.18 | 0.21 (44), 1 universe per frame | 1 |
| 64 | 2 816 | 15.95 | 13.52 | 11.53 | 12.50 (1 408) | 6 |
| 256 | 11 264 | 63.80 | 54.07 | 46.14 | 50.01 (5 632) | 22 |
| 1024 | 45 056 | 255.20 | 216.27 | 184.55 | 200.05 (22 528) | 86 |

Example: sACN at 64 universes = 64 × 249.216 kbit/s = 15 949.8 kbit/s ≈ 15.95 Mb/s.

Tunnel audio for comparison: 128 channels at 96 kHz with N = 3 in one flow. The frame is 3 × 3 × 128 + 86 = 1238 bytes, at 32 000 packets/s. So 1238 × 8 × 32 000 = 316.9 Mb/s per direction, which matches [NET-05](../../spec/08-network.md).

Payload ratio: one 96 kHz audio channel is 96 000 × 3 = 288 000 B/s. One universe at 44 Hz is 512 × 44 = 22 528 B/s. 288 000 / 22 528 = 12.8. The a′ column uses 12 universes per channel. A 23 ms tick holds 2208 × 3 = 6624 bytes per channel, and 12 framed universes of about 520 bytes (512 slots, header, CRC) use 6240 of them. At 48 kHz, the figure is 6 universes per channel.

Reading the table:

- 64 to 256 universes add 5 % to 20 % of the audio load. This is easy on 1 GbE.
- 1024 universes over sACN plus 128 × 128 audio would use about 572 Mb/s in one direction on the console link. That still fits 1 GbE. The packet rate (45 056 extra packets/s) matters more than the bit rate for a Zynq A9 or a PC stack (capacity **unverified**).
- A gateway receives only the universes it joins (IGMP snooping, [NET-11](../../spec/08-network.md)), so gateway links carry much less.

## Options compared

- **(a) Native lighting media type.** Header type 1 = lighting, universes as flow positions, a lighting tick in media time, PTP-scheduled DMX output.
- **(a′) Lighting data in audio channels.** Photon frames DMX universes into 24-bit samples of ordinary Tunnel channels. The gateway decodes them and starts each DMX packet at the presentation time of its tick. Tunnel sees only audio.
- **(b) Product channel.** Lighting frames as product messages in a Photon namespace.
- **(c) Not native.** Art-Net runs beside Tunnel on the same network. The IO role bridges only timecode or legacy cases. The table compares sACN, which was the first choice in this research; the Art-Net differences are in Findings 7.

| Criterion | (a) Native type | (a′) Data in audio channels | (b) Product channel | (c) sACN or Art-Net beside Tunnel |
| --- | --- | --- | --- | --- |
| Wire header | New type value ([WIRE-07](../../spec/01-wire-format.md)); a new payload format | No change | No change | No change |
| Flow model | Universes are not channels; new term, new build key | Unchanged; data channels are ordinary channels | Lanes, not flows | None |
| Packet time | New tick, for example 2208 samples (96 kHz) or 1104 (48 kHz) = 23.0 ms, a multiple of 24 | Audio packet times; the tick is a product framing | None; reliable messages | None; sACN rate up to 44 Hz |
| Loss semantics | Needs hold last look instead of [TIME-48](../../spec/02-timing.md) zeros | Product CRC detects a gap and holds last look; zeros and edge fades never reach a fixture | Retransmit; head-of-line blocking 50 ms or more ([07 §6.2](../../spec/07-product-channel.md)) | Standard: 2.5 s loss timeout, gateway hold policy [S3] |
| A/B | Works as is ([03 §4](../../spec/03-redundancy.md)) | Works as is | No: path A only ([PROD-01](../../spec/07-product-channel.md)) | No. sACN priority gives source backup [S3]; Art-Net has only a two-source merge [S5] |
| Routing and commit | Atomic patch at a tick | Atomic at commit time *T* | Product-defined | Console patch; no system commit |
| Latency budget | Must not use media DSCP on tick boundaries ([08 §7](../../spec/08-network.md)) | Normal audio budget; costs flow slots | DSCP 0; no impact | DSCP 0; already within `t_blk` and the background-traffic test |
| Sync quality between gateways | PTP: 0.5 µs (hardware), 100 µs (host) | Same as (a) | No timing | Release-on-arrival; spread **unverified**, to be measured |
| Third-party gateways | Need an IO role converter | Need an IO role converter | Need an IO role converter | Work directly |
| Spec and code cost | High: 01, 02, 05, 08, 09, CDDL, 10 | Low: one data-channel guard | Very low: one namespace row | Very low: one 08 section and one rule |
| RDM | Does not fit (request/response) | Does not fit | Fits the transport | Gateways, ArtRdm or RDMnet [S5, S6] |

## Open questions

1. What is the real node-to-node spread with ArtSync on a Tunnel network? This note found no primary measurement (**unverified**). To measure it: 2 to 4 Art-Net nodes with ArtSync, Tunnel 128 × 128 audio as background, and a PTP-referenced scope on the DMX BREAK edges.
2. Does the Qubit PL MAC put A9 (best-effort) frames behind media frames on transmit, and does it drop or pass broadcast (ArtPoll, ArtSync) with no effect on media? The `T_tx` term in [08 §6.1](../../spec/08-network.md) counts media frames only. A Qubit that runs Photon sends Art-Net from the same port (**unverified**; see the [FPGA guide](../../fpga/README.md) `multiflow/` arbitration).
3. Can a Zynq A9 or the host library send about 45 000 ArtDmx packets/s (1024 universes, more with several subscribers per universe) next to its Tunnel work? **Unverified.**
4. Is the IO role the right owner for timecode generation (LTC, MTC, ArtTimeCode from media time), or does Photon own it?

## Sources

External (primary unless noted):

- [S1] ESTA Technical Standards Program, published documents list (current editions; downloads are free): https://tsp.esta.org/tsp/documents/published_docs.php
- [S2] ANSI E1.11-2008 (R2018), USITT DMX512-A (superseded by E1.11-2024): https://tsp.esta.org/tsp/documents/docs/ANSI-ESTA_E1-11_2008R2018.pdf
- [S3] ANSI E1.31-2016, Lightweight streaming protocol for transport of DMX512 using ACN (superseded by E1.31-2018 and E1.31-2025): https://tsp.esta.org/tsp/documents/docs/E1-31-2016.pdf
- [S4] ANSI E1.20-2010, RDM (superseded by E1.20-2025). Third-party copy of the ESTA document, read because the ESTA download needs a session: https://getdlight.com/media/kunena/attachments/42/ANSI_E1-20_2010.pdf
- [S5] Artistic Licence, Art-Net 4 specification, Document Revision 1.4dp, 23 October 2025: https://art-net.org.uk/downloads/art-net.pdf
- [S6] ETC, RDMnet library documentation, "How it works" (implementer documentation, not the E1.33 text): https://etclabs.github.io/RDMnetDocs/head/how_it_works.html
- [S7] ETC, RDMnet library documentation, "Discovery": https://etclabs.github.io/RDMnetDocs/head/discovery.html
- [S8] ETC, RDMnet library documentation, "LLRP": https://etclabs.github.io/RDMnetDocs/head/llrp.html
- [S9] The MIDI Association, MIDI Time Code (RP-004-008 v4.2.1; the PDF needs a login): https://midi.org/midi-time-code
- [S10] SMPTE Document Library, ST 12-1 Time and Control Code, version index: https://pub.smpte.org/doc/st12-1/

Internal:

- Tunnel spec: [README](../../spec/README.md), [01](../../spec/01-wire-format.md), [02](../../spec/02-timing.md), [03](../../spec/03-redundancy.md), [05](../../spec/05-authority-and-routing.md), [07](../../spec/07-product-channel.md), [08](../../spec/08-network.md), [09](../../spec/09-device-profiles.md), [10](../../spec/10-conformance.md), [common.cddl](../../spec/cddl/common.cddl)
- Quanta product split, sections 03, 04, 05 and open question 4
- Photon lighting console role plan, 15 July 2026
