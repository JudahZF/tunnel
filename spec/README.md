# Tunnel v0 specification

Status: **draft 0.1**, 2 October 2026. DMX, video and the 256-channel profiles added 19 October 2026 ([plan](../plans/2026-10-19-tunnel-v0-dmx-video-256.html)). Source of decisions: [Tunnel v0 protocol plan](../plans/2026-10-02-tunnel-v0-protocol-plan.html).

**Proposed extension, not in force:** protected flows (a main flow and a backup flow from two senders, for redundant Lambda servers). Its status is **Proposed: waiting for acceptance**. The proposal is [plans/2026-11-05-tunnel-protected-flows-proposal.html](../plans/2026-11-05-tunnel-protected-flows-proposal.html). Its text is in these files now, but it is not accepted, and a draft 0.1 implementation does not implement it. Each new rule is marked *Proposed*, and each change to an existing rule is a quoted "Proposed amendment" block. See [Proposed extensions](#proposed-extensions).

Tunnel moves audio, DMX, video, timing and control between Quanta devices. One control plane (PTP, discovery, master routing, staged commit) manages all three essences. This specification defines the wire formats, timing, routing authority, discovery, adoption, the product control channel, A/B redundancy, device profiles and conformance for Tunnel v0.

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119 and RFC 8174.

## Documents

| File | Contents |
| --- | --- |
| [01-wire-format.md](01-wire-format.md) | Media packet header, payload, frame rule, ports and DSCP marks |
| [02-timing.md](02-timing.md) | Tunnel PTP profile, timescale, presentation time, clock classes, master changes from the clock view |
| [03-redundancy.md](03-redundancy.md) | A/B paths, sending, merging, skew |
| [04-control-protocol.md](04-control-protocol.md) | Control datagrams, envelope, authentication, retries, message catalogue |
| [05-authority-and-routing.md](05-authority-and-routing.md) | Master role, epoch, election, handover, flow building, route policy, staged commit, telemetry |
| [06-discovery-and-adoption.md](06-discovery-and-adoption.md) | mDNS/DNS-SD, registry, system creation, adoption key exchange |
| [07-product-channel.md](07-product-channel.md) | Reliable product messages between endpoints |
| [08-network.md](08-network.md) | Network requirements, QoS, switch settings, latency budget, preflight |
| [09-device-profiles.md](09-device-profiles.md) | Hardware and host classes, capabilities, limits, persistence |
| [10-conformance.md](10-conformance.md) | Functional conformance tests, test vectors, timing measurement method |
| [cddl/common.cddl](cddl/common.cddl) | Shared CDDL types |
| [cddl/control.cddl](cddl/control.cddl) | Control messages |
| [cddl/product.cddl](cddl/product.cddl) | Product channel messages |
| [vectors/](vectors/) | Test vector format and files |

## Terminology

These terms are normative. Every document uses them with these meanings only.

| Term | Meaning |
| --- | --- |
| **System** | A set of adopted devices that share one system ID, one system key and one sample rate. |
| **Device** | One Tunnel network node: a Qubit, one host library instance on a PC, or an endpoint product. A device has one device ID. |
| **Master** | The one device in a system that is PTP grandmaster, routing owner and registry. The role is never split. |
| **Backup master** | An optional device that the master names. It follows the master's PTP and takes over when the master is lost. |
| **Client** | Software that sends requests to the master: UIs, tools, products. A client is not an authority. A device can also act as a client. |
| **Essence** | The kind of media that an endpoint carries: audio, DMX or video. An endpoint has one essence. |
| **Endpoint** | A logical publisher (source) or subscriber (sink) of channels of one essence, with a stable endpoint ID. A device hosts endpoints. Two devices can declare the same endpoint ID; the master marks one active. |
| **Channel** | One routable element of an endpoint, addressed by (endpoint ID, channel index): one mono audio signal (audio), one DMX universe (DMX) or one video stream (video). |
| **Universe** | A DMX channel: 512 slots of 8 bits, the data of one DMX512 start-code-0 packet. |
| **Stream** | A video channel: one sequence of compressed video frames in one format. |
| **Route** | A connection from one source channel to one sink channel of the same essence. Clients ask for routes. |
| **Route policy** | Optional rules that say which sinks may receive each source endpoint. The master refuses routes that the policy does not allow ([05](05-authority-and-routing.md) section 8.6). It is admission control, not security. |
| **Flow** | An ordered list of source channels of one essence from one sending device, carried in packets to one receiver (unicast) or many (multicast). The master builds flows from routes. |
| **Packet time** | Samples per channel in one audio media packet: 3, 6, 12 or 24. |
| **DMX tick** | The period of a DMX flow: 2208 samples at 96 kHz, 1104 at 48 kHz (23 ms). One DMX packet per flow per tick. |
| **Frame** | One video picture. Its media time is the media time of its frame start ([02](02-timing.md) §2.5). In [08](08-network.md) and in the term "Ethernet frame", frame means a link-layer frame. |
| **Declared latency** | The number of samples, set per flow by the master, between a sample's media timestamp and the time every receiver presents it. |
| **Media time** | A count of samples since the PTP epoch at the system rate. |
| **Epoch** | A 32-bit number that names one master's term. A master takes a higher epoch when it takes the role, and moves to a higher one again when it learns of an equal or higher epoch from another master or a device ([02](02-timing.md) section 7.4, [05](05-authority-and-routing.md) section 3). The higher epoch wins. |
| **Transaction** | A set of staged changes that the master commits on every affected device at one media time. |
| **Latency class** | `hardware` (MAC timestamps, under 0.25 ms) or `host` (software timestamps, under 2 ms). |
| **Path** | One of two independent networks, A or B. Path A always exists. |
| **Handoff** | The point where a device gives a sample to the network engine (send) or takes it from the network engine (receive). Latency is measured handoff to handoff. |
| **Slot** | One packet period of an audio or DMX flow, identified by (flow ID, media timestamp). For a video flow, one frame ([02](02-timing.md) §9.6). Receivers count received, late, lost and duplicate per slot ([02](02-timing.md) section 9.4, [03](03-redundancy.md) section 4). |
| **Namespace** | A 16-bit number that names the product that owns a product message ([07](07-product-channel.md) section 10). |
| **Lane** | One ordered sequence of product messages with the key (source endpoint ID, destination endpoint ID, namespace, lane number) ([07](07-product-channel.md)). |

### Proposed terms (protected flows, not in force)

| Term | Meaning |
| --- | --- |
| **Protected group** | A main source endpoint and a backup source endpoint on two senders, with the same channel count ([05](05-authority-and-routing.md) ROUTE-85). |
| **Protected sink** | A sink channel with a route from the main endpoint of a group. It also has an implied backup route ([05](05-authority-and-routing.md) ROUTE-87). |
| **Main flow, backup flow** | The flows that carry the main routes and the backup routes of one group. Together: protected flows ([03](03-redundancy.md) section 9). |
| **Side** | Main or backup: the flows that a receiver plays for a group. Not part of the committed table. |
| **Cut** | A change of side at one sample, with no gap and no fade ([03](03-redundancy.md) AB-28). |
| **Withhold** | A sender sends no packet of a protected flow for media times that its app did not render ([03](03-redundancy.md) AB-25). |
| **Split mix** | An alarm: a receiver cut to the backup and the master did not confirm it within 1 s ([03](03-redundancy.md) AB-33). |

## Conventions

- Multi-byte integers in binary formats are big-endian (network order).
- Control and product messages are CBOR (RFC 8949) using the deterministic encoding rules of RFC 8949 section 4.2.1. Schemas are CDDL (RFC 8610).
- CBOR structs with optional or future fields are maps with small unsigned integer keys, starting at 0. Fixed tuples are arrays.
- Unknown map keys MUST be ignored by receivers. Unknown enum values MUST cause the message to be rejected with an error response. Exceptions: a receiver never answers a response ([04](04-control-protocol.md) CTL-20), and an unknown code in a control Error response is read as `INTERNAL` (CTL-48).
- Enums are the CDDL `&( )` choices and the value choices `sample-rate` and `packet-time` ([cddl/common.cddl](cddl/common.cddl)). An unknown value of these is an unknown enum value (`UNKNOWN_VALUE` in control messages). A value outside an integer range of the CDDL (for example `0..63`) breaks the schema (`MALFORMED`).
- Times on the wire are media time (samples) unless a field says otherwise. Durations in configuration are microseconds.
- A "sample" is one sample period at the system rate.
- Requirement IDs have a prefix per document: WIRE (01), TIME (02), AB (03), CTL (04), ROUTE (05), DISC (06), PROD (07), NET (08), PROF (09), CONF (10), VEC (vectors/README.md). IDs are unique within a document and are never renumbered. A new ID takes the next free number, so it can be out of text order. A deleted ID stays in its document, marked "removed". Conformance tests (CT-, TM-) are named in 10.

## Identifiers

| Identifier | Size | Made by | Notes |
| --- | --- | --- | --- |
| System ID | 16 bytes | Master, at system creation | Random (UUIDv4). |
| System key | 32 bytes | Master, at system creation | Random. Secret. Used for HMAC-SHA256. |
| Device ID | 8 bytes | Device | EUI-64. Also the device's PTP clockIdentity. A host instance that cannot derive one from a MAC generates a random value with the locally administered bit (bit 1 of the first byte) set and the group bit (bit 0) clear, and stores it. |
| Endpoint ID | 16 bytes | Product or device | UUIDv7. Stable across reboots and across active and standby devices. |
| Flow ID | 32 bits | Master | Unique in the system. A new master allocates above the highest ID it reads from devices. 0 is reserved. |
| Transaction ID | 32 bits | Master | Unique within an epoch. |
| Client ID | 8 bytes | Client | Random. The first byte has the locally administered bit (bit 1) set and the group bit (bit 0) clear ([04](04-control-protocol.md), CTL-12). A device that acts as a client uses its device ID. |
| Request ID | 32 bits | Sender of a request | Unique per sender for at least 60 s. |

## Constants

Development values. Ports MUST be configurable, and SHOULD be registered before release. Values marked "system-config key n" are defaults of a per-system setting ([08-network.md](08-network.md) section 3).

| Constant | Value |
| --- | --- |
| Media UDP port | 5140 (audio and DMX) |
| Video UDP port | 5143 |
| Control UDP port | 5141 |
| Product channel UDP port | 5142 |
| PTP UDP ports | 319 (event), 320 (general) |
| PTP multicast group | 224.0.1.129 |
| PTP domain (default) | 84. Set at system creation; fixed for the life of the system. |
| PTP multicast TTL (default) | 1 (system-config key 6) |
| Media multicast range (default) | 239.84.0.0/16 (system-config key 2) |
| mDNS/DNS-SD service | `_tunnel._udp` (on the control port) |
| DSCP, PTP event and general (default) | 46 (EF) (system-config key 3) |
| DSCP, media (default) | 34 (AF41) (system-config key 4) |
| DSCP, control and product (default) | 0 (system-config key 5) |
| DSCP, DMX (default) | 26 (AF31) (system-config key 8) |
| DSCP, video (default) | 26 (AF31) (system-config key 9) |
| Per-system settings | `system-config` ([cddl/control.cddl](cddl/control.cddl)), set to the defaults at system creation and changed by SetSystemConfig ([05](05-authority-and-routing.md)) |
| Sample rates | 48 000 Hz, 96 000 Hz. One rate per system. |
| Packet times (audio) | 3, 6, 12, 24 samples |
| DMX tick | 2208 samples at 96 kHz, 1104 at 48 kHz |
| Sample format (audio) | 24-bit two's complement, big-endian, sample-major (interleaved) |
| DMX payload | 512 slots per universe, 1 or 2 universes per packet |
| Video payload | RTP, SMPTE ST 2110-22 with JPEG XS (RFC 9134). RTP payload type 96, RTP clock 90 kHz |
| Media header | 16 bytes |
| Maximum media payload | 1456 bytes (1500-byte MTU minus IPv4, UDP and media header) |
| Maximum channels per flow | Audio: ⌊1456 / (3 × packet time)⌋: 161, 80, 40, 20. DMX: 2. Video: 1 |
| Maximum control or product datagram | 1400 bytes of UDP payload |
| Maximum product message | 65 536 bytes |
| Product fragment size | 1024 bytes |
| Product window | 8 messages and 65 536 bytes per lane |
| HMAC | HMAC-SHA256, truncated to the first 16 bytes |
| Default declared latency, hardware class | 167 µs (16 samples at 96 kHz, 8 at 48 kHz) (system-config key 0) |
| Default declared latency, host class | 1.5 ms (144 samples at 96 kHz, 72 at 48 kHz) (system-config key 1) |
| Default declared latency, video | 33.3 ms (3200 samples at 96 kHz, 1600 at 48 kHz) (system-config key 10) |
| Link load limit | 90 % of the declared link rate per interface ([05](05-authority-and-routing.md)) |
| PTP intervals | Sync 2^-3 s, Announce 2^-2 s, announceReceiptTimeout 3, minimum Delay_Req 2^-3 s |
| Tunnel Announce TLV | tlvType `0x8000`, organizationId `0A-54-4E` (placeholder until a CID is registered), organizationSubType `00-00-01` |
| Listen before claim (T_listen) | 1000 ms |
| Claim settle time (T_settle) | 1000 ms |
| PTP accuracy bound A | Hardware class 0.5 µs with transparent clocks (`system-config` key 7), 5 µs without. Host class 100 µs |
| PTP step threshold S | Hardware class 10 µs with transparent clocks, 50 µs without. Host class 1 ms |
| Commit media time alignment | Multiple of 24 samples |
| Commit lead | 150 ms if every device that gets the Commit is hardware class, else 250 ms |
| Dropout bound, master loss with no backup | Under 1 s |
| Re-arm time, protected group (proposed) | 1 s after T ([03](03-redundancy.md) AB-30) |
| Split-mix time (proposed) | 1 s after a cut by the receiver ([03](03-redundancy.md) AB-33) |
| Switch spread (proposed) | 100 ms from the first receiver's cut to the last ([05](05-authority-and-routing.md) ROUTE-90) |
| Protected groups per system (proposed) | 64 ([05](05-authority-and-routing.md) ROUTE-85) |

## Resolved from the plan's open questions

The plan (section 13) left these open. This spec adopts the plan's recommendations:

1. Ports, mDNS service and multicast range: see Constants.
2. Default declared latency: see Constants. Each class has one declared latency per system. A client MAY tune it from arrival margin telemetry with SetSystemConfig; the master MAY suggest a value (05).
3. PTP intervals and the dropout bound: see Constants.
4. Rejoin after a network split: the master with the higher epoch survives. With equal epochs, the BMCA winner survives and moves to a new epoch (02 section 7.4, 05 section 5.5). The survivor reads the tables of the devices that join it. Each device's committed table is the truth for that device. The master then removes flow halves whose other side is gone (see 05).
5. Device limits are declared in capabilities. Qubit 2 targets 32 TX and 32 RX flows. The host library defaults to 64 TX and 64 RX flows. Flows of every essence count against these limits.
6. Endpoint IDs are 128-bit UUIDv7. Flow IDs are 32-bit and local to the system.

Stream permissions: v0 has an optional route policy ([05](05-authority-and-routing.md) section 8.6). A system manager, for example Qubit System Manager, writes it with SetRoutePolicy, and the master refuses routes that it does not allow (`DENIED`). With no policy, every route is allowed, as before. The policy is admission control for honest clients, not security: every holder of the system key has full trust ([06](06-discovery-and-adoption.md) section 10). Permissions for the product channel remain deferred.

## Proposed extensions

These extensions are written into the spec files, but they are **not accepted** and **not in force**.

| Extension | Status | Proposal | Where |
| --- | --- | --- | --- |
| Protected flows | Proposed: waiting for acceptance | [2026-11-05](../plans/2026-11-05-tunnel-protected-flows-proposal.html) | 02 amendments to TIME-37 and TIME-39; 03 section 9 (AB-23 to AB-34); 04 section 7 and 10.4 (types 73, 74, 92, 93; CTL-49); 05 section 8.8 (ROUTE-85 to ROUTE-93) and amendments; 09 section 2 keys 12 and 13, section 2.3 (PROF-58, PROF-59) and amendments; 10 codes pr and ps, CT-AB-08 to CT-AB-14, CT-ROUTE-23, CT-ROUTE-24; cddl/common.cddl and cddl/control.cddl (comments marked PROPOSED) |

If the proposal is not accepted, these parts are removed. Their IDs then stay in their documents, marked "removed" (Conventions).

## Versions

- Media header version: 0.
- Control envelope version: 0.
- Product channel version: 0.

A receiver MUST drop a media packet, and reject a control or product datagram, whose version it does not support.
