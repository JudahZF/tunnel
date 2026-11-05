# 09 Device profiles

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026.

This document defines the two latency classes, the capability declaration, the rules for DMX and video devices, persistence, the host OS requirements and the named device profiles. Terms, conventions, identifiers and constants are in [README.md](README.md). The `capabilities` type is in [cddl/common.cddl](cddl/common.cddl).

## 1. Latency classes

### 1.1 Summary

| Item | Hardware class | Host class |
| --- | --- | --- |
| Typical device | FPGA engine (Qubit 2) | Host library on a PC or on embedded Linux (Qubit 1) |
| PTP timestamps | In the MAC or PHY | In software (kernel where the OS offers it) |
| Announce clockAccuracy (02-timing.md) | 0x22 | 0x27 |
| Offset from the grandmaster when locked (02-timing.md section 8) | 0.5 µs or less with transparent clocks, 5 µs or less without | 100 µs or less |
| Packet times that the device must support | 3 and 12 | 12 |
| Default packet time | 3 | 12 |
| Default declared latency | README, Constants (167 µs) | README, Constants (1.5 ms) |
| One-way latency target, handoff to handoff | Under 0.25 ms through up to 3 switches at 96 kHz | Under 2 ms |
| Where the handoff is | At the sample clock edge | At the start of a host cycle (section 4.6) |

### 1.2 Class

**[PROF-01]** A device MUST declare hardware class only if it meets every hardware-class requirement in this document. Every other device MUST declare host class. A device has one class for as long as it is registered.

### 1.3 Requirements for both classes

**[PROF-02]** A device MUST support at least one system rate. A hardware-class device MUST support 96 kHz. The host library MUST support 48 kHz and 96 kHz.

**[PROF-03]** Every device MUST support packet time 12. A hardware-class device MUST also support packet time 3. A flow has the slowest class of its sender and receivers, or host class under a host-class master or across subnets (05-authority-and-routing.md, ROUTE-36), so every device can take part in a host-class flow.

**[PROF-04]** For each packet time that it declares, a device MUST accept audio flows with any channel count from 1 to the frame rule limit (README, Constants: 161, 80, 40 or 20).

**[PROF-05]** A receiver MUST accept every declared latency from 1 sample to 2 ms (192 samples at 96 kHz, 96 at 48 kHz) on every audio RX flow, with the buffer that [TIME-45] gives for it (02 §9.3). An RX half does not say its class, so this limit applies to every audio flow: hardware-class flows use up to 0.5 ms (48 samples at 96 kHz, 24 at 48 kHz) and host-class flows up to 2 ms. With packet time 24, the buffer is 192 + 2 × 24 = 240 samples per channel at 96 kHz, and 96 + 2 × 24 = 144 at 48 kHz. A receiver MAY place a flow in fast or slow memory by its declared latency. It MAY accept larger values. DMX and video flows have their own rules (sections 2.1 and 2.2). At Stage, it MUST reject a flow whose declared latency it cannot buffer, with error `LIMIT` (04-control-protocol.md, 05-authority-and-routing.md section 9.3).

**[PROF-06]** A receiver MUST compute arrival times, deadlines and arrival margins as 02-timing.md section 9.3 defines (TIME-42 to TIME-44). [TIME-43] gives the deadline formula, instant(t0 + L) − D. Sections 1.4 and 1.5 give the fixed internal time D for each class.

### 1.4 Hardware class

**[PROF-07]** The MAC or PHY timestamps that [TIME-31] (02 §8) requires for PTP event messages (Sync and Delay_Req) SHOULD have a resolution of 8 ns or finer.

**[PROF-08]** A hardware-class device MUST meet the hardware-class accuracy bound of [TIME-32] (02 §8: 0.5 µs from the grandmaster with transparent clocks, 5 µs without) when it is measured as [10-conformance.md](10-conformance.md) section 6.2 defines (TM-HW-03).

**[PROF-09]** A hardware-class device MUST make its sample clock from its PTP clock. Each sample clock edge for media time *m* MUST be within 0.5 µs of the device's PTP time *m* / rate.

**[PROF-10]** A hardware-class sender MUST make the send handoff of [TIME-38] (02 §9.1) at the sample clock edge for the sample's media time. Its fixed processing time (02 §9.1, [TIME-39]) MUST be 1 sample period or less: it starts to send each media packet within 1 sample period after the handoff of the last sample in the packet.

**[PROF-11]** A hardware-class receiver MUST make the receive handoff of [TIME-40] (02 §9.2: sample *t* at media time *t* + *L*) at the sample clock edge for media time *t* + *L*.

**[PROF-12]** For a hardware-class receiver, the fixed internal time *D* of [TIME-43] (02 §9.3) MUST be fixed by the design and stated in the device's profile. The receiver MUST compute arrival times from MAC receive timestamps ([TIME-42] (02 §9.3)). Its arrival margins MUST have an error of 1 µs or less.

### 1.5 Host class

**[PROF-13]** A host-class device MUST use the most precise timestamps that its OS offers for PTP event messages and media packet arrivals (section 4.4). It MAY use NIC hardware timestamps. A device that uses NIC hardware timestamps is still host class.

**[PROF-14]** A host-class device MUST meet the host-class accuracy bound of [TIME-32] (02 §8: 100 µs) when it is measured as [10-conformance.md](10-conformance.md) section 6.3 defines (TM-HOST-03).

**[PROF-15]** For a host-class receiver, the fixed internal time of [TIME-43] (02 §9.3) for a flow with declared latency *L* is (*L* mod *B*) samples, where *B* is the cycle size (section 4.6). So the deadline of a packet is the start of the host cycle that hands its first sample to the app.

**[PROF-16]** A host-class sender SHOULD send each media packet within 250 µs after the start of the cycle that completes the packet.

## 2. Capabilities

A device sends its capabilities when it registers with the master (04-control-protocol.md, 06-discovery-and-adoption.md). The type is `capabilities` in common.cddl.

| Key | Field | Device rule | How the master uses it |
| --- | --- | --- | --- |
| 0 | latency class | [PROF-01] | Sets the class of each flow: the slowest class of its sender and receivers, or host class under a host-class master or across subnets (05 ROUTE-36). The class gives the default packet time and declared latency (05). |
| 1 | master-capable | True only if the device implements the master role (02, 05, 06). | Only a master-capable device can be the named backup or take part in the election. A device that is not master-capable uses priority1 255 and clockClass 255 (02). |
| 2 | sample rates | [PROF-02] | The master does not adopt a device that does not support the system rate (06). |
| 3 | packet times (audio) | [PROF-03] | The master uses only a packet time that the sender and every receiver of the audio flow declare (05). DMX and video flows do not use it. |
| 4 | maximum TX flows | At least 1. | The master never stages more TX flows on the device. Flows of every essence count. |
| 5 | maximum RX flows | At least 1. | The master never stages more RX flows on the device. Flows of every essence count. |
| 6 | A/B redundancy supported | True only if the device implements 03-redundancy.md. | The master builds A/B flows only when the sender and every receiver declare A/B (03). Video flows are never A/B. |
| 7 | maximum unicast destinations per TX flow | At least 1. | The master never gives a TX flow more unicast destinations. |
| 8 | essences | Contains audio. Contains dmx only if the device meets section 2.1, and video only if it meets section 2.2. Absent means [audio]. | A route needs its essence in key 8 of the host devices of both endpoints, else `CAPABILITY` (05). |
| 9 | link rate per interface, Mbit/s | [PROF-52]. Absent means 1000 on each interface. | Link admission: the on-wire load of each interface stays at or below 90 % of this rate, else `LIMIT` (05 §8.7). |
| 12 (proposed) | protected receive | [PROF-58]. Absent means false. | The master builds protected flows only to a receiver that declares it (05 ROUTE-86, ROUTE-87). |
| 13 (proposed) | protected send | [PROF-59]. Absent means false. | The master accepts a protected group only when both senders declare it (05 ROUTE-86). |

> **Proposed amendment (protected flows, not in force).** Rows 12 and 13 above are proposed. Keys 10 and 11 stay free for the Phonon proposal ([plans/2026-10-20-tunnel-phonon-change-proposal.html](../plans/2026-10-20-tunnel-phonon-change-proposal.html)).

**[PROF-17]** A device MUST NOT change its capabilities while it is registered. A new value takes effect when the device registers again after a restart.

**[PROF-18]** A device MUST declare only limits that it meets at its full channel count and at every packet time that it declares. Its declared limits MUST pass the conformance tests in [10-conformance.md](10-conformance.md).

**[PROF-19]** The master MUST use each capability as the table above says. When a client request needs more than a device declares, the master MUST reject the request and change nothing (05).

**[PROF-52]** A device MUST declare in key 9 the nominal rate of the Ethernet mode of each interface when it registers (for example 1000 for 1000BASE-T), not a measured throughput: one value for path A, and a second for path B when it has a path B interface. The value is fixed while the device is registered ([PROF-17]), also when the link renegotiates.

Section 5 gives the values for each named profile.

### 2.1 DMX devices

These rules apply to a device that lists dmx in key 8. 01 and 02 define the DMX packets and their timing.

**[PROF-53]** The device MUST accept every DMX flow half with 1 or 2 universes and the system's DMX tick as its flow period (README, Constants): TX halves for the DMX source endpoints that it hosts, and RX halves for its DMX sink endpoints. As a sender, it MUST send one packet per DMX flow every tick, also when no slot changed.

**[PROF-54]** A DMX receiver MUST present the data of tick *t* at instant(*t* + *L*), with *L* the flow's declared latency. Every DMX flow uses the host-class latency (`system-config` key 1, default 1.5 ms), whatever its class. On loss, it MUST hold the last presented data, never zeros. It MUST handle a late packet as 02 defines: present it at once if no newer tick of its flow has been accepted, else drop it, and count it late in both cases. It MUST accept on DMX RX flows every declared latency from 1 sample to 2 ms (192 samples at 96 kHz, 96 at 48 kHz), the host-class range of [PROF-05]. For each universe, it MUST buffer the last presented data plus up to 2 ticks not yet presented. This replaces the *L* + 2*N* buffer of [TIME-45] for DMX. A device that outputs DMX512 MUST start each output packet (the BREAK) at the presentation time, so that every output of one flow starts in phase. What it does after a long loss (hold or blackout, and the timeout) is product policy.

### 2.2 Video devices

These rules apply to a device that lists video in key 8. 01 and 02 define the video packets (ST 2110-22 with JPEG XS) and their timing.

**[PROF-55]** The device MUST receive video on a video port (default 5143) that is not its media port, and MUST give that port in `device-addresses` key 5 when it registers.

**[PROF-56]** A video receiver MUST accept every video declared latency (`system-config` key 10) from 1 sample to 100 ms (9600 samples at 96 kHz, 4800 at 48 kHz) on every video RX flow, and buffer each stream for it. The master rejects a larger key 10 (05), so a receiver never rejects a valid one.

The buffer holds about *L*<sub>v</sub> of the stream plus one frame. For example, 1080p60 JPEG XS at 265 Mbit/s with *L*<sub>v</sub> = 100 ms needs about 265 Mbit/s × 116.7 ms ≈ 3.9 MB per stream. The default *L*<sub>v</sub> (33.3 ms) suits 50 and 60 Hz frame rates. A frame rate of 30 Hz or below needs a larger *L*<sub>v</sub>, because the last packet of a frame arrives about one frame period after its frame start. The master refuses a video route whose frame period plus 2 ms is above *L*<sub>v</sub> ([05-authority-and-routing.md](05-authority-and-routing.md) ROUTE-35).

**[PROF-57]** Each video endpoint MUST declare one `video-format` per stream (`endpoint-decl` key 6). A video sender MUST send each stream in its declared format, at or below its key 4 rate, counted with the bytes that 08 §6.1 counts on the wire (preamble, SFD and inter-frame gap included). A video receiver MUST accept a stream in the declared format of each of its sink streams. Tunnel never converts a format: a route needs equal formats at both ends (05).

### 2.3 Protected flows (proposed)

> **Proposed, not in force.** Part of the [protected flows proposal](../plans/2026-11-05-tunnel-protected-flows-proposal.html). [03-redundancy.md](03-redundancy.md) section 9 has the device rules.

**[PROF-58]** *Proposed.* A device MUST declare protected receive (key 12) only if it meets every receiver rule of 03 section 9 (AB-23, AB-24, AB-26 to AB-31, AB-33, AB-34) for every protected RX half that it accepts, up to its declared RX flow limit (key 5). Each main and each backup RX half counts as one RX flow. The receiver holds both halves of a group in buffers of L + 2 × N samples per channel, as [TIME-45] says for each half.

**[PROF-59]** *Proposed.* A device MUST declare protected send (key 13) only if it meets the sender rules of 03 section 9 (AB-24, AB-25, AB-32). Its app API MUST let the app mark media times as not rendered (AB-25): on a host-class device, the app marks the cycle that it is given in [PROF-38] step 4. The mark MUST NOT need a lock, an allocation or a system call ([PROF-36]). A protected sender MUST NOT be master-capable (key 1 false), because the master refuses a protected group with a master-capable sender (05 ROUTE-86).

## 3. Persistence

### 3.1 What a device stores

05-authority-and-routing.md section 7 ([ROUTE-30] to [ROUTE-32]) lists the items that a device stores, when it writes each one, and how it restores them after a power cycle. This section adds rules for how a device stores them.

**[PROF-20]** A device MUST write every stored item atomically: after a power loss during a write, the device MUST restore either the old value or the new value of each item, never a mix. For example, a hardware device keeps two copies, each with a sequence number and a CRC-32. A host writes a new file, flushes it, renames it over the old file and flushes the directory.

**[PROF-21]** A device MUST NOT store staged transactions, the control response cache, product lane state, the location cache or telemetry.

> **Proposed amendment (protected flows, not in force).** A device MUST also not store the side, the arm state or the split-mix alarm of a protected group ([03](03-redundancy.md) AB-30).

### 3.2 When a device writes

**[PROF-22]** A device MUST store the system ID, system key, sample rate and PTP domain before it sends AdoptDone, or before it sends CreateSystemReply when it creates a system.

**[PROF-23]** A write SHOULD take less than 100 ms. A device SHOULD write only on the events that [ROUTE-30] lists, to limit wear on flash storage.

**[PROF-24]** If stored system membership fails its integrity check at start, the device MUST start unadopted. If the stored committed table fails its check, the device MUST start with an empty table (table version [0, 0]) and no active endpoints. The master then reconciles it (05).

### 3.3 System key protection

**[PROF-25]** A device MUST protect the stored system key as follows:

| Platform | Storage |
| --- | --- |
| Hardware device | A storage area that no network interface can read. It SHOULD be encrypted with a device-unique key where the hardware supports one. |
| macOS | The Keychain. A launchd daemon uses the System keychain. |
| Linux | A file with mode 0600, owned by the service user, in a directory that only that user can read. It SHOULD use systemd credentials encrypted with the TPM where a TPM exists. |
| Windows | A DPAPI blob with machine scope, in a file whose ACL permits only the service account and administrators. |

**[PROF-26]** A device MUST NOT put the system key in logs, telemetry, diagnostics, crash reports, or any control or product message. The only exception is AdoptKey, where the key is encrypted as 06 defines.

**[PROF-27]** At release, a device MUST overwrite the stored key and every copy in memory with zeros, then delete the stored key.

**[PROF-28]** A client that holds the system key MUST follow [PROF-25], [PROF-26] and [PROF-27].

## 4. Host OS requirements

These requirements apply to the host library and to every host-class device that uses it.

### 4.1 One device per address

**[PROF-29]** A host MUST run at most one Tunnel device per IPv4 address, because the device owns the PTP ports. Apps on one host share that device, for example through the sound card's helper daemon (section 5.4). If the host library cannot bind a Tunnel port at start, it MUST report the port and the reason and MUST NOT start the device.

### 4.2 Ports and permissions

**[PROF-30]** The host library MUST bind UDP 319 and 320 and the Tunnel ports without running the whole app as root or administrator. It MUST use the method for its OS in this table.

| OS | Method |
| --- | --- |
| Linux | Grant CAP_NET_BIND_SERVICE to the service (for example systemd `AmbientCapabilities=CAP_NET_BIND_SERVICE`) or to the binary (`setcap`). A dedicated system (for example Qubit 1 or a container) MAY instead set `net.ipv4.ip_unprivileged_port_start` to 319 or lower. This opens all higher ports to every user, so a shared machine SHOULD NOT use it. |
| macOS | Since macOS 10.14, any process can bind ports below 1024 on the wildcard address, but only root can bind them on a specific address. So the host library binds 319 and 320 on 0.0.0.0 and selects the interface with `IP_BOUND_IF` and `IP_MULTICAST_IF`. A helper launchd daemon that runs as root MAY bind a specific address. |
| Windows | Windows has no privileged ports. The Windows Time service can run a PTP client that binds 319 and 320. It MUST be off on a Tunnel host. |

**[PROF-31]** The installer MUST meet [NET-19] (08 §5) in the host firewall that it manages: Windows Firewall on Windows, and the macOS application firewall when it is on. It MUST also allow mDNS (UDP 5353).

**[PROF-32]** On macOS 15 and later, a process that is not a root launchd daemon needs Local Network access. An app or launch agent that runs the host library MUST declare `NSLocalNetworkUsageDescription` and `NSBonjourServices` (with `_tunnel._udp`) in its Info.plist, and MUST report when the user has not granted access.

### 4.3 DSCP marks

**[PROF-33]** On Linux and macOS the host library MUST set `IP_TOS` to (DSCP × 4) on each socket, with the system's DSCP values (08-network.md section 3). A socket has one mark, so the host library sends DMX packets from their own socket with the DMX DSCP. That socket's source port is not the media port; receivers do not use the source port ([WIRE-03]). On Windows, [NET-17] (08 §5) applies: the installer creates QoS policies (`New-NetQosPolicy`) for the host library's executable. The network preflight (08-network.md) SHOULD verify the marks on a received packet.

### 4.4 Timestamps

**[PROF-34]** The host library MUST keep PTP time as its own mapping from a monotonic OS clock. It MUST NOT set or slew the OS system clock. It MUST convert each OS timestamp to its own timescale.

| OS | Timestamps for PTP event messages and media arrivals |
| --- | --- |
| Linux | `SO_TIMESTAMPING`: hardware timestamps if the NIC offers them, else software receive and transmit timestamps. |
| macOS | `SO_TIMESTAMP` for receive. For transmit, read the clock right after the send call returns. |
| Windows | `SIO_TIMESTAMPING`, which needs build 20348 or later (Windows 11, Windows Server 2022) and driver support. Else read `QueryPerformanceCounter` right after the receive or send call returns. |

### 4.5 Real-time thread

**[PROF-35]** The host library MUST run its network thread at real-time priority with the mechanism for its OS. If the OS refuses, the host library MUST report it in its diagnostics. It MAY continue to run.

| OS | Mechanism |
| --- | --- |
| Linux | `SCHED_FIFO` at priority 80 or the highest that the system permits (through `CAP_SYS_NICE`, `RLIMIT_RTPRIO` or rtkit). Lock memory with `mlockall(MCL_CURRENT \| MCL_FUTURE)`. |
| macOS | `THREAD_TIME_CONSTRAINT_POLICY` with the period equal to the cycle time. Inside an AudioServerPlugIn, join the device's audio workgroup. |
| Windows | MMCSS task "Pro Audio" (`AvSetMmThreadCharacteristics`) at `AVRT_PRIORITY_CRITICAL`. Wait with a high-resolution waitable timer. |

**[PROF-36]** On the network thread, the host library MUST NOT allocate memory, take a lock that another thread can hold, do file or log I/O, or block. The only waits permitted are the wait for the next cycle and the wait for socket readiness. It MUST allocate and touch all memory that the thread uses before the first cycle. Rings between the network thread and other threads MUST be lock-free single-producer, single-consumer rings.

**[PROF-37]** Control, the product channel, discovery and PTP general messages MUST run on other threads. The network thread MUST NOT wait for them.

### 4.6 The host cycle

The network thread drives the audio cycle. The cycle size *B* is the smallest packet time of the device's committed audio flows, or 12 when it has no audio flows. A DMX flow does not set *B*. Cycle starts are at media times *c* that are multiples of *B*.

**[PROF-38]** For each cycle, the network thread MUST take these steps in order:

1. Wait until PTP time reaches *c* / rate.
2. Read every queued media datagram without blocking. Put each packet in the receive ring of its flow by timestamp. Apply the drop rules (01 §7.2, [WIRE-28]) and record each arrival margin. The deadline is the start of the cycle that hands off the packet's first sample ([PROF-15]).
3. Give the app, for each sink channel, the samples with presentation times *c* to *c* + *B* − 1. The sample with presentation time *p* comes from flow sample *p* − *L*. A missing sample is zero (02 §9.4, [TIME-48]).
4. Take from the app, for each source channel, *B* samples. They have media timestamps *c* to *c* + *B* − 1.
5. For each TX flow, build and send each packet whose samples are now complete. Send the audio packets before the DMX packets where the platform allows it ([NET-27] (08 §4.1) makes this a SHOULD for hosts).
6. Record the cycle lateness: the actual start time minus *c* / rate.

> **Proposed amendment (protected flows, not in force).** Step 2: the deadline of a protected group slot is the same cycle start, so the receiver decides the group slots of step 3 there ([03](03-redundancy.md) AB-27). Step 3: a protected sink takes its samples from the side that its group plays (AB-26). Step 4: the app MAY mark the cycle as not rendered (AB-25, [PROF-59]). Step 5: the device sends no packet of a protected TX half that holds a sample of a marked cycle.

DMX flows use the same steps. In step 3 the app gets, for each DMX sink universe, the data of each tick *t* with *t* + *L* in *c* to *c* + *B* − 1, or holds the last data ([PROF-54]). In step 4 it gives, for each DMX source universe, the state at each tick start in *c* to *c* + *B* − 1. The DMX tick is a multiple of 24 samples, so each tick start is a cycle start.

The app works in blocks on the media timeline. In the cycle that starts at *c*, it gets samples up to *B* − 1 samples before their presentation time, and it gives samples whose timestamps are up to *B* − 1 samples after *c*. So a packet can leave before the media time of its last sample. Receivers lose no margin, and a loopback app adds no samples of delay.

**[PROF-39]** The host library MUST keep the largest cycle lateness in each telemetry interval and show it in its diagnostics.

An app with its own audio callback (for example the sound card) reads and writes lock-free rings that the cycle fills and drains. Its own buffering adds to its latency. That latency is outside the Tunnel handoff.

## 5. Named profiles

**[PROF-40]** A device that claims a named profile MUST meet its class and the values in its table. Values marked "target" are design targets: the device declares the values that it passes ([PROF-18]).

v0 names no video device profile. A device with video endpoints lists video in key 8 and declares the format of each stream (section 2.2).

### 5.1 Qubit 2 (hardware class)

The Qubit 2 Tunnel engine is RTL in the Zynq-7000 PL: a MAC with PTP timestamps (RGMII to an audio PHY on PL pins), a packetiser, a depacketiser, flow tables and jitter buffers. The A9 runs the PTP servo, control, discovery and the product channel. Qubit 2 has no local audio I/O, so its sample clock comes from the PTP-disciplined time counter in the PL.

| Item | Value |
| --- | --- |
| Latency class | hardware |
| Master-capable | true |
| Sample rates | 48 000, 96 000 |
| Packet times | 3, 6, 12, 24 |
| Maximum TX flows | 32 (target) |
| Maximum RX flows | 32 (target) |
| A/B | false. Qubit 2 ships single-link first. |
| Maximum unicast destinations per TX flow | 4 (target) |
| Essences | audio (key 8 absent) |
| Link rate | 1000 Mbit/s (key 9 absent) |
| Channels | 128 source and 128 sink channels at 96 kHz |
| Jitter buffers | Block RAM for flows with a hardware-class declared latency (up to 0.5 ms). DDR for flows with a larger declared latency, sized for [PROF-05]. |
| Product receive lanes | At least 64 |
| Conformance | Phase T5. A hand measurement shows under 0.25 ms through 3 switches. |

**[PROF-41]** Qubit 2 MUST meet a handoff-to-handoff latency under 0.25 ms at 96 kHz with packet time 3, through 3 switches set up as 08-network.md requires, measured as 10-conformance.md section 6.2 defines.

### 5.2 Qubit 1 PS version (host class)

The host library on Linux on the Zynq A9, through the PS GEM. The PS GEM cannot make PTP timestamps, so Qubit 1 uses software timestamps. It hands samples to the PL over the existing DMA path. The DMA buffer boundary is its handoff.

| Item | Value |
| --- | --- |
| Latency class | host |
| Master-capable | true |
| Sample rates | 48 000, 96 000 |
| Packet times | 12, 24 |
| Maximum TX and RX flows | Set by measurement in phase T4. |
| A/B | false |
| Maximum unicast destinations per TX flow | 8 |
| Essences | audio (key 8 absent) |
| Link rate | 1000 Mbit/s (key 9 absent) |
| Ports | `net.ipv4.ip_unprivileged_port_start` or `CAP_NET_BIND_SERVICE` ([PROF-30]) |
| Conformance | Phase T4. It passes the suite as a host-class device and exchanges audio with a Mac. |

### 5.3 Host library on macOS, Linux and Windows (host class)

The host library is the Rust library on Tunnel core with UDP sockets, the software PTP follower and master, and the network thread. The CLI is an app on the host library.

| Item | Value |
| --- | --- |
| Latency class | host |
| Master-capable | true by default. An app MAY set false. |
| Sample rates | 48 000, 96 000 |
| Packet times | 12, 24. It MAY also declare 3 and 6. |
| Maximum TX flows | 64 |
| Maximum RX flows | 64 |
| A/B | false until 03-redundancy.md is built in the host library |
| Protected receive and send (proposed) | false (keys 12 and 13 absent) until 03 section 9 is built in the host library. An app that sends protected flows sets master-capable false ([PROF-59]). |
| Maximum unicast destinations per TX flow | 8 |
| Essences | audio, dmx. It does not send or receive video in v0. |
| Link rate | The nominal rate of each interface ([PROF-52]) |
| Channels | Up to 256 source and 256 sink channels per endpoint. At 96 kHz with packet time 12, 256 channels need 7 flows (6 × 40 + 16), within the flow limits: 56 000 packets/s and about 628 Mbit/s each way. |
| Product receive lanes | At least 256 |
| Cycle size | Section 4.6 |
| Conformance | Phase T2: two Macs exchange 256 channels at 96 kHz, measured under 2 ms one way. |

### 5.4 macOS sound card (host class)

An AudioServerPlugIn on the host library. It shows Tunnel as one Core Audio device. Its input streams carry the channels of its sink endpoint (network to Mac). Its output streams carry the channels of its source endpoint (Mac to network). Each endpoint has up to 256 channels.

| Item | Value |
| --- | --- |
| Latency class | host |
| Capabilities | As the host library (section 5.3), except essences: audio only (key 8 absent). A sound card carries no DMX. |
| Networking | In the plug-in if the Core Audio sandbox permits sockets. Else in a helper launchd daemon that runs the host library and shares audio with the plug-in through shared-memory rings. |
| Nominal sample rate | The system rate only |
| Conformance | Phase T3: a DAW on one Mac records 256 channels from a second Mac with no late packets through an 8-hour soak. |

**[PROF-42]** The device clock MUST follow Tunnel media time. The zero timestamps that the plug-in reports MUST map device sample time *S* to media time *S* + *O*, where the origin *O* is fixed while the device runs, and host time MUST come from the host library's PTP mapping. The plug-in MUST NOT use sample rate conversion.

**[PROF-43]** The device MUST offer only the system rate.

**[PROF-44]** The plug-in's IO path MUST NOT block, allocate memory or make IPC calls. It only reads and writes the shared rings.

**[PROF-45]** The device SHOULD report the declared latency of its receive flows as its input latency, and the largest declared latency of its send flows as its output latency, so that apps can compensate. It SHOULD report the margin of its own rings as its safety offset.

**[PROF-46]** A helper daemon SHOULD be a launchd daemon that runs as root, so that it can bind its ports (section 4.2) and is exempt from Local Network privacy.

### 5.5 Linux sound card (host class)

A PipeWire driver on the host library, in the same process as the device (`tunnel run --app pipewire`). It shows Tunnel as two PipeWire nodes. The capture node (`Audio/Source`) carries the channels of its sink endpoint (network to the PC). The playback node (`Audio/Sink`) carries the channels of its source endpoint (PC to network). Each endpoint has up to 256 channels.

| Item | Value |
| --- | --- |
| Latency class | host |
| Capabilities | As the host library (section 5.3), except essences: audio only (key 8 absent). A sound card carries no DMX. |
| Networking | In the process of the nodes. PipeWire runs no sandbox for it. |
| Rate | The system rate only |
| Cycle | The PipeWire quantum Q that the operator sets: 16 to 8192 frames |
| Conformance | CT-PROF-07 |

**[PROF-47]** The capture node MUST drive its PipeWire graph, and the playback node MUST be in its node group. The card MUST start the graph cycle whose capture frames have the presentation times m to m + Q − 1 when media time reaches m + Q, and MUST set the position of the graph clock to m. So the graph runs at the media rate. The thread that starts the cycles MUST ask for real-time priority as [PROF-35] says for the network thread.

**[PROF-48]** The card MUST NOT use sample rate conversion. Its nodes MUST offer only the system rate.

**[PROF-49]** The playback frames of the cycle at position m MUST get the media timestamps m + O to m + O + Q − 1. The playback offset O MUST be at least 2Q, and MUST NOT change while the nodes exist. The card SHOULD report O: a loop through a PipeWire app adds it to the latency.

**[PROF-50]** The process calls of the nodes MUST NOT block, allocate memory or make IPC calls. They only read and write the lock-free rings that the network thread fills and drains (section 4.6).

**[PROF-51]** In a graph cycle that another driver starts, the card MUST give no capture audio and MUST NOT write playback audio. It SHOULD report the number of such cycles.
