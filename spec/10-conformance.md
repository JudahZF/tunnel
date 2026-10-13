# 10 Conformance

Status: **draft 0.1**, 2 October 2026.

This document defines how an implementation shows that it conforms to Tunnel v0. Conformance is functional: packet formats, control behaviour and audio integrity. A test suite checks these automatically. Timing is not part of the automatic suite. Each product measures its timing by hand with the method in section 6.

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

**[CONF-09]** A hardware-class DUT MUST have three digital test outputs. Each output pulse MUST be at least 1 µs wide. The delay from the event to the rising edge MUST be fixed, and the DUT documentation MUST state it with an uncertainty of 10 ns or less.

| Output | Rising edge at |
| --- | --- |
| PPS | The sample clock edge for each media time *m* where *m* mod rate = 0. |
| TX marker | The TX handoff of a marker sample (0x7FFFFF) on channel 0 of the test source endpoint. |
| RX marker | The RX handoff of a marker sample (0x7FFFFF) on channel 0 of the test sink endpoint. |

A DUT also needs, outside the protocol: a way to power-cycle or restart it, the local CreateSystem command (06-discovery-and-adoption.md), and a way to corrupt its stored state for CT-PROF-04.

### 2.4 Test pattern and audio integrity

The test pattern value for source channel index *c* at media time *t* is the 24-bit word:

*v*(*c*, *t*) = (*c* mod 256) × 65 536 + (*t* mod 65 536)

The high byte names the channel. The low 16 bits name the time. So a check finds swapped channels, sample offsets and byte order errors.

**[CONF-10]** "The pattern check passes" means that every sample that the reference peer receives equals the value that the test expects. The only exceptions are samples that the test makes missing on purpose. A missing sample MUST be zero. Samples within 1 ms of a gap MAY differ from the expected value, because a receiver may fade.

### 2.5 Timer tolerance

**[CONF-11]** Unless a test says otherwise, a measured time conforms when it is within ±10 ms or ±10 % of the specified value, whichever is larger. The reference peer measures times with its hardware timestamps.

## 3. Test catalogue

Each test gives: what it applies to, the network, the procedure, the pass criteria and the requirements it covers. In "Covers", a reference such as "05: staged commit" means every requirement in 05-authority-and-routing.md on that topic. Section 4 keeps the mapping complete ([CONF-12]).

Unless a test says otherwise, the DUT is adopted into a system at 96 kHz, the reference peer is master, test mode is on, and a loopback route runs: reference source channels 0 to 7, through the DUT test sink and test source, back to the reference. The flows use the default packet time and declared latency of their class.

### 3.1 Wire format (01)

**CT-WIRE-01 Media header.** Applies: all. Network: N1.
Procedure: capture the DUT's media packets for 10 s.
Pass: version 0; type 0; path flag 0; reserved flag bits 0; generation and flow ID equal the committed values; timestamps increase by exactly the packet time with no gaps; UDP destination port equals the flow destination; payload length is channels × packet time × 3; no IP fragments; Don't Fragment set; IPv4 TTL 1 for multicast and 64 for unicast; UDP checksum correct, or 0 only from a hardware-class DUT.
Covers: 01: transport, media header, payload length, ports.

**CT-WIRE-02 Payload packing and channel order.** Applies: all. Network: N1.
Procedure: for each packet time that the DUT declares, run the loopback with 1 channel, 2 channels and the frame rule limit. Route reference channels to the DUT in reverse order and with gaps in the channel indices.
Pass: the pattern check passes. Every captured payload is 24-bit, big-endian and sample-major, in the flow's channel order.
Covers: 01: sample format, payload layout, frame rule; 05: flow channel order; [PROF-03], [PROF-04].

**CT-WIRE-03 Receive validation.** Applies: all. Network: N1.
Procedure: in the flow to the DUT, the reference replaces single packets with: version 1; type 1; the old generation; an unknown flow ID; a payload one byte short; a wrong non-zero UDP checksum; two IPv4 fragments; a copy sent 2 × N samples before its timestamp (early).
Pass: the DUT drops each such packet. The returned audio is zero for exactly those packets. Other audio is intact.
Covers: 01: receive checks, generation, fragments, checksum; 02: early packets; README: Versions.

**CT-WIRE-04 Late, lost and repeated packets.** Applies: all. Network: N1.
Procedure: the reference drops 100 packets, delays 100 packets past their deadline, and sends 100 packets twice, at known timestamps.
Pass: the returned audio is zero for exactly the dropped and late packets. The DUT's late, lost and duplicate counts match the injected counts. Repeated packets do not change the audio.
Covers: 01: drop rules, counters; 02: late and lost packets, concealment; 03: duplicates on a single-path flow; 05: telemetry; [PROF-06], [PROF-15].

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
Pass: the capabilities and endpoint declarations match the DUT's claim and its profile (09).
Covers: 06: registration; [PROF-02], [PROF-17], [PROF-40].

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
Pass: each kind of traffic carries the system's DSCP for it (08 section 3, and `system-config` in cddl/control.cddl; defaults PTP 46, media 34, control and product 0). Repeat with non-default system values.
Covers: 08: QoS marks; README: Constants; [PROF-33].

**CT-NET-02 No IP fragmentation.** Applies: all. Network: N1.
Procedure: make the DUT send its largest datagrams: media at the frame rule limit for each packet time, large control responses and 1 024-byte product fragments.
Pass: no IP fragments. Every frame fits a 1 500-byte MTU.
Covers: 01: frame rule; 04: datagram size; 08: MTU; [PROD-03].

**CT-NET-03 Multicast join and leave.** Applies: all. Network: N2.
Procedure: (a) commit a multicast flow to the DUT, then remove it. (b) Stage a multicast flow to the DUT, then Cancel it.
Pass: (a) the DUT sends an IGMP membership report after its final StageAck and before *T*, and leaves the group after *T* + *L* of the removal transaction. (b) the DUT joins after the final StageAck and leaves at once after the Cancel. The DUT answers in the IGMP version of the querier.
Covers: 01: multicast join and leave; 08: IGMP; 05: multicast groups.

**CT-NET-04 Routed subnets.** Applies: mc. Network: N4.
Procedure: the DUT is master. Emulated receivers in both subnets ask for the same source.
Pass: the DUT uses multicast only inside one subnet and unicast flows across the router.
Covers: 08: routed subnets; 05: flow building.

**CT-NET-05 Preflight.** Applies: mc. Network: N2.
Procedure: a client sends RunPreflight and reads Query kind preflight, with each fault that 08 lists (for example no IGMP querier, or DSCP marks removed by the switch). It sends a second RunPreflight while a run is in progress.
Pass: Ack to the first RunPreflight and `BUSY` to the second. The preflight result reports each fault in its check. PF-2 and PF-4 results are present also when no run is in progress. No committed flow other than the test flow changes, and no sink gets audio from the test flow.
Covers: 08: preflight; 05: preflight endpoint, RunPreflight.

### 3.9 Device profiles (09)

**CT-PROF-01 Full load.** Applies: all. Network: N1.
Procedure: route the DUT's full channel count in both directions, using the declared maximum TX and RX flows, at each declared packet time. Run 10 minutes each.
Pass: the pattern check passes. No late and no lost packets.
Covers: [PROF-18], [PROF-03], [PROF-04], [PROF-11], [PROF-38].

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
Pass: the device offers only the system rate. Each zero timestamp maps device sample time to host time on the Tunnel media timeline with a fixed origin, within 100 µs. The reported input latency equals the declared latency of the receive flows. A DAW records 128 channels with no glitch and no late packets.
Covers: [PROF-42], [PROF-43], [PROF-45], [PROF-46].

**CT-PROF-07 Linux sound card.** Applies: lc. Network: N1.
Procedure: route the reference peer's source to the card's sink endpoint and the card's source endpoint to a reference peer sink that loops back to the card. Play a known signal into the playback node and record the capture node for at least 2 seconds. Read the nodes' rates and the card's counters.
Pass: the recording holds the whole signal, bit-exact and in order. The nodes offer only the system rate. The card drives its graph, reports its playback offset, and counts no capture frame that was not in its ring. The workspace test `tunnel-cli/tests/sound_card.rs` runs this test with a second host device as the peer.
Covers: [PROF-47], [PROF-48], [PROF-49], [PROF-51].

### 3.10 Test vectors

**CT-VEC-01 Vectors.** Applies: all.
Procedure: run every vector set that covers a function the implementation has (vectors/README.md). An RTL implementation runs the media header, payload packing, media time and A/B merge sets in simulation.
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

## 5. Test vectors

The test vectors are JSON files that Tunnel core generates. [vectors/README.md](vectors/README.md) defines the format and the sets.

**[CONF-13]** Tunnel core MUST generate every vector set and MUST check them in its own tests. The vector files in the repository MUST equal what the generator makes.

## 6. Timing measurement method

### 6.1 General

The suite in section 3 does not measure timing. Each product measures it by hand with this method, at least once per release.

**[CONF-14]** Unless a measurement says otherwise, measure at 96 kHz, with the product's full channel count in both directions, the default packet time and the default declared latency of its class. A product that supports 48 kHz SHOULD also be measured at 48 kHz.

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

### 6.4 Report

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
| Results | For each measurement (TM-HW-01 to 03 or TM-HOST-01 to 03): the statistics that the procedure asks for, late and lost counts, *L*min where measured. |
| Verdict | Pass or fail for each pass criterion. |
| Deviations | Every step that differed from this method, and why. |
