# 10 Conformance

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026.

This document defines how an implementation shows that it conforms to Tunnel v0. Conformance is functional: packet formats, control behaviour and the integrity of audio, DMX and video. A test suite checks these automatically. Timing is not part of the automatic suite. Each product measures its timing by hand with the method in section 6.

Terms, conventions, identifiers and constants are in [README.md](README.md). The test vector format is in [vectors/README.md](vectors/README.md).

## 1. Claims

**[CONF-01]** A conformance claim MUST name the implementation and its version, its latency class, its named profile if it has one (09-device-profiles.md section 5), its declared capabilities, and the versions of this specification and of the conformance suite.

**[CONF-02]** An implementation MUST pass every test in section 3 that applies to it. The "Applies" field of each test uses these codes:

| Code | The test applies to |
| --- | --- |
| all | Every device. |
| hw | Hardware-class devices. |
| host | Host-class devices. |
| mc | Master-capable devices. The DUT acts as master. |
| ab | Devices that declare A/B redundancy. |
| sc | The macOS sound card profile (09-device-profiles.md section 5.4). |
| lc | The Linux sound card profile (09-device-profiles.md section 5.5). |
| dmx | Devices that list dmx in capabilities key 8 (09-device-profiles.md section 2.1). |
| video | Devices that list video in capabilities key 8 (09-device-profiles.md section 2.2). |
| pr (proposed) | Devices that declare protected receive, capabilities key 12 (09-device-profiles.md section 2.3). |
| ps (proposed) | Devices that declare protected send, capabilities key 13 (09-device-profiles.md section 2.3). |

A test with two codes joined by "and" applies to devices that have both. Tests with the code mc apply to every master-capable device, whatever its capabilities key 8 lists: the master builds and admits flows of every essence for other devices (05-authority-and-routing.md section 8).

Informative: the essence tests that each named profile must pass, from the essences that 09-device-profiles.md section 5 gives it.

| Profile | Essences (key 8) | Tests marked dmx | Tests marked video |
| --- | --- | --- | --- |
| Qubit 2 (5.1) | audio | No | No |
| Qubit 1 PS version (5.2) | audio | No | No |
| Host library (5.3) | audio, dmx | Yes | No |
| macOS sound card (5.4), Linux sound card (5.5) | audio | No | No |

Qubit 2 and the host library are master-capable, so they pass the mc tests for DMX and video routing (CT-AB-07, CT-ROUTE-20 to CT-ROUTE-22, CT-DISC-12, CT-NET-06). v0 names no video profile. A device that lists video passes the video tests.

> **Proposed amendment (protected flows, not in force).** The codes pr and ps, and the tests CT-AB-08 to CT-AB-14, CT-ROUTE-23 and CT-ROUTE-24, are part of the [protected flows proposal](../plans/2026-11-05-tunnel-protected-flows-proposal.html). No named profile of 09 declares keys 12 or 13 yet. Every master-capable device passes CT-ROUTE-23 and CT-ROUTE-24 (code mc).

**[CONF-03]** An implementation MUST pass every test vector set that covers a function it implements (section 5).

**[CONF-04]** Each release of a product MUST include a timing report made with the method in section 6.

## 2. Test setup

### 2.1 Reference peer

**[CONF-05]** The reference peer MUST be built on Tunnel core and the host library. It MUST run on Linux, on a computer with at least two Ethernet ports that make hardware timestamps (for example Intel i210 or i225). It MUST be able to:

| Ability | Use |
| --- | --- |
| Act as master, backup master, device (sender and receiver) and client | Most tests. |
| Emulate several devices, each with its own device ID and IPv4 address | Multi-device and master tests. |
| Act as a foreign master: another system ID, no Tunnel TLV, or a bad HMAC | Announce filtering. |
| Impair the datagrams that it sends: drop, delay, duplicate, reorder or corrupt them by rule (for example "drop path A packets with timestamps from *x* to *y*") | Loss, late, merge and product channel tests. |
| Record every datagram that it receives, with a hardware receive timestamp | Format checks and timing. |
| Check the test pattern (section 2.4) in the audio that it receives | Audio integrity. |
| Send and receive DMX flows with the DMX test pattern, and check it ([CONF-16]) | DMX tests. |
| Send and receive video flows (ST 2110-22, RFC 9134) with test frames, reassemble frames, check them ([CONF-17]), and check ST 2110-21 packet timing | Video tests. |

The conformance suite runs on the reference peer. It is part of the tunnel repository.

**[CONF-06]** The suite MUST write a report that lists, for each test ID: applies or skipped (with the reason), pass or fail, and the logs and captures of the run.

### 2.2 Networks

| ID | Network |
| --- | --- |
| N1 | A direct cable between the DUT and the reference peer. |
| N2 | One switch set up as 08-network.md requires (IGMP snooping with one querier, strict priority for DSCP 46 and 34, no Energy-Efficient Ethernet, no jumbo frames). The DUT and two ports of the reference peer connect to it. |
| N3 | Two independent networks, A and B. Each is an N2 network. |
| N4 | Two IPv4 subnets joined by a router. |

### 2.3 DUT test mode

**[CONF-07]** A DUT MUST have a test mode. Only a local setting can turn it on. It MUST be off by default. A network message MUST NOT turn it on.

**[CONF-08]** In test mode the DUT MUST host a test sink endpoint and a test source endpoint. Each has as many channels as the largest endpoint that the DUT supports. The test source has two settings:

| Setting | Source channel *k* at media time *m* carries |
| --- | --- |
| `loopback` (default) | The sample that sink channel *k* presents at media time *m*, taken at the DUT's handoff points. The loopback adds no samples of delay. |
| `impulse` | Channel 0: the marker value 0x7FFFFF when *m* mod rate = 0, else 0. Every other channel: the test pattern *v*(*k*, *m*) (section 2.4). |

So a sample that leaves the reference peer with timestamp *t* comes back from a `loopback` DUT with timestamp *t* + *L*, where *L* is the declared latency of the flow into the DUT.

> **Proposed amendment (protected flows, not in force).** A DUT that declares protected send (key 13) MUST also host, in test mode, a second test source endpoint with the same channel count and settings, and its test sources MUST have a third setting, `withhold`: the app marks as not rendered ([03](03-redundancy.md) AB-25) each cycle (host class) or each block of 12 samples (hardware class) whose start *m* has ⌊*m* / 12⌋ mod 1000 = 0, and every media time in the windows that the test sets. In `withhold`, the test sources otherwise act as `loopback`.

A DUT that lists dmx in capabilities key 8 MUST also host, in test mode, a DMX test sink endpoint and a DMX test source endpoint, each with as many universes as its largest DMX endpoint. A DUT that lists video MUST also host a video test sink endpoint and a video test source endpoint, each with as many streams as its largest video endpoint, with the same `video-format` for stream *k* of both. These test sources always loop back:

| Test source | Channel *k* carries |
| --- | --- |
| DMX | In the packet of tick start *t*: the data that DMX test sink universe *k* holds at the send handoff of *t* (02 TIME-57). Zeros before the sink has had any data. |
| Video | As frame *j*: the codestream of the last frame that video test sink stream *k* presented at or before the send handoff of t_f(*j*) (02 TIME-63), unchanged. Before the sink has presented a frame, any frame in the format. |

So a DMX universe that leaves the reference with timestamp *t* comes back in the first tick at or after *t* + *L*: with timestamp *t* + one DMX tick when *L* is less than one tick. A video frame *k* comes back as frame *j*, the first frame with t_f(*j*) ≥ t_f(*k*) + *L*. At 60 Hz and 96 kHz with the default video latency (3200 samples), *j* = *k* + 2.

**[CONF-09]** A hardware-class DUT MUST have three digital test outputs. Each output pulse MUST be at least 1 µs wide. The delay from the event to the rising edge MUST be fixed, and the DUT documentation MUST state it with an uncertainty of 10 ns or less.

| Output | Rising edge at |
| --- | --- |
| PPS | The sample clock edge for each media time *m* where *m* mod rate = 0. |
| TX marker | The TX handoff of a marker sample (0x7FFFFF) on channel 0 of the test source endpoint. |
| RX marker | The RX handoff of a marker sample (0x7FFFFF) on channel 0 of the test sink endpoint. |

A DUT also needs, outside the protocol: a way to power-cycle or restart it, the local CreateSystem command (06-discovery-and-adoption.md), and a way to corrupt its stored state for CT-PROF-04.

### 2.4 Test patterns and integrity

The test pattern value for source channel index *c* at media time *t* is the 24-bit word:

*v*(*c*, *t*) = (*c* mod 256) × 65 536 + (*t* mod 65 536)

The high byte names the channel. The low 16 bits name the time. So a check finds swapped channels, sample offsets and byte order errors.

**[CONF-10]** "The pattern check passes" means that every sample that the reference peer receives equals the value that the test expects. The only exceptions are samples that the test makes missing on purpose. A missing sample MUST be zero. Samples within 1 ms of a gap MAY differ from the expected value, because a receiver may fade.

The DMX test pattern value for source universe index *u*, tick index *k* (the tick start divided by the DMX tick) and slot *s* (1 to 512) is the byte:

| Slot *s* | *d*(*u*, *k*, *s*) |
| --- | --- |
| 1 | *u* mod 256 |
| 2 | ⌊*k* / 256⌋ mod 256 |
| 3 | *k* mod 256 |
| 4 to 512 | (*s* + *k*) mod 256 |

So a check finds swapped universes, tick offsets and slot offsets.

**[CONF-16]** "The DMX pattern check passes" means that every universe of every DMX packet that the reference peer receives equals the pattern of the tick that the test expects. Where the test makes a tick missing on purpose, the expected data is the data that the DUT presented last before it (hold, 02 TIME-61). It is never zeros.

The reference peer's video test stream has one test frame per frame index *k*: a valid codestream in the stream's format whose picture names *k*. So no two frames of a test have equal codestreams.

**[CONF-17]** "The video frame check passes" means that every frame that the reference peer receives has the codestream of the frame that the test expects. Where the test makes a frame incomplete on purpose, the expected frame is the frame that the DUT presented last before it (repeat, 02 TIME-64).

### 2.5 Timer tolerance

**[CONF-11]** Unless a test says otherwise, a measured time conforms when it is within ±10 ms or ±10 % of the specified value, whichever is larger. The reference peer measures times with its hardware timestamps.

## 3. Test catalogue

Each test gives: what it applies to, the network, the procedure, the pass criteria and the requirements it covers. In "Covers", a reference such as "05: staged commit" means every requirement in 05-authority-and-routing.md on that topic. Section 4 keeps the mapping complete ([CONF-12]).

Unless a test says otherwise, the DUT is adopted into a system at 96 kHz, the reference peer is master, test mode is on, and a loopback route runs: reference source channels 0 to 7, through the DUT test sink and test source, back to the reference. The flows use the default packet time and declared latency of their class. "The DMX loopback" is a route from reference DMX source universes 0 to *U* − 1 through the DUT DMX test sink and test source back to the reference, with *U* the universe count of the DUT test endpoints. "The video loopback" is the same for every stream of the DUT video test endpoints. A test runs them only when it says so.

### 3.1 Wire format (01)

**CT-WIRE-01 Media header.** Applies: all. Network: N1.
Procedure: capture the DUT's media packets for 10 s.
Pass: version 0; type 0 (audio flows); path flag 0; reserved flag bits 0; generation and flow ID equal the committed values; timestamps increase by exactly the packet time with no gaps; UDP destination port equals the flow destination; payload length is channels × packet time × 3; no IP fragments; Don't Fragment set; IPv4 TTL 1 for multicast and 64 for unicast; UDP checksum correct, or 0 only from a hardware-class DUT.
Covers: 01: transport, media header, payload length, ports.

**CT-WIRE-02 Payload packing and channel order.** Applies: all. Network: N1.
Procedure: for each packet time that the DUT declares, run the loopback with 1 channel, 2 channels and the frame rule limit. Route reference channels to the DUT in reverse order and with gaps in the channel indices.
Pass: the pattern check passes. Every captured payload is 24-bit, big-endian and sample-major, in the flow's channel order.
Covers: 01: sample format, payload layout, frame rule; 05: flow channel order; [PROF-03], [PROF-04].

**CT-WIRE-03 Receive validation.** Applies: all. Network: N1.
Procedure: in the flow to the DUT, the reference replaces single packets with: version 1; type 2; type 1 (the DMX type, in this audio flow); the old generation; an unknown flow ID; a payload one byte short; a wrong non-zero UDP checksum; two IPv4 fragments; a copy sent 2 × N samples before its timestamp (early).
Pass: the DUT drops each such packet. The returned audio is zero for exactly those packets. Other audio is intact.
Covers: 01: receive checks, generation, fragments, checksum; 02: early packets; README: Versions.

**CT-WIRE-04 Late, lost and repeated packets.** Applies: all. Network: N1.
Procedure: the reference drops 100 packets, delays 100 packets past their deadline, and sends 100 packets twice, at known timestamps.
Pass: the returned audio is zero for exactly the dropped and late packets. The DUT's late, lost and duplicate counts match the injected counts. Repeated packets do not change the audio.
Covers: 01: drop rules, counters; 02: late and lost packets, concealment; 03: duplicates on a single-path flow; 05: telemetry; [PROF-06], [PROF-15].

**CT-WIRE-05 DMX packets.** Applies: dmx. Network: N1.
Procedure: run the DMX loopback for 60 s with flows of 1 universe and of 2 universes, at 96 kHz and at 48 kHz. For 10 s of each run, the reference sends the same data in every tick. Capture the DUT's DMX packets.
Pass: byte 0 is `0x01`; path flag 0; reserved flag bits 0; generation and flow ID equal the committed values; every timestamp is a tick start (a multiple of 2208 at 96 kHz, 1104 at 48 kHz), and the timestamps of a flow increase by exactly one tick with no gap, also while the data does not change; UDP payload length is 16 + 512 × *U*; the universes follow the flow's channel order; DSCP is the system's DMX DSCP (key 8); no IP fragments; Don't Fragment set; TTL as CT-WIRE-01. The DMX pattern check passes.
Covers: [WIRE-07], [WIRE-11], [WIRE-14], [WIRE-15], [WIRE-22], [WIRE-30], [WIRE-04]; [TIME-03], [TIME-57]; [PROF-53].

**CT-WIRE-06 DMX receive validation.** Applies: dmx. Network: N1.
Procedure: run the DMX loopback. In the flow to the DUT, the reference replaces single packets with: type 0 (in this DMX flow); a payload one byte short; a payload of one more universe; a timestamp 24 samples after a tick start; the old generation; a copy that arrives before instant(*t* − one tick) (early).
Pass: the DUT drops each such packet. For each such tick it holds the data of the tick before, and it counts the tick lost. The DMX pattern check passes for every other tick.
Covers: [WIRE-28] (DMX), [TIME-59] (early), [TIME-61].

**CT-WIRE-07 Video packets.** Applies: video. Network: N1.
Procedure: run the video loopback for 60 s for each format that the DUT declares, in a system at 96 kHz and in one at 48 kHz. Run it once with the flow from the DUT unicast to the reference, and once multicast to the reference and an emulated receiver. Capture the DUT's video packets.
Pass: every packet is RTP version 2 with payload type 96 and SSRC equal to the committed flow ID; every packet of frame *k* has RTP timestamp rtp_v(*k*) (02 §2.5, the `video-time` vectors), and the frames of a flow follow each other with no gap; no packet of frame *k* arrives before instant(t_f(*k*)) − *A* (*A*: the class bound of 02 §8); the packets of each frame meet the ST 2110-21 sender timing that ST 2110-22 requires; UDP payload at most 1460 bytes; no frame over 1522 bytes; no IP fragments; Don't Fragment set; TTL 1 for multicast and 64 for unicast; DSCP is the system's video DSCP (key 9); the UDP destination is the reference's video port (unicast), or the group and the DUT's video port (multicast); no packet has a path B destination; the rate on the wire in each 1 s window, counted as [PROF-57] says, is at most `video-format` key 4; the DUT sends no RTCP. The video frame check passes.
Covers: [WIRE-31], [WIRE-32], [WIRE-33], [WIRE-34], [WIRE-35], [WIRE-36]; [TIME-55], [TIME-63]; [PROF-55], [PROF-57].

**CT-WIRE-08 Video receive validation.** Applies: video. Network: N1.
Procedure: run the video loopback. In the flow to the DUT, the reference replaces single packets of single frames with: RTP version 1; payload type 97; an SSRC that no flow has; the flow ID of an audio flow into the DUT as SSRC; an RTP timestamp that is not rtp_v of any frame at the flow's frame rate; a datagram with only the RTP header; a copy that arrives before instant(t_f(*k* − 1)) (early).
Pass: the DUT drops each such packet. Each frame with a replaced packet is not complete, so the DUT repeats the frame before it and counts the frame lost. The video frame check passes.
Covers: [WIRE-37]; [TIME-56], [TIME-64], [TIME-65].

### 3.2 Timing (02)

**CT-TIME-01 Follower messages.** Applies: all. Network: N1.
Procedure: capture PTP traffic for 60 s after the DUT locks.
Pass: no Announce, Sync or Follow_Up from the DUT; Delay_Req is unicast to the address that the master's Sync comes from, on UDP 319, with the system's domain number and DSCP 46; on each port, no interval between two Delay_Req is shorter than the README minimum (with the tolerance of [CONF-11]), and the mean interval is at most twice the minimum (02 TIME-09); the DUT has joined 224.0.1.129 (IGMP report seen).
Covers: 02: PTP profile, intervals, transport.

**CT-TIME-02 Lock report.** Applies: all. Network: N2.
Procedure: (a) start the DUT and read its Status messages for 10 minutes. (b) Repeat with the reference master's clock frequency offset by +200 ppm, then by −200 ppm.
Pass: in each run the DUT reports clock state `locked` (`status` key 2). After lock, the reported offset stays within its class limit.
Covers: 02: servo states, frequency range; 05: Status clock fields; [PROF-08], [PROF-14] (reported value only; section 6 measures it).

**CT-TIME-03 Announce as master.** Applies: mc. Network: N1.
Procedure: make the DUT master (CreateSystem, or a handover). Capture its Announce messages for 60 s.
Pass: Announce interval as README; priority1 1; clockClass 248; clockAccuracy 0x22 (hw) or 0x27 (host); priority2 equal to the stored fallback priority; a Tunnel TLV in every Announce with the system ID, the current epoch, the control socket address and an HMAC that verifies with the system key.
Covers: 02: Announce fields, Tunnel TLV, priority scheme; [PROF-01].

**CT-TIME-04 Foreign and forged Announce.** Applies: all. Network: N1.
Procedure: with the DUT locked, the reference also sends Announce messages from a second clock with better values: (a) no Tunnel TLV; (b) another system ID; (c) a bad HMAC; (d) a valid TLV with an epoch below the highest the DUT accepted.
Pass: in each case the DUT keeps following the reference master and its media continues with no gap.
Covers: 02: Announce authentication, BMCA input filter; 05: epoch.

**CT-TIME-05 Listen before claim.** Applies: mc. Network: N1.
Procedure: (a) make the DUT master, then restart it while the reference holds the master role with the same system and a higher epoch. (b) Restart the DUT with no master present. (c) With the DUT a locked follower, take its link down for 5 s, then up again, while the reference stays master. (d) Make the DUT master with the reference a follower, take the DUT's link down for 5 s with the reference powered off, then up again.
Pass: (a) the DUT sends no Announce for at least 1 000 ms after link-up, then follows; it never sends priority1 1, and a table read shows priority1 128 (02 TIME-19). (b) The DUT sends no Announce for at least 1 000 ms after link-up. Then it sends Announce with established = 0, priority1 128 and its stored epoch E_s for 1 000 ms (T_settle), then established = 1, priority1 1 and epoch E_s + 1. (c) The DUT sends no Announce after link-up, follows the reference again, and its next Register carries the old accepted epoch (it took no epoch while the link was down). (d) The DUT sends no Announce for at least 1 000 ms after link-up, then sends Announce with established = 1, priority1 1 and the same epoch. When the reference starts again, it accepts that epoch and its table version does not change.
Covers: 02: listen before claim, clock state machine, priority1 storage, [TIME-51]; 05: election, epoch, persistence.

**CT-TIME-06 Media time.** Applies: all. Network: N1.
Procedure: with the reference as master, compute the send lateness e of each DUT media packet from its arrival time, its timestamp *t* and its packet time *N*. hw: e = arrival − (*t* + *N*) / rate. host: e = arrival − (*t* + *N* − *B*) / rate, where *B* is the DUT's cycle size, so e counts from the nominal start of the cycle that completed the packet (09-device-profiles.md section 4.6).
Pass: hw: −(1 sample period + 1 µs) ≤ e ≤ 20 µs. host: −100 µs ≤ e ≤ 2 ms.
Covers: 02: media time; [PROF-10], [PROF-16].

**CT-TIME-07 Clock step.** Applies: all. Network: N1.
Procedure: with the DUT locked and the loopback running: (a) the reference delays single Sync messages by 50 µs (hw) or 5 ms (host), one in every 16; (b) the reference master steps its clock by +1 ms and keeps the new time.
Pass: (a) the DUT never steps: its media continues with no gap. (b) the DUT steps once, only after its filtered offset stayed above S (02 section 7.4, rows 9 and 11); it presents zeros until packets of the new timeline arrive; its TX flows restart at a packet boundary of the new timeline; the reference counts the gap as lost; then the pattern check passes again.
Covers: 02: offset filter, clock step, media restart, media while time is valid.

**CT-TIME-08 DMX presentation, hold and late.** Applies: dmx. Network: N1.
Procedure: run the DMX loopback. *L* is `system-config` key 1. In separate phases, the reference: (a) changes nothing for 60 s; (b) drops 100 single ticks and one run of 50 ticks; (c) delays 100 single packets of tick *t* to instant(*t* + *L*) + 5 ms, so they are late but arrive before the packet of the next tick; (d) holds back 100 single packets of tick *t* and sends each just after the packet of tick *t* + one tick.
Pass: in every phase, the flow into the DUT has `flow-rx` key 5 equal to key 1 (also when the flow is hardware class), and the DUT returns the data of tick *t* in the first tick at or after *t* + *L*. (a) The DMX pattern check passes. (b) For each dropped tick, the DUT holds the data of the tick before; after the run of 50 it holds the same data for 50 ticks, then continues; never zeros. Lost equals the dropped ticks. (c) The DUT presents each late packet at once: the returned data is as in (a). Late is 100; received and lost do not count those ticks. (d) The DUT drops each held-back packet: the returned data skips tick *t* and holds the tick before it until tick *t* + one tick is presented. Late is 100, and lost does not count those ticks.
Covers: [TIME-58], [TIME-60], [TIME-61], [TIME-47] (DMX); [ROUTE-40] (DMX latency); [PROF-54].

**CT-TIME-09 Video presentation and repeat.** Applies: video. Network: N1.
Procedure: run the video loopback with frame rates 50, 59.94 and 60 Hz (those that the DUT declares), in a system at 96 kHz and in one at 48 kHz. In separate phases, the reference: (a) changes nothing for 60 s; (b) drops one packet of each of 100 frames, and every packet of 20 consecutive frames; (c) delays the last packet of each of 100 frames to just after the frame's presentation time; (d) commits a raise of `system-config` key 10 by 1600 samples (96 kHz) or 800 samples (48 kHz), then a fall by the same amount.
Pass: in every phase the flow into the DUT has `flow-rx` key 5 equal to key 10, and frame *k* comes back as the first frame *j* with t_f(*j*) ≥ t_f(*k*) + *L*. (a) The video frame check passes; received counts every frame, and late, lost and duplicate are 0. (b) For each incomplete frame, the DUT repeats the frame before it, and never presents the incomplete frame later. Lost equals the incomplete frames. (c) As (b), and late is 100: each late frame is also lost. (d) At each *T*, the DUT repeats frames (raise) or drops frames (fall) only as [TIME-64] says, and presentation never goes back in time. After *T*, frame *k* comes back as the first frame *j* with t_f(*j*) ≥ t_f(*k*) + *L*_new.
Covers: [TIME-64], [TIME-65], [TIME-66]; [WIRE-29] (video counters); [ROUTE-40] (video latency).

### 3.3 A/B redundancy (03)

**CT-AB-01 Dual send.** Applies: ab. Network: N3.
Procedure: route the DUT test source to the reference as an A/B flow. Capture both paths.
Pass: every packet appears on both paths with the same flow ID, generation, timestamp and payload. The path flag is 0 on path A and 1 on path B. The two copies leave within 5 µs of each other (hw) or within one packet time (host). Then the reference takes the DUT's path B link down for 10 s: the path A copies continue with no gap and no change.
Covers: 03: sending, sender skew, one path down.

**CT-AB-02 Merge.** Applies: ab. Network: N3.
Procedure: send the flow to the DUT on both paths. Impair it in four phases of 60 s: drop all of path A; drop all of path B; drop alternate packets on each path; drop 1 % at random on each path, independently.
Pass: the pattern check passes, with gaps only where both copies were dropped. The duplicate count in telemetry equals the number of packets where both copies arrived.
Covers: 03: merge; 05: telemetry.

**CT-AB-03 Skew.** Applies: ab. Network: N3.
Procedure: delay path B by steps from 0 up to past the deadline.
Pass: no gaps while path A arrives in time. Path B copies after the deadline are counted late.
Covers: 03: skew.

**CT-AB-04 A/B only between capable devices.** Applies: mc and ab. Network: N3.
Procedure: the DUT is master. Emulated devices, some with A/B and some without, ask for routes.
Pass: the DUT builds A/B flows only when the sender and every receiver declare A/B.
Covers: 03: capability rule; [PROF-19].

**CT-AB-05 PTP on two paths.** Applies: ab. Network: N3.
Procedure: the reference master sends PTP on both paths. With the DUT locked and its parent port on path A: block PTP on path A; restore it; block PTP on both paths for 10 s; restore both.
Pass: the DUT sends Delay_Req on both ports. When path A is blocked it moves its parent port to path B within T_sync_rx plus one Sync interval, with no clock step and no audio gap. It does not move back when path A returns. It reports clock state `holdover` only while both paths are blocked, and its media continues.
Covers: 03: timing on two paths.

**CT-AB-06 DMX on two paths.** Applies: ab and dmx. Network: N3.
Procedure: run the DMX loopback as A/B flows in both directions. Capture both paths from the DUT. Impair the flow to the DUT in phases of 60 s: drop all of path A; drop all of path B; drop alternate packets on each path; delay the path B copies of 100 single ticks past their deadline while their path A copies arrive in time; drop both copies of 100 single ticks.
Pass: the DUT sends every packet on both paths with the path flag of the path; the two copies leave within 24 samples of each other (5 µs for a hardware-class DUT). The DMX pattern check passes, with holds only for the ticks where both copies were dropped. The late path B copies are counted late and are not presented. The duplicate count equals the number of ticks where both copies arrived in time.
Covers: [AB-21]; [AB-06], [AB-09] (DMX); [TIME-60].

**CT-AB-07 Video is never A/B.** Applies: mc. Network: N3.
Procedure: the DUT is master. Two emulated devices with A/B list audio and video. A client routes audio and video between them.
Pass: the audio flows are A/B. Every video flow has `flow-tx` key 5 false, no path B destination and no `flow-rx` key 8.
Covers: [AB-22] (master), [AB-02]; 05: flow building (video).

**CT-AB-08 Protected receive: switch and stay.** *Proposed.* Applies: pr. Network: N2.
Procedure: the reference peer is master and emulates two senders S_m and S_b that are not master-capable and declare key 13. It sets one group whose main endpoint (on S_m) and backup endpoint (on S_b) have the channel count of the DUT test sink, routes every main channel to the test sink, and routes the DUT test source (`loopback`) back to itself. S_m sends the test pattern *v*(*c*, *t*). S_b sends *v*(*c* + 128, *t*), so each returned sample shows its side. When the DUT reports the group armed: (a) drop every S_m packet from media time *x* on, on both paths; (b) send them again from *x* + 10 s; (c) send ProtectSwitch with side main; (d) drop one single S_m slot while S_b is valid.
Pass: (a) every channel returns *v*(*c*, *t*) for *t* < *x* and *v*(*c* + 128, *t*) for *t* ≥ *x*: one cut at the same sample on every channel, and no missing or zero sample. The DUT sends ProtectReport with media time *x* ([CONF-11] tolerance). (b) The DUT stays on the backup. (c) The DUT cuts to the main at the first group slot after the command, with no missing sample, and reports side main and armed. (d) As (a), at that slot. Status key 7 shows the side and the arm state in every step.
Covers: [AB-23], [AB-26] to [AB-29], [AB-31], [AB-34].

**CT-AB-09 No switch without a valid backup.** *Proposed.* Applies: pr. Network: N2; part (c) N3 and ab.
Procedure: as CT-AB-08. (a) Drop both S_m and S_b for 100 consecutive slots. (b) Drop S_b for 10 s; in that time, drop S_m for 10 slots. (c) Make the main flow A/B and drop all of its path A copies.
Pass: (a) and (b): zeros where S_m is missing, no cut and no ProtectReport; the main plays again when it returns. (c) No cut, no gap.
Covers: [AB-23], [AB-27].

**CT-AB-10 Re-arm after a master transaction.** *Proposed.* Applies: pr. Network: N2.
Procedure: as CT-AB-08. (a) The reference commits a transaction at T that raises the arm count (ROUTE-89), and stops S_m from T to T + 0.5 s. (b) The same, but S_m does not return; S_b stays valid. (c) Restart the DUT while S_m stays stopped and S_b is valid.
Pass: (a) zeros from T to T + 0.5 s, no cut, no ProtectReport; Status shows the group disarmed, then armed after the first valid main slot. (b) No cut before T + 1 s. A cut at the first group slot at or after T + 1 s, with no missing sample after it, and a ProtectReport. (c) The DUT starts on side main and disarmed. It cuts at most 1 s after it first presents media, or earlier on the reference's ProtectSwitch.
Covers: [AB-30]; [AB-27].

**CT-AB-11 Switch command.** *Proposed.* Applies: pr. Network: N2.
Procedure: as CT-AB-08, with both senders valid. (a) Send ProtectSwitch with side backup. (b) Stage a transaction for the DUT with T 1 s ahead, Commit it, and while the DUT waits for T, send ProtectSwitch with side main. (c) Send ProtectSwitch for a group that has no RX half on the DUT.
Pass: the DUT replies Ack to each command, never `BUSY`. (a) and (b): the cut is at the first group slot whose deadline is after the command's arrival time (reference hardware stamp), with no missing sample. (c) Nothing changes.
Covers: [AB-31], [AB-28], [CTL-49].

**CT-AB-12 Split-mix alarm.** *Proposed.* Applies: pr. Network: N2.
Procedure: as CT-AB-08 (a), but the reference drops every ProtectReport and sends no ProtectSwitch. After 5 s it sends ProtectSwitch with side backup.
Pass: the DUT sends ProtectReport on the short retry schedule ([CTL-24]). From 1 s after the cut ([CONF-11] tolerance), Status shows side backup and the split-mix alarm. The alarm clears after the command. The DUT stays on the backup throughout.
Covers: [AB-33], [AB-34].

**CT-AB-13 Sender withhold.** *Proposed.* Applies: ps. Network: N2; N3 if ab.
Procedure: the reference is master. It sets a group whose main endpoint is the DUT's first test source and whose backup endpoint is on an emulated sender, and routes the main endpoint to an emulated receiver that declares key 12. It routes the DUT's second test source to itself as a normal route. It sets both test sources to `withhold`, with one window of 2 s. Then it sends ProtectSwitch for the group.
Pass: the protected flow has no packet, on either path, that holds a sample of a marked media time, and every other packet is there and passes the pattern check. The normal flow has every packet. The DUT replies Ack to the ProtectSwitch.
Covers: [AB-25], [AB-32].

**CT-AB-14 Stage checks for protected halves.** *Proposed.* Applies: all; parts (b) and (c) pr. Network: N1.
Procedure: the reference stages: (a) on a DUT without key 12, an RX half with `flow-rx` key 10; on a DUT without key 13, a TX half with `flow-tx` key 7; (b) on a pr DUT, a main and a backup RX half of one group that map the same sinks; (c) on a pr DUT, the same with different packet times; a sink in a main half and in no backup half; a sink in the halves of two groups; a protected DMX half.
Pass: (a) `CAPABILITY`. (b) StageAck with the full length. (c) `BAD_REFERENCE`, or `CAPABILITY` for the DMX half.
Covers: [AB-24]; [ROUTE-52] (protected checks).

### 3.4 Control (04)

**CT-CTL-01 Envelope and tag.** Applies: all. Network: N1.
Procedure: the reference sends each request type that the DUT supports.
Pass: each response has version 0, the system ID, the DUT's device ID as sender, the reference's ID in `to`, the epoch that 04 section 2.2 gives, the request ID of the request, a valid tag and deterministic CBOR. Each datagram is 1 400 bytes or less, with the system's control DSCP.
Covers: 04: envelope, tag, size, encoding.

**CT-CTL-02 Authentication.** Applies: all. Network: N1.
Procedure: send requests with: a bad tag; another system ID; a null system ID on a message that needs adoption; a valid master command whose `to` is the ID of another device; a valid master command with a null `to`; version 1. Then send a version 1 datagram with a response type (Error).
Pass: no change of state. No response to the first five. Error `UNSUPPORTED_VERSION` with a null system and no tag for the version 1 request. No response to the version 1 Error (CTL-08).
Covers: 04: authentication, pre-adoption messages, `to` field; README: Versions.

**CT-CTL-03 Unknown values.** Applies: all. Network: N1.
Procedure: send a request with an unknown message type, and a valid request with an extra unknown map key.
Pass: an error response to the first. The second is processed as if the key were absent.
Covers: README: Conventions; 04: errors.

**CT-CTL-04 Epoch and sender.** Applies: all. Network: N1.
Procedure: send commands (a) from the grandmaster with the current epoch; (b) with a lower epoch; (c) from a device that is not the grandmaster; (d) from a new grandmaster with a higher epoch, then restart the DUT and send (b) again.
Pass: (a) and (d) are accepted. (b) and (c) are rejected. After the restart the DUT still rejects the old epoch.
Covers: 04, 05: epoch rules; 05: persistence.

**CT-CTL-05 Idempotent retries.** Applies: all. Network: N1.
Procedure: send one state-changing request three times with the same request ID within 10 s.
Pass: the three responses are identical byte for byte. The DUT applies the change once.
Covers: 04: response cache.

**CT-CTL-06 Retry schedule.** Applies: mc. Network: N1.
Procedure: the DUT is master. An emulated device drops the first three copies of each request from the DUT. Then it answers one request with an Error whose code is not in 04 section 8.
Pass: the DUT sends the copies, byte for byte the same, at the transmission times of the request's deadline class (04 section 5.2). After the Error with the unknown code, the DUT sends no more copies of that request, and acts as on `INTERNAL`.
Covers: 04: retries; [CTL-48].

**CT-CTL-07 Status.** Applies: all. Network: N1.
Procedure: run CT-WIRE-04 and read the DUT's Status messages.
Pass: one Status per second; per RX flow, the received, late, lost, duplicate and minimum arrival margin fields match the run; clock state, offset and link state are present.
Covers: 04: Status message; 05: telemetry; [PROF-06].

**CT-CTL-08 Paged table read.** Applies: all. Network: N1.
Procedure: commit as many flows as the DUT declares, then read the committed table.
Pass: the pages join to give exactly the committed table, with flows in ascending flow ID order and active endpoints in ascending endpoint ID order. Each datagram is 1 400 bytes or less.
Covers: 04: paged reads; 05: rebuild reads; [ROUTE-73].

**CT-CTL-09 Stage chunks.** Applies: all. Network: N1.
Procedure: send Stage chunks with: an offset that skips ahead; data past the total length; a total length larger than the DUT can hold; a repeat of a chunk that the DUT acknowledged; a new Stage while the DUT waits for T of a committed transaction.
Pass: `BAD_CHUNK`; `BAD_CHUNK`; `TOO_LARGE` on the first chunk; the cached StageAck, byte for byte; `BUSY`. The committed table does not change.
Covers: 04: chunked write; 05: device states.

**CT-CTL-10 Queries and endpoint resolution.** Applies: mc. Network: N2.
Procedure: the DUT is master of emulated devices with routes. A client reads each Query kind, with and without a device filter, and changes a route while a chunked read is in progress. It resolves an active endpoint and an endpoint with no active host.
Pass: each value matches its CDDL rule and the DUT's state; filtered reads hold only the records of that device; the read in progress gets `SNAPSHOT_CHANGED`; ResolveReply for the active endpoint and `UNKNOWN_ENDPOINT` for the other. The preflight endpoint is not in Query endpoints.
Covers: 04: chunked read; 05: client requests and queries.

### 3.5 Authority and routing (05)

**CT-ROUTE-01 Staged commit.** Applies: all. Network: N1.
Procedure: stage a change to the loopback flows (add channels and move one), get StageAck, then Commit at media time *T*.
Pass: every DUT packet with timestamp *T* or later has the new generation and layout; every earlier packet has the old one. On receive, samples presented at *T* and later use the new map. CommitAck comes after *T*.
Covers: 05: staged commit, generation; 01: generation.

**CT-ROUTE-02 Stage validation.** Applies: all. Network: N1.
Procedure: stage, one at a time: more TX flows than declared; a packet time not declared; an unknown endpoint; a wrong generation; a declared latency of the [PROF-05] maximum (which the DUT must accept).
Pass: StageAck error for each invalid change, a later Commit of that transaction is refused, and the committed state does not change. StageAck ok for the latency.
Covers: 05: stage validation; [PROF-05].

**CT-ROUTE-03 Cancel and expiry.** Applies: all. Network: N1.
Procedure: (a) Stage, then Cancel, then Commit. (b) Stage, wait 6 s, then Commit. (c) Commit a transaction, restart the DUT, then send the same Stage datagrams again. (d) Stage, Commit with *T* 1 s ahead, then Cancel before *T*.
Pass: the Commit is refused in (a) and (b) and nothing changes. (c) the DUT replies `STALE_TXN`. (d) the DUT replies Ack to the Cancel and still applies the change at *T*.
Covers: 05: cancel, staged state expiry, transaction IDs.

**CT-ROUTE-04 Late commit.** Applies: all. Network: N1.
Procedure: send a Commit whose *T* is in the past.
Pass: the DUT applies the change at once and reports it late in CommitAck.
Covers: 05: late commit.

**CT-ROUTE-05 Persistence.** Applies: all. Network: N1.
Procedure: (a) commit a table, power-cycle the DUT, and send no commands. (b) Twenty times: send a Commit and cut the power at a random moment within 200 ms after *T*. (c) Restart the DUT between its final StageAck and the Commit.
Pass: (a) after lock, the loopback works again and a table read equals the table before. (b) after each restart, the table is the old or the new one, never a mix. (c) the DUT replies `UNKNOWN_TXN` to the Commit, registers with its old table version, and accepts the reconcile transaction; the loopback then runs with the new table.
Covers: 05: persistence and restore; [PROF-20].

**CT-ROUTE-06 Endpoint relocation.** Applies: all. Network: N2.
Procedure: an emulated device declares the same endpoint ID as the DUT test source. A transaction moves the active host to the emulated device, then back.
Pass: at each *T* the old host stops and the new host starts sending that endpoint. Product lanes from the old host fail with `endpoint-moved`.
Covers: 05: endpoint relocation; [PROD-06], [PROD-31], [PROD-35].

**CT-ROUTE-07 Clock roles and handover.** Applies: mc. Network: N1.
Procedure: a transaction names the DUT backup (priority1 2), then a second transaction hands the master role to the DUT.
Pass: the DUT's priority1 changes at each *T*. After the handover the DUT claims (established = 0), and after T_settle announces established = 1, priority1 1 and epoch = the highest epoch seen + 1. It reads every device's table, and the loopback has no gap.
Covers: 05: handover, clock roles, persistence; 02: priorities.

**CT-ROUTE-08 Master loss with a backup.** Applies: mc. Network: N2.
Procedure: the DUT is backup. Media runs between two emulated devices. The reference master goes silent.
Pass: the DUT sends Announce with established = 0 between 750 ms and 1 000 ms after the last Announce of the old master (T_announce_rx), then, 1 000 ms later (T_settle), Announce with established = 1 and a new epoch, and rebuilds the table. The media between the emulated devices has no gap.
Covers: 05: succession, rebuild; 02: holdover and BMCA.

**CT-ROUTE-09 Master loss with no backup.** Applies: mc. Network: N2.
Procedure: the DUT and emulated master-capable devices have different fallback priorities and classes. The master goes silent. Repeat with the DUT as the best and as not the best candidate.
Pass: the best candidate by class, then fallback priority, then device ID, becomes master. The audio gap is shorter than the README dropout bound.
Covers: 02: election; 05: succession; README: dropout bound.

**CT-ROUTE-10 Rebuild.** Applies: mc. Network: N2.
Procedure: emulated devices hold committed tables that include flow halves with no other side, and flow IDs up to a known highest value. One more emulated device, whose flows pair with flows of the others, registers 30 s after the others. The DUT becomes master.
Pass: the DUT reads every table, removes the orphan halves in one transaction, and gives new flows IDs above the highest that it read. It keeps the halves that refer to the late device, and that device keeps its flows.
Covers: 05: rebuild, pending halves, flow ID allocation.

**CT-ROUTE-11 Flow building.** Applies: mc. Network: N2.
Procedure: for each case in the flow-building vector set, emulate the devices and ask the DUT for the routes as a client.
Pass: the flow halves that the DUT stages on each emulated device equal the expected `tx_hex` and `rx_hex` of the vector.
Covers: 05: flow building, latency defaults; 08: multicast scope; [PROF-19].

**CT-ROUTE-12 Device loss.** Applies: mc. Network: N2.
Procedure: an emulated device stops sending Status.
Pass: the DUT marks the device lost 3 s after its last Status.
Covers: 05: liveness.

**CT-ROUTE-13 Split and rejoin.** Applies: mc. Network: N2, split into two halves.
Procedure: (a) split the network so the DUT is master in one half and an emulated master takes over the other half. Commit different changes in each half. Rejoin. (b) As (a), with the emulated master at a higher epoch than the DUT. (c) A device that accepted a master with an epoch above the DUT's joins the DUT's half, with no master-capable device in its own half.
Pass: (a) and (b): one master remains: the one with the higher epoch, or, with equal epochs, the BMCA winner with a new epoch. Each device keeps its own committed table. The master removes flow halves whose other side is gone. (c) the device registers with the DUT; within 5 s the DUT's epoch rises above the device's accepted epoch, and the device accepts the DUT.
Covers: README: rejoin rule; 05: rejoin, epoch.

**CT-ROUTE-14 Lost devices.** Applies: mc. Network: N2.
Procedure: (a) an endpoint is active on emulated host X and declared by emulated host Y, and its media runs to emulated receivers. X goes silent. After the DUT marks X lost, a client sends SetActive for Y. Later X returns with its old table. (b) An emulated device restarts between its final StageAck and the Commit.
Pass: (a) SetActive gets TxnReply, and Y sends from *T*. When X registers, the DUT reconciles it: within 5 s X's stale flows stop and the endpoint is standby on X. (b) the DUT reconciles the device within 10 s of its Register, and the routes of the transaction stay in place.
Covers: 05: lost devices, reconcile, endpoint relocation.

**CT-ROUTE-15 Latency and system config change.** Applies: all; part (c) mc. Network: N1.
Procedure: (a) a transaction raises the declared latency of the flow into the DUT by 24 samples, and a second one lowers it by 24. (b) a transaction changes the media DSCP. (c) the DUT is master: a client sends SetSystemConfig with a hardware-class latency of 5 samples, then with a multicast range of 224.0.0.0/24, then a valid config.
Pass: (a) at *T* the returned audio has 24 samples of zeros after the raise, and loses 24 samples after the lowering; the returned offset changes by exactly 24. (b) media packets with timestamp *T* or later carry the new DSCP. (c) `BAD_REFERENCE` twice, then one transaction that writes the config to every device.
Covers: 02: latency change; 05: system config; 08: system network settings.

**CT-ROUTE-16 Endpoint activation and withdrawal.** Applies: mc. Network: N2.
Procedure: an emulated device declares a new endpoint, and a second device declares the same endpoint. Routes run from it. Then the active host withdraws the endpoint, and another host lowers the channel count of a routed endpoint.
Pass: the DUT makes the device with the lower device ID active, in a transaction. On the withdrawal it removes the routes that no longer fit, and it does not move the endpoint to the other device by itself.
Covers: 05: endpoints and relocation.

**CT-ROUTE-17 Route policy.** Applies: mc. Network: N2.
Procedure: the DUT is master of emulated devices with routes from source endpoints S1 and S2 to sinks on devices D1 and D2, and no route policy. (a) A client adds a route; a client reads Query kind route-policy. (b) A client sends SetRoutePolicy with a rule that grants S1 to the sinks of D1 by device ID, and no rule for S2. (c) A client asks for a route from S1 to a sink of D2, then for a route from S1 to a sink of D1. (d) A client sends SetActive to move a routed sink of D1 to D2, which declares it. (e) A client sends SetRoutePolicy with a policy that is out of order, one with 257 rules, and the same policy again. (f) The DUT hands over the master role to an emulated device, which hands it back after its rebuild; then every device restarts. (g) A client sends SetRoutePolicy with null.
Pass: (a) TxnReply, and null. (b) one transaction writes `[7, route-policy]` to every device and removes the flows of every route that the policy refuses, at the same T. Query routes then lists only the routes from S1 to D1. (c) `DENIED`, then TxnReply. (d) `DENIED`, and nothing changes. (e) `MALFORMED`, `TOO_LARGE`, and TxnReply `{0: 0, 1: 0}`. (f) each device table holds the policy; after each rebuild, Query kind route-policy returns it unchanged and (c) gives the same results. (g) one transaction writes `[7, null]`; then routes from S2 are allowed again.
Covers: 05: route policy (section 8.6), SetRoutePolicy, rebuild, persistence; 04: `DENIED`.

**CT-ROUTE-18 Stage checks per essence.** Applies: all; part (b) dmx; part (c) video. Network: N1.
Procedure: stage, one at a time: (a) a TX half of an essence that the DUT does not list in capabilities key 8, and an RX half of such an essence. (b) A DMX half with flow period 12; a DMX half with 3 universes; a DMX RX half whose map names an audio sink channel; a DMX RX half with a declared latency of 192 samples at 96 kHz (2 ms, which the DUT must accept). (c) A video half with flow period 3; a video TX half with key 5 true; a video half with 2 streams; a video RX half with a declared latency of 9600 samples at 96 kHz (100 ms, which the DUT must accept).
Pass: `CAPABILITY` for (a), for the DMX flow period, and for the video flow period and key 5; `LIMIT` for 3 universes and for 2 streams; `BAD_REFERENCE` for the audio sink. After each error, a Commit of that transaction is refused and the committed state does not change. StageAck ok for the two latencies.
Covers: [ROUTE-52] (essence rows); [WIRE-15]; [AB-22] (device); [PROF-53], [PROF-54], [PROF-56]; [TIME-59] (buffer).

**CT-ROUTE-19 DMX and video commit alignment.** Applies: dmx; part (b) video. Network: N1.
Procedure: (a) with the DMX loopback, commit in turn: a new DMX flow from the DUT; a change of its universe list; its removal. Do each once with *T* on a tick start and once with *T* = a tick start + 24. Do the same with the DMX flow into the DUT. (b) The same with a video flow, with *T* on a frame start and with *T* between two frame starts.
Pass: (a) the DUT's first packet of a new flow or layout is the first tick at or after *T*; its last packet of the old layout or of the removed flow is the last tick before *T*. Ticks of the flow into the DUT before *T* use the old map, and ticks at or after *T* use the new one. (b) The same with the first frame *k* with t_f(*k*) ≥ *T*; every packet of one frame uses one layout.
Covers: [WIRE-23], [WIRE-25], [WIRE-36]; [TIME-04]; [ROUTE-53] (DMX and video).

**CT-ROUTE-20 Routes per essence.** Applies: mc. Network: N2.
Procedure: the DUT is master. Emulated hardware-class devices declare audio, DMX and video endpoints and list those essences. Video endpoints use formats F1 and F2, which differ only in one byte of key 5. A client asks, one at a time, for: (a) an audio source to a DMX sink; a DMX source to a video sink; an F1 stream to an F2 stream; (b) 5 universes from one DMX source to one receiver; F1 streams to two receivers whose video port equals the sender's, and to a third receiver with another video port; (c) then the active host of a routed DMX source endpoint restarts and declares it as audio; (d) SetActive of a DMX endpoint to a device that declares it but does not list dmx.
Pass: (a) `BAD_REFERENCE` for each, and nothing changes. (b) The DMX route gives 3 flows of 2, 2 and 1 universes, with flow period equal to the DMX tick, `flow-tx` key 6 and `flow-rx` key 9 equal to dmx, and declared latency equal to `system-config` key 1. The video routes give flows of one stream each, with flow period 0, essence video and declared latency equal to key 10: one multicast flow to the first two receivers on the sender's video port, and a unicast flow to the third on its video port. (c) The DUT removes the routes of that endpoint in one transaction. (d) `CAPABILITY`.
Covers: [ROUTE-34], [ROUTE-35], [ROUTE-36], [ROUTE-38], [ROUTE-40], [ROUTE-57], [ROUTE-58]; [WIRE-35] (multicast port).

**CT-ROUTE-21 Link admission.** Applies: mc. Network: N2.
Procedure: the DUT is master at 96 kHz. The reference computes each interface sum with the rates and copies of 05 §8.7 for the flows that the DUT plans. With emulated devices: (a) receiver R declares capabilities key 9 = [100]. A client routes two video streams with `video-format` key 4 = 45 000 to R (90.0 Mbit/s, exactly 90 %), then one DMX universe to R. (b) Sender S declares key 9 = [100]. A client routes one 45 000 kbit/s stream of S to a receiver in another subnet (a unicast copy), then to a second such receiver, then to a third. (c) An A/B device declares key 9 = [1000, 100]. A client routes 128 channels to it from another A/B device (an A/B audio flow). (d) R restarts and registers with key 9 = [10], so its committed load is over its limit. A client adds a route between two other devices, removes one video route to R, and then routes one DMX universe to R.
Pass: (a) the two video routes are accepted; the DMX route gets `LIMIT` with key 2 = R. (b) the first two routes are accepted; the third gets `LIMIT` with key 2 = S. (c) `LIMIT` with key 2 = the A/B device: path B is over its limit, path A is not. (d) R keeps its flows. The first two changes are accepted, because they do not raise R's sum; the DMX route gets `LIMIT` with key 2 = R. After each `LIMIT`, no device table changes.
Covers: [ROUTE-83], [ROUTE-46] (halves of every essence); [PROF-52]; [NET-05].

**CT-ROUTE-22 System config for DMX and video.** Applies: mc. Network: N2.
Procedure: the DUT is master at 96 kHz, with DMX and video flows between emulated devices. A client sends SetSystemConfig with, one at a time: key 8 equal to key 3; key 9 equal to key 3; key 10 = 0; key 10 = 9601. Then, in a system at 48 kHz, key 10 = 4801. Then these valid configs: key 8 equal to key 4; key 9 = 26 and key 10 = 9600; key 1 raised by 24.
Pass: `BAD_REFERENCE` for each invalid config, and nothing changes. The DUT writes each valid config to every device in one transaction. The config with key 9 = 26 is sent without key 9. After key 10 = 9600, every video RX half has declared latency 9600. After the key 1 change, every DMX RX half has the new key 1 value.
Covers: [ROUTE-67]; [ROUTE-40]; 08: system network settings (keys 8, 9 and 10); [PROF-56].

**CT-ROUTE-23 Protected groups as master.** *Proposed.* Applies: mc. Network: N2.
Procedure: the DUT is master. The reference emulates host-class senders S_m and S_b (not master-capable, key 13), receivers R1 and R2 (key 12) with different packet time lists that share 12, a receiver R3 without key 12, and a master-capable sender S_x with key 13. A client sends SetProtection with: (a) S_x as a sender; (b) a sender without key 13; (c) endpoints with different channel counts; (d) both endpoints on S_m; (e) a valid group of S_m and S_b. Then it routes the main endpoint to sinks on R1 and R2, and to a sink on R3. (f) A client adds a normal flow with packet time 6 from S_m, which changes its cycle size. (g) Restart the DUT, so that it rebuilds.
Pass: (a) to (d) are refused with the errors of [ROUTE-86] and change nothing. (e) One transaction writes the groups to every device. Main flows from S_m and backup flows from S_b reach R1 and R2 with one packet time and one declared latency, `flow-tx` key 7 and `flow-rx` key 10 with the arm count on the main halves. The route to R3 gets `CAPABILITY` with key 2 = R3. Query routes shows the main routes only; Query protection shows the group on side main. (f) The transaction raises the arm count and puts every main RX half. (g) After the rebuild, the groups, the routes, the flows and the arm count are the same.
Covers: [ROUTE-85] to [ROUTE-89]; [ROUTE-22], [ROUTE-26], [ROUTE-36], [ROUTE-42], [ROUTE-47] (protected amendments).

**CT-ROUTE-24 Switch command as master.** *Proposed.* Applies: mc. Network: N2.
Procedure: as CT-ROUTE-23 (e). (a) While a client transaction is in STAGING (an emulated device holds its StageAck), R1 sends ProtectReport. (b) Then R2 sends ProtectReport. (c) The reference drops the next ProtectSwitch to R2 and sends a Status from R2 with side main 3 s later. (d) A client sends ProtectSelect with side main. (e) 0.5 s after the ProtectSwitch of (d), R1 sends a Status with side backup.
Pass: (a) ProtectSwitch with side backup leaves for R1, R2, S_m and S_b within 100 ms after the report arrives, with no Stage or Commit for it, while the client transaction continues. Query protection shows side backup. (b) Ack, and ProtectSwitch to R2 only. (c) ProtectSwitch with side backup to R2. (d) ProtectSwitch with side main to the same four devices; Query protection shows side main. (e) No ProtectSwitch. No step changes a route, a flow or a table.
Covers: [ROUTE-90] to [ROUTE-93]; [ROUTE-03], [ROUTE-24], [ROUTE-48], [ROUTE-49] (protected amendments).

### 3.6 Discovery and adoption (06)

**CT-DISC-01 mDNS.** Applies: all. Network: N2.
Procedure: browse for the service before and after adoption.
Pass: the DUT advertises `_tunnel._udp` on its control port with the TXT keys of 06, and the adoption state changes after adoption.
Covers: 06: mDNS/DNS-SD.

**CT-DISC-02 Unadopted device.** Applies: all. Network: N1.
Procedure: release the DUT, then send discovery, tagged control commands, media and product datagrams.
Pass: the DUT answers discovery with a null system ID and no tag. It ignores tagged commands, media and product datagrams. It sends no media and no product datagrams.
Covers: 06: unadopted state; 04: pre-adoption messages; [PROD-05].

**CT-DISC-03 Adoption as a device.** Applies: all. Network: N1.
Procedure: the reference client and master adopt the DUT. Then restart the DUT.
Pass: AdoptAccept has a valid X25519 public key; the DUT accepts AdoptKey; the tag of AdoptDone verifies with the new system key. After the restart the DUT is adopted with the same rate and fallback priority.
Covers: 06: adoption exchange, key derivation; 05: persistence; [PROF-22].

**CT-DISC-04 Adoption failures.** Applies: all. Network: N1.
Procedure: run adoption with an AdoptKey that has a bad AEAD tag, and again with a wrong system ID in AdoptOffer.
Pass: the DUT stays unadopted and stores no key.
Covers: 06: adoption errors.

**CT-DISC-05 Adoption as master.** Applies: mc. Network: N2.
Procedure: the DUT is master. An emulated unadopted device appears. The reference client sends AdoptRequest.
Pass: AdoptOffer, key derivation and AdoptKey are correct (checked against the adoption vectors' method). The device is in the DUT's registry afterwards.
Covers: 06: adoption exchange (master side), registry.

**CT-DISC-06 Release.** Applies: all. Network: N1.
Procedure: release the DUT while flows and a product lane run.
Pass: flows stop; the lane fails with `released`; commands with the old key are ignored; mDNS shows the unadopted state.
Covers: 06: release; [PROD-05], [PROF-27].

**CT-DISC-07 System creation.** Applies: mc. Network: N1.
Procedure: run CreateSystem on the unadopted DUT twice (release in between), at 48 kHz and at 96 kHz.
Pass: each time the DUT becomes master at once (no listen period, established = 1 in its first Announce) with epoch 1, the chosen rate, and a new system ID and key. Its Announce TLV verifies.
Covers: 06: system creation; 05: epoch.

**CT-DISC-08 Registration.** Applies: all. Network: N1.
Procedure: adopt the DUT and read its registration at the master.
Pass: the capabilities and endpoint declarations match the DUT's claim and its profile (09). Capabilities key 8 lists audio and every essence that the claim names. Key 9 gives the nominal rate of each interface (absent only for 1000 Mbit/s). The addresses carry a video port (`device-addresses` key 5) if key 8 lists video, and it differs from the media port. Every endpoint that is not audio has `endpoint-decl` key 5. Every video endpoint has key 6 with one format per stream.
Covers: 06: registration; [DISC-30], [DISC-37] (device); [PROF-02], [PROF-17], [PROF-40], [PROF-52], [PROF-55], [PROF-57].

**CT-DISC-09 Master in another subnet.** Applies: all. Network: N4.
Procedure: configure the DUT with the master's address in the other subnet.
Pass: the DUT registers, and the loopback runs over unicast flows.
Covers: 06: configured master address; 08: routed subnets.

**CT-DISC-10 Register redirect and retry.** Applies: all. Network: N2.
Procedure: configure the DUT with the address of a reference device that is not master. The reference master drops the first three Register requests that reach it.
Pass: the DUT sends Register to the address in `NOT_MASTER` key 3 next. After each Register fails it sends a new one 1 s later, until it gets Ack.
Covers: 06: master address, registration.

**CT-DISC-11 Release as master.** Applies: mc. Network: N2.
Procedure: the DUT is master. A client releases: (a) an online emulated device with flows; (b) an online device that drops Release; (c) a lost device.
Pass: in each case one transaction removes the device's flows on the other devices before Release is sent, and the device is gone from the registry. The client gets Ack in (a) and (c), and `TIMEOUT` with key 2 = the device in (b).
Covers: 06: release (master side).

**CT-DISC-12 Essence registration.** Applies: mc. Network: N2.
Procedure: the DUT is master. Emulated devices register with: capabilities key 8 without audio; key 8 with video and no video port. Then emulated devices that register with valid capabilities declare: a video endpoint without key 6; a video endpoint whose key 6 is shorter than its channel count; an audio endpoint with key 6; a DMX endpoint on a device whose key 8 is [audio]; a video endpoint with added latency (key 7) of 40 000 µs. A client reads Query endpoints and asks for routes to each endpoint.
Pass: `CAPABILITY` to the two Registers. The two bad video endpoints are not in Query endpoints, and routes to them get `UNKNOWN_ENDPOINT`. The audio endpoint is in Query endpoints and routes as audio. The DMX endpoint is in Query endpoints, and a route to it gets `CAPABILITY` with key 2 = its host. Query endpoints shows key 7 = 40 000 unchanged, and the declared latency of the video flow is key 10.
Covers: [DISC-33], [DISC-37]; [ROUTE-35] (capability), [ROUTE-84].

### 3.7 Product channel (07)

The DUT sends product messages through the echo handler (namespace 1).

**CT-PROD-01 Echo and datagram format.** Applies: all. Network: N1.
Procedure: send one message to the DUT test sink endpoint in namespace 1 on lane number 5, and one on lane number 32 773.
Pass: the DUT echoes the first message with the same bytes on lane number 32 773 (5 + 32 768). It sends nothing for the second (an echo reply, [PROD-45]). Every DUT product datagram comes from the product port, has the system's control and product DSCP, is 1 400 bytes or less, has a valid tag, and matches cddl/product.cddl with deterministic encoding.
Covers: [PROD-01], [PROD-02], [PROD-03], [PROD-04], [PROD-08], [PROD-09], [PROD-13], [PROD-14], [PROD-44], [PROD-45].

**CT-PROD-02 Fragmentation.** Applies: all. Network: N1.
Procedure: send messages of 0, 1, 1 023, 1 024, 1 025, 65 535 and 65 536 bytes.
Pass: every echo is intact. The DUT's fragments follow section 5.4 of 07.
Covers: [PROD-17], [PROD-19].

**CT-PROD-03 Loss, reorder and duplicates.** Applies: all. Network: N1.
Procedure: send 1 000 messages of random lengths on one lane. Drop 10 % of the reference's data datagrams, reorder them, and send some twice.
Pass: the DUT echoes each message once, in order. Its acks follow section 5.2 of 07. Only the first echo has the session start flag (checked through the reference's own receiver).
Covers: [PROD-33], [PROD-36], [PROD-38], [PROD-39].

**CT-PROD-04 Retransmission and give-up.** Applies: all. Network: N1.
Procedure: send one message. Do not acknowledge the echo.
Pass: the DUT retransmits at the timeouts of 07 section 7.4, requests an endpoint lookup at the 2nd timeout, and stops at the 7th, 3 150 ms after it first sent. The next echo uses a new session ID.
Covers: [PROD-26], [PROD-27], [PROD-42], [PROD-30], [PROD-23], [PROD-32].

**CT-PROD-05 Window and partial acks.** Applies: all. Network: N1.
Procedure: send 20 messages quickly. Acknowledge the echoes late, with partial bit maps, and hold back `next` while all fragments are acked.
Pass: the DUT never has more than 8 messages or 65 536 bytes in flight. It does not retransmit acked fragments. It sends a probe when every fragment is acked.
Covers: [PROD-19], [PROD-24], [PROD-27], [PROD-22].

**CT-PROD-06 Session change and base.** Applies: all. Network: N1.
Procedure: change the session ID in the middle of a lane, then send one datagram of the old session, and send a base above the DUT's `next`.
Pass: the DUT replaces the lane state, delivers from the base, and its next echo carries the session start flag. It drops the datagram of the old session with no change to the lane.
Covers: [PROD-33].

**CT-PROD-07 Receive errors.** Applies: all. Network: N1.
Procedure: send: a bad tag; another system ID; version 1; an unknown message type; a destination endpoint that the DUT does not host; namespace 32 768; a wrong fragment size; a fragment index above the count; a length of 65 537; an ack and an error with no lane.
Pass: no response to the first three or the last two. Error `malformed` for the unknown type and the bad fragments. Error `not-here` and `no-handler` for the endpoint and namespace.
Covers: [PROD-10], [PROD-11], [PROD-12], [PROD-15], [PROD-18], [PROD-25].

**CT-PROD-08 Sender errors.** Applies: all. Network: N1.
Procedure: answer the DUT's echo data with `no-handler`, `malformed`, error code 99 and `no-resources`.
Pass: the DUT ends the lane for the first three: its next echo uses a new session. It keeps retransmitting after `no-resources`.
Covers: [PROD-28], [PROD-16], [PROD-30].

**CT-PROD-09 Resolution and relocation.** Applies: all. Network: N2.
Procedure: the reference endpoint that receives the echoes is on emulated device X. (a) Move it to emulated device Y; X answers `not-here`. (b) Move it back to X; Y goes silent.
Pass: (a) the DUT requests one lookup and sends to Y at once. (b) the DUT finds X at the 2nd timeout and continues. The reference drops no acks in this test, so in both cases every echo arrives once.
Covers: [PROD-40], [PROD-41], [PROD-42], [PROD-29], [PROD-28].

**CT-PROD-10 Receive lanes.** Applies: all. Network: N1.
Procedure: open lanes to the DUT, each with a 65 536-byte message in flight, up to the profile's lane count, then 4 more.
Pass: the DUT accepts at least the profile's lane count (at least 4) at once. It answers the rest with `no-resources` or accepts them.
Covers: [PROD-20].

### 3.8 Network (08)

**CT-NET-01 DSCP marks.** Applies: all. Network: N2.
Procedure: capture every kind of traffic from the DUT. On Windows, install with the product installer first.
Pass: each kind of traffic carries the system's DSCP for it (08 section 3, and `system-config` in cddl/control.cddl; defaults PTP 46, media 34, DMX 26, video 26, control and product 0). Repeat with non-default system values, one of them with the DMX and video DSCP equal to the media DSCP.
Covers: 08: QoS marks; README: Constants; [WIRE-04], [WIRE-34]; [PROF-33].

**CT-NET-02 No IP fragmentation.** Applies: all. Network: N1.
Procedure: make the DUT send its largest datagrams: media at the frame rule limit for each packet time, DMX packets with 2 universes, video at the peak rate of each declared format, large control responses and 1 024-byte product fragments.
Pass: no IP fragments. Every frame fits a 1 500-byte MTU.
Covers: 01: frame rule; 04: datagram size; 08: MTU; [PROD-03].

**CT-NET-03 Multicast join and leave.** Applies: all. Network: N2.
Procedure: (a) commit a multicast flow to the DUT, then remove it. (b) Stage a multicast flow to the DUT, then Cancel it.
Pass: (a) the DUT sends an IGMP membership report after its final StageAck and before *T*, and leaves the group after *T* + *L* of the removal transaction. (b) the DUT joins after the final StageAck and leaves at once after the Cancel. The DUT answers in the IGMP version of the querier. A DUT that lists dmx or video repeats (a) with a DMX flow and with a video flow.
Covers: 01: multicast join and leave; 08: IGMP; 05: multicast groups.

**CT-NET-04 Routed subnets.** Applies: mc. Network: N4.
Procedure: the DUT is master. Emulated receivers in both subnets ask for the same source.
Pass: the DUT uses multicast only inside one subnet and unicast flows across the router.
Covers: 08: routed subnets; 05: flow building.

**CT-NET-05 Preflight.** Applies: mc. Network: N2.
Procedure: a client sends RunPreflight and reads Query kind preflight, with each fault that 08 lists (for example no IGMP querier, or DSCP marks removed by the switch). It sends a second RunPreflight while a run is in progress.
Pass: Ack to the first RunPreflight and `BUSY` to the second. The preflight result reports each fault in its check. PF-2 and PF-4 results are present also when no run is in progress. No committed flow other than the test flow changes, and no sink gets audio from the test flow.
Covers: 08: preflight; 05: preflight endpoint, RunPreflight.

**CT-NET-06 Shared media queue warning.** Applies: mc. Network: N2.
Procedure: the DUT is master. A client runs RunPreflight with the default DSCP values, then with `system-config` key 8 equal to key 4, then with key 9 equal to key 4.
Pass: with the defaults, PF-6 has no warning about DMX or video. In each other run, PF-6 reports a warning that names the shared key and says that the hardware-class audio target is not covered. The DSCP of the test flow does not change the result.
Covers: 08: PF-6, DMX and video queues (section 4.1).

**CT-NET-07 Audio first at the sender.** Applies: hw and dmx, or hw and video. Network: N1.
Procedure: the DUT sends the full channel count at packet time 3 and its full DMX universe count (or one video stream at the peak rate of a declared format) on one interface. The reference records every frame from the DUT with a hardware receive timestamp for 60 s.
Pass: at each audio packet boundary, between the first and the last audio frame of that boundary, at most one DMX or video frame arrives: the one already in transmission when the boundary came.
Covers: [NET-27] (hardware class).

### 3.9 Device profiles (09)

**CT-PROF-01 Full load.** Applies: all. Network: N1.
Procedure: route the DUT's full channel count in both directions, using the declared maximum TX and RX flows, at each declared packet time. Run 10 minutes each. The full channel count is that of the DUT's profile: 256 source and 256 sink channels for the host library and the sound cards (09 sections 5.3 to 5.5), 128 and 128 for Qubit 2 (09 section 5.1). A DUT that lists dmx also runs the DMX loopback with its full DMX universe count at the same time.
Pass: the pattern check passes. No late and no lost packets. The DMX pattern check passes, with no late and no lost ticks.
Covers: [PROF-18], [PROF-03], [PROF-04], [PROF-11], [PROF-38]; [PROF-53].

**CT-PROF-02 Declared latency range.** Applies: all. Network: N1.
Procedure: run the loopback with the declared latency into the DUT at the smallest value with no late packets, and at the [PROF-05] maximum for the flow class.
Pass: the returned timestamp offset equals the sum of both declared latencies exactly. No late packets.
Covers: [PROF-05], [PROF-11], [PROF-10], [PROF-38].

**CT-PROF-03 System key handling.** Applies: all. Network: N1.
Procedure: adopt the DUT. Search every control response, product datagram, log, diagnostic dump and telemetry message for the system key. Release the DUT and inspect its storage with the vendor's tool.
Pass: the key appears nowhere. After release it is gone from storage.
Covers: [PROF-25], [PROF-26], [PROF-27].

**CT-PROF-04 Corrupt storage.** Applies: all. Network: N1.
Procedure: corrupt the stored flow table, restart; then corrupt the stored system membership, restart.
Pass: the DUT starts with an empty table in the first case and unadopted in the second.
Covers: [PROF-24].

**CT-PROF-05 Host OS setup.** Applies: host. Network: N1.
Procedure: install and run the host library as a normal user with the method of 09 section 4.2. Start a second instance on the same address. Inspect the network thread with OS tools.
Pass: the device runs without root or administrator rights. The second instance stops with an error that names the port. The network thread has real-time priority. On macOS, the Local Network prompt or exemption works.
Covers: [PROF-13], [PROF-29], [PROF-30], [PROF-31], [PROF-32], [PROF-35].

**CT-PROF-06 macOS sound card.** Applies: sc. Network: N1.
Procedure: run the sound card with the loopback route of section 3 for 10 minutes. With a Core Audio test tool, read the device's nominal rates, latency and safety offset, and log its zero timestamps.
Pass: the device offers only the system rate. Each zero timestamp maps device sample time to host time on the Tunnel media timeline with a fixed origin, within 100 µs. The reported input latency equals the declared latency of the receive flows. A DAW records 256 channels with no glitch and no late packets.
Covers: [PROF-42], [PROF-43], [PROF-45], [PROF-46].

**CT-PROF-07 Linux sound card.** Applies: lc. Network: N1.
Procedure: give the card's endpoints 256 channels. Route the reference peer's source to the card's sink endpoint and the card's source endpoint to a reference peer sink that loops back to the card. Play a known signal into the playback node and record the capture node for at least 2 seconds. Read the nodes' rates and the card's counters.
Pass: the recording holds the whole signal, bit-exact and in order. The nodes offer only the system rate. The card drives its graph, reports its playback offset, and counts no capture frame that was not in its ring. The workspace test `tunnel-cli/tests/sound_card.rs` runs this test with a second host device as the peer. It runs up to 128 channels until the 256-channel phase of the plan (Phase 2) raises its limit.
Covers: [PROF-47], [PROF-48], [PROF-49], [PROF-51].

### 3.10 Test vectors

**CT-VEC-01 Vectors.** Applies: all.
Procedure: run every vector set that covers a function the implementation has (vectors/README.md). An RTL implementation runs the media header, payload packing, media time and A/B merge sets in simulation. The pending sets of vectors/README.md section 4 apply from the phase in which the generator makes them.
Pass: every vector gives the expected output.
Covers: all encodings in 01 to 07; [PROD-47]; [CONF-03].

## 4. Traceability

**[CONF-12]** Every requirement ID in 01 to 09 MUST map to at least one of: a test in section 3, a measurement in section 6, a vector set, or the review list below. When 01 to 08 are final, the topic references in section 3 MUST be replaced by requirement IDs.

Requirements checked by design or code review, not by a test:

| Requirement | Reason |
| --- | --- |
| [PROF-34], [PROF-36], [PROF-37], [PROF-44], [PROF-50] | Internal behaviour of the host library and the sound cards. |
| [PROF-07] | A SHOULD on timestamp resolution; part of the hardware design review. |
| [PROF-28] | A rule for clients, not devices. |
| [PROD-21], [PROD-34], [PROD-37] | Local API, idle and backpressure behaviour. The product-channel trace vectors check them. |
| [PROF-23] | A SHOULD with no protocol effect. |
| [PROF-21] | Internal storage behaviour. |
| [PROD-07], [PROD-46] | Internal behaviour. |
| [PROD-43], [PROD-48] | Rules for products, not devices. |
| [TIME-52] | The last epoch. A system does not reach it in normal use. The unit tests of the clock state machine check it. |
| [NET-26] | A SHOULD on a system setting. The master accepts any range that [ROUTE-67] allows. |
| [NET-27] (host class) | A SHOULD on the order inside a host cycle; part of the host library design review. |
| [ROUTE-84] (clients) | A rule for clients: lip sync outside Tunnel. CT-DISC-12 checks the master's part. |
| [PROF-58], [PROF-59] (proposed) | Declaration rules. The pr and ps tests check the behaviour. [PROF-59] adds a real-time rule for the app API: part of the host library design review. |
| [AB-32] app hand-off (proposed) | Local API. CT-AB-13 checks the Ack. |

## 5. Test vectors

The test vectors are JSON files that Tunnel core generates. [vectors/README.md](vectors/README.md) defines the format and the sets.

**[CONF-13]** Tunnel core MUST generate every vector set and MUST check them in its own tests. The vector files in the repository MUST equal what the generator makes.

## 6. Timing measurement method

### 6.1 General

The suite in section 3 does not measure timing. Each product measures it by hand with this method, at least once per release.

**[CONF-14]** Unless a measurement says otherwise, measure at 96 kHz, with the product's full channel count in both directions (256 for the host library and the sound cards, 128 for Qubit 2, as CT-PROF-01), the default packet time and the default declared latency of its class. A product that supports 48 kHz SHOULD also be measured at 48 kHz.

### 6.2 Hardware class

Equipment:

| Item | Requirement |
| --- | --- |
| Oscilloscope or time interval counter | 2 channels or more, 200 MHz or more, 1 GS/s or more, with statistics (minimum, mean, maximum) over 1 000 acquisitions or more. |
| Devices | Two hardware-class devices: a sender S and a receiver R. One of them is the DUT; the other is the DUT or a product that already passed this method. |
| Switches | Three managed switches set up as 08-network.md requires. Record model and firmware. |
| Background traffic | Two hosts that send best-effort UDP traffic (DSCP 0) at 90 % of line rate or more through every egress port that the audio uses. |
| Cables | Category 6 or better, 10 m or shorter. Record each length. |
| Probes | The PPS, TX marker and RX marker outputs ([CONF-09]). Use equal probes and leads on both channels. |

**TM-HW-01 Handoff-to-handoff latency.**

1. Build each topology: direct cable, 1 switch, 3 switches.
2. Create a system at 96 kHz. Record which device is master.
3. Set the test source of S to `impulse`. Route all of its channels to the test sink of R as a hardware-class flow with packet time 3 and the default declared latency.
4. Route the full channel count from R to S as well. Start the background traffic.
5. Wait until both devices are locked, then 60 s more.
6. Measure Δ = (RX marker edge of R) − (TX marker edge of S) for 1 000 markers or more. Subtract the stated output delays.
7. Read the telemetry of R for the same time: late, lost and minimum arrival margin.
8. Repeat steps 3 to 7 with packet time 6.

Pass: the maximum Δ is below 250 µs in every topology ([PROF-41] for Qubit 2). |Δ − *L* / rate| is 2 µs or less for every marker ([PROF-09], [PROF-10], [PROF-11]). Late and lost are 0.

**TM-HW-02 Arrival margin.**

1. During TM-HW-01, record the minimum arrival margin *M* that R reports in each telemetry interval.
2. Margin sweep: lower the declared latency by 1 sample per step, with a transaction per step. Run 60 s per step. Stop at the first step with a late packet. *L*min is the smallest declared latency with no late packet.

Pass: *L*min = *L* − ⌊(min(*M*) − *D*) × rate⌋, within ±1 sample, where *D* is the fixed internal time that R's profile states ([PROF-12]). This checks that the margin telemetry is true.

**TM-HW-03 PTP offset.**

1. Connect the PPS output of the master and the PPS output of the DUT (a follower) to the instrument.
2. After lock and 60 s more, measure the edge difference for 600 s or more. Subtract the stated output delays.
3. Do this on the direct cable, through 3 E2E transparent-clock switches, and through 3 switches without transparent clocks, each with background traffic.
4. Record the offset that the DUT reports in Status for the same time.

Pass: the maximum |offset| is 0.5 µs or less on the direct cable and through transparent clocks, and 5 µs or less without transparent clocks ([PROF-08]). The PPS edges are sample clock edges, so this also checks [PROF-09].

### 6.3 Host class

Equipment:

| Item | Requirement |
| --- | --- |
| Reference peer | As [CONF-05]. It is master, and it sends and receives the audio. It timestamps media in hardware. |
| Network | N1, or N2 with one switch. |
| DUT host | Record make, model, CPU, memory, OS and build, NIC and driver, and power settings. |
| Load on the DUT host | A load generator that keeps half of the CPU cores busy, and best-effort network traffic to the DUT host at 50 % of line rate or more. |

**TM-HOST-01 One-way latency.**

1. Create a system at 96 kHz with the reference peer as master.
2. Route the full channel count from the reference to the DUT test sink, and from the DUT test source (`loopback`) back to the reference. Both flows are host class with packet time 12 and the default declared latency: *L*in into the DUT and *L*out back.
3. Run for 1 hour. For the macOS sound card T3 check, run for 8 hours.
4. At the reference, check that every returned sample has timestamp offset *L*in exactly (the pattern check). Record late and lost at the DUT (Status) and at the reference.
5. For each DUT packet, compute the send lateness e = (hardware arrival time at the reference) − (*t* + *N* − *B*) / rate, where *t* is its timestamp, *N* its packet time and *B* the DUT's cycle size (as CT-TIME-06). Record the minimum, median, 99.9th percentile and maximum.
6. Record the largest cycle lateness from the DUT diagnostics ([PROF-39]).
7. Optional: lower *L*in by 12 samples per step, 10 minutes per step, until a late packet occurs. Record the smallest *L*in with no late packet.

Result: the one-way latency into the app is *L*in. The one-way latency out of the app is *L*out. Each value is valid only if its direction had no late and no lost packets for the whole run.

Pass: *L*in and *L*out are below 2 ms, both directions have no late and no lost packets, and the returned offset is exact.

**TM-HOST-02 Arrival margin.**

1. During TM-HOST-01, record the minimum arrival margin that the DUT reports in each telemetry interval.
2. At the reference, compute the margin of each DUT packet against the reference's own deadline.

Report the minimum, 1st percentile and median of both. There is no pass value. The margins show how much the declared latency could shrink.

**TM-HOST-03 PTP offset.**

1. During TM-HOST-01, record the offset that the DUT reports in Status.
2. For each 10 s window, take the minimum send lateness e from TM-HOST-01 step 5. A negative value means that the DUT clock is ahead of the master by at least that amount.

Pass: the reported |offset| is 100 µs or less, and every window minimum of e is −100 µs or more ([PROF-14]).

### 6.4 DMX gateways

This method applies to a product that outputs sink universes as DMX512 (a gateway, 02 TIME-62). Its timing report also contains TM-DMX-01.

Equipment:

| Item | Requirement |
| --- | --- |
| Oscilloscope or time interval counter | As section 6.2. |
| Gateways | Two gateways G1 and G2 of the same latency class. One is the DUT; the other is the DUT or a product that already passed this method. The documentation of each states the fixed delay from the presentation time to the start of the BREAK at its DMX512 connector, with an uncertainty of 1 µs or less. |
| Probes | A differential probe on the data pair of each DMX512 output. For a hardware-class gateway, also its PPS output ([CONF-09]). |
| Network | N2. The reference peer is master and sends the DMX flow. |

**TM-DMX-01 BREAK alignment.**

1. Create a system at 96 kHz.
2. Route one reference DMX source universe with the DMX test pattern (section 2.4) to one DMX512 output of G1 and one of G2, in one multicast DMX flow.
3. Wait until both gateways are locked, then 60 s more.
4. For 1 000 output packets or more, pair the output packets of G1 and G2 by the tick index in slots 2 and 3, and measure Δ = (BREAK start of G2) − (BREAK start of G1). Subtract the stated delays.
5. For a hardware-class gateway, also measure for each output packet of tick *t*: ε = (BREAK start) − (PPS edge of media time *m*) − (*t* + *L* − *m*) / rate, where *m* is the largest multiple of the rate at or below *t* + *L*. Subtract the stated delays.
6. Read the late and lost counts of both gateways.
7. Repeat steps 1 to 6 at 48 kHz.

Pass: each gateway starts exactly one output packet per tick, with the data of the tick whose presentation time starts it. |Δ| is at most 2 × the offset bound of the gateways' class (02 TIME-32) + 4 µs (one DMX512 bit time). For a hardware-class gateway, |ε| is 4 µs or less. Late and lost are 0 ([TIME-62], [PROF-54]).

### 6.5 Report

**[CONF-15]** A timing report MUST be a Markdown file in the product's repository, kept with the raw data (instrument exports and capture files). It MUST contain:

| Field | Content |
| --- | --- |
| Product | Name, version, class and profile. |
| Versions | Tunnel core version and specification version. |
| When and who | Date and operator. |
| Equipment | Models, serial numbers and calibration dates. |
| Topology | Switch models, firmware and settings; cable lengths. |
| Audio | Rate, packet time, channel count, flows and declared latencies. |
| Load | Audio load and background traffic or CPU load. |
| Duration | Of each run. |
| Results | For each measurement (TM-HW-01 to 03 or TM-HOST-01 to 03, and TM-DMX-01 for a gateway): the statistics that the procedure asks for, late and lost counts, *L*min where measured. |
| Verdict | Pass or fail for each pass criterion. |
| Deviations | Every step that differed from this method, and why. |
