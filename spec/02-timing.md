# 02 Timing

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026. Part of the [Tunnel v0 specification](README.md). Terms, identifiers and constants are defined in README.md.

This document defines the timescale, media time, the Tunnel PTP profile, the Tunnel Announce TLV, the device clock state machine, sync accuracy per latency class, the sender timestamp rule, presentation time, late packets, holdover, and master changes as the clock sees them. It also defines the timing of DMX flows (the DMX tick) and of video flows (the RTP clock and frame timing).

Related documents:

- [01-wire-format.md](01-wire-format.md): the media header and the receiver drop rules.
- [03-redundancy.md](03-redundancy.md): PTP and media on two paths.
- [05-authority-and-routing.md](05-authority-and-routing.md): epoch, authority, rebuild, staged commit and telemetry. This document defines what the clock does; 05 defines what the master does with its authority.
- [06-discovery-and-adoption.md](06-discovery-and-adoption.md): system creation, adoption and release.
- [08-network.md](08-network.md): the network conditions that the accuracy bounds assume.

## 1. Summary

- One timescale per system: PTP time (TAI) from the master, the grandmaster.
- Media time counts samples since the PTP epoch at the system rate. Packet timestamps are media times.
- A receiver hands off sample t of a flow at media time t + L, where L is the flow's declared latency. Every receiver of a flow is in phase.
- A DMX flow sends one packet per DMX tick (23 ms). Receivers present tick t at t + L and hold the last data when a tick is lost.
- A video flow uses a 90 kHz RTP clock that follows from media time. Receivers present frame k at its frame start plus the video latency, and repeat the last frame when a frame is not complete.
- The master is the grandmaster. PTP BMCA elects it. Priorities, a listen period and an authenticated Announce TLV control the election.
- Followers ride holdover through a master change. Audio between remaining devices continues.

## 2. Timescale and media time

### 2.1 Timescale

**[TIME-01]** The system timescale is the PTP timescale of IEEE 1588-2019: TAI seconds and nanoseconds since 1970-01-01 00:00:00 TAI. A PTP time is a pair (s, ns): s is the 48-bit seconds field and ns is the nanoseconds field, 0 ≤ ns ≤ 999 999 999.

### 2.2 Media time

The system rate R is 48 000 or 96 000 samples per second. Sample m starts at PTP time exactly m / R seconds. Media time m is the index of that sample.

### 2.3 Conversion

PTP time to media time (the sample whose period contains the instant):

```text
m = s × R + ⌊ns × R / 10^9⌋

R = 48 000:  m = 48 000 × s + ⌊(6 × ns) / 125 000⌋
R = 96 000:  m = 96 000 × s + ⌊(3 × ns) / 31 250⌋
```

Media time to PTP time (the first whole nanosecond at or after the start of sample m). This is the **instant** of sample m, written instant(m):

```text
s  = ⌊m / R⌋
r  = m mod R
ns = ⌈r × 10^9 / R⌉

R = 48 000:  ns = ⌊(62 500 × r + 2) / 3⌋
R = 96 000:  ns = ⌊(31 250 × r + 2) / 3⌋
```

**[TIME-02]** Implementations MUST use these integer formulas. They are exact. For every media time m, converting instant(m) back gives m. A conversion whose result does not fit its field MUST fail with an error. It MUST NOT wrap or saturate. The two limits are:

- PTP time to media time: m MUST fit in 64 bits. At 96 kHz this fails for some PTP times with s ≥ 192 153 584 101 141 (about 6 million years), and for the largest PTP time. At 48 kHz every 48-bit s fits.
- Media time to PTP time: s MUST fit in 48 bits. At 48 kHz this fails for m ≥ 2^48 × 48 000. At 96 kHz every 64-bit m fits.

Unsigned 64-bit arithmetic is enough for every result that fits. In the per-rate formulas, all other intermediate values are below 2^34. In the general formulas, the products ns × R and r × 10^9 go up to about 9.6 × 10^13, below 2^47. An implementation with a datapath narrower than 47 bits (for example RTL) MUST use the per-rate formulas.

Examples:

| R | PTP time (s, ns) | Media time m |
| ---: | --- | ---: |
| 96 000 | (1 790 000 000, 0) | 171 840 000 000 000 |
| 96 000 | (1 790 000 000, 10 416) | 171 840 000 000 000 |
| 96 000 | (1 790 000 000, 10 417) | 171 840 000 000 001 |
| 96 000 | (1 790 000 000, 500 000 000) | 171 840 000 048 000 |
| 96 000 | (1 790 000 000, 999 999 999) | 171 840 000 095 999 |
| 48 000 | (1 790 000 000, 0) | 85 920 000 000 000 |
| 48 000 | (1 790 000 000, 500 000 000) | 85 920 000 024 000 |
| 48 000 | (1 790 000 000, 999 999 999) | 85 920 000 047 999 |

| R | Media time m | instant(m) as (s, ns) |
| ---: | ---: | --- |
| 96 000 | 171 840 000 000 001 | (1 790 000 000, 10 417) |
| 96 000 | 171 840 000 048 001 | (1 790 000 000, 500 010 417) |
| 96 000 | 171 840 000 095 999 | (1 790 000 000, 999 989 584) |
| 48 000 | 85 920 000 000 001 | (1 790 000 000, 20 834) |
| 48 000 | 85 920 000 047 999 | (1 790 000 000, 999 979 167) |

Informative: because media time counts from the PTP epoch, its low 32 bits equal an RTP timestamp with zero offset at the same rate. A Qubit IO role can use this to make AES67 or ST 2110-30 timestamps without re-timing. The 90 kHz RTP clock of video flows also follows from media time; it is normative (section 2.5).

### 2.4 Alignment

**[TIME-03]** Every media timestamp of a flow MUST be a multiple of the flow's period N: the packet time of an audio flow, or the DMX tick of a DMX flow (2208 samples at 96 kHz, 1104 at 48 kHz). Packet k of an audio flow holds samples k × N to k × N + N − 1. Packet k of a DMX flow holds the data of tick k, which starts at media time k × N. Video packets carry RTP timestamps, not media timestamps (section 2.5).

**[TIME-04]** A commit media time T ([05-authority-and-routing.md](05-authority-and-routing.md), staged commit) MUST be a multiple of 24 samples. 24 is a multiple of every packet time, so T is on a packet boundary for every audio flow. T need not be on a DMX tick or on a video frame start. A DMX layout change applies from the first tick at or after T. A video flow change applies from the first frame start at or after T: the first frame k with t_f(k) ≥ T (section 2.5, [01-wire-format.md](01-wire-format.md) WIRE-23 and WIRE-36).

### 2.5 Video frames and the RTP clock

A video flow uses an RTP clock of 90 kHz. The SMPTE epoch is the PTP epoch (SMPTE ST 2059-1), and ST 2110-10 sets the offset of the RTP clock at the epoch to zero. So the RTP clock follows from media time with no offset.

**[TIME-55]** The RTP clock at media time m is:

```text
rtp(m) = ⌊m × 90 000 / R⌋ mod 2^32

R = 96 000:  rtp(m) = ⌊(15 × m) / 16⌋ mod 2^32
R = 48 000:  rtp(m) = ⌊(15 × m) / 8⌋ mod 2^32
```

A video stream with frame rate num / den Hz (`video-format` key 3) has a frame period of den / num seconds. Frames are numbered by frame index k from the epoch: frame k starts at PTP time exactly k × den / num seconds. The media time of frame k (its frame start, the first sample that starts at or after that time) and its RTP timestamp are:

```text
t_f(k)   = ⌈k × den × R / num⌉
rtp_v(k) = ⌊k × den × 90 000 / num⌋ mod 2^32
```

Implementations MUST compute t_f(k) and rtp_v(k) from k with these formulas, in exact integer arithmetic. The products can exceed 64 bits; 128-bit intermediates are enough. rtp_v(k) need not equal rtp(t_f(k)), because a frame start need not be on a sample: a 59.94 Hz frame is 1601.6 samples at 96 kHz and 800.8 samples at 48 kHz. The packets of frame k carry rtp_v(k).

Examples. k is the first frame that starts at or after PTP time (1 790 000 000, 0):

| R | Frame rate | k | t_f(k) | rtp_v(k) | rtp(t_f(k)) |
| ---: | --- | ---: | ---: | ---: | ---: |
| 96 000 | 60 / 1 | 107 400 000 000 | 171 840 000 000 000 | 71 694 336 | 71 694 336 |
| 96 000 | 60 000 / 1001 | 107 292 707 293 | 171 840 000 000 469 | 71 694 775 | 71 694 775 |
| 48 000 | 60 000 / 1001 | 107 292 707 293 | 85 920 000 000 235 | 71 694 775 | 71 694 776 |
| 48 000 | 60 000 / 1001 | 3 | 2403 | 4504 | 4505 |

**[TIME-56]** A video receiver MUST find the frame k of a packet from its RTP timestamp r: k is the frame index, at the flow's frame rate, with rtp_v(k) = r whose start t_f(k) is nearest to the media time of the packet's arrival, among the frames that start within 2^31 / 90 000 s (about 6.6 hours) of the arrival. If there is no such frame, the packet is invalid ([01-wire-format.md](01-wire-format.md) WIRE-37 step 4). The RTP clock wraps every 2^32 / 90 000 s (about 13.3 hours), so k is unique.

## 3. Sample rate

**[TIME-05]** A system has one sample rate, 48 000 or 96 000 Hz. The device that creates the system sets it ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)). Each device receives it at adoption and stores it. In v0 the rate is fixed for the life of the system. To change the rate, the operator creates a new system.

**[TIME-06]** A device MUST NOT send or present media at any rate other than the system rate. A device whose capabilities do not list the system rate cannot join the system.

**[TIME-07]** The samples that a device hands to and takes from its network engine MUST advance at exactly one sample per media time step, as defined by the device's PTP clock. A device with converters SHOULD clock them from its PTP clock, so it needs no sample rate conversion. A device MAY use sample rate conversion between Tunnel and a local clock domain. How it does this is outside this specification.

## 4. Tunnel PTP profile

The Tunnel PTP profile is a profile of IEEE 1588-2019. Clause references are to that standard.

| Attribute | Tunnel value |
| --- | --- |
| profileIdentifier | `0A-54-4E-00-01-00` (development placeholder, see section 6) |
| Transport | UDP/IPv4 (Annex C). Event port 319, general port 320. |
| Multicast group | 224.0.1.129 for Announce, Sync and Follow_Up |
| Delay mechanism | End-to-end (E2E). Delay_Req and Delay_Resp are unicast. |
| domainNumber | The system's PTP domain. Default 84. Range 0 to 127. |
| sdoId | `0x000` (majorSdoId 0, minorSdoId 0) |
| versionPTP, minorVersionPTP | 2, 1 |
| BMCA | Default BMCA (clause 9.3), with inputs filtered by the Tunnel Announce TLV (section 6) |
| FOREIGN_MASTER_TIME_WINDOW, FOREIGN_MASTER_THRESHOLD | 4 announce intervals, 2 Announce messages |
| logSyncInterval | −3 (8 per second) |
| logAnnounceInterval | −2 (4 per second) |
| announceReceiptTimeout | 3 (750 ms) |
| logMinDelayReqInterval | −3 (at most 8 per second per follower) |
| One-step or two-step | Masters use either. Followers support both. |
| Clock types | Ordinary clocks only. E2E transparent clocks MAY be in the path. |
| Timescale | PTP (TAI). ptpTimescale = TRUE. |
| timeSource | `0xA0` (INTERNAL_OSCILLATOR) |
| DSCP | The system's PTP DSCP, default 46 (EF), on event and general messages |
| IPv4 TTL | Multicast: the system's PTP TTL, default 1. Unicast: 64. |
| Management and Signaling messages | Not used |

**[TIME-08]** Every adopted device MUST implement the Tunnel PTP profile as given in the table above, on each path that it uses.

**[TIME-09]** A follower MUST send Delay_Req by unicast to the IPv4 address from which it receives the master's Sync messages on that path. A master MUST answer each Delay_Req with a unicast Delay_Resp. A master MAY ignore multicast Delay_Req messages. A follower SHOULD send Delay_Req on each port at random intervals, uniformly distributed from the minimum interval (2^logMinDelayReqInterval s, 125 ms) to twice the minimum (250 ms). This differs from the spacing of clause 9.5.11.2, whose mean equals the minimum: here no interval is shorter than the minimum, and the spacing is still random.

**[TIME-53]** A master SHOULD send each Sync at a random delay after its point on a fixed grid of Sync intervals (2^logSyncInterval s, 125 ms). The delay is uniformly distributed from 0 to 1 ms, and each Sync gets a new delay. The grid does not move: the mean interval stays 125 ms, and each interval is from 124 ms to 126 ms. Reason: a host-class follower can get the receive timestamp of a Sync only when its network driver polls the receive queue (for example Linux NAPI with `gro_flush_timeout`). When the poll grid keeps its phase against the Sync grid for seconds, many consecutive Syncs wait for the same time. The offset filter then finds no Sync without a wait, and the follower's clock falls behind the master by up to one poll period. The random delay makes the wait of each Sync independent. The originTimestamp or the Follow_Up gives the real send time, so the delay does not change accuracy.

**[TIME-10]** A host-class master MUST use two-step Sync. A hardware-class master MAY use one-step or two-step Sync.

**[TIME-11]** Devices MUST apply the correctionField of Sync, Follow_Up and Delay_Resp messages as clause 11.3 requires, so that E2E transparent clocks improve accuracy.

**[TIME-12]** Every adopted device MUST join 224.0.1.129 on each path interface, so that switches with IGMP snooping forward PTP to it.

**[TIME-13]** Devices MUST ignore PTP Management and Signaling messages. They are not authenticated.

**[TIME-14]** A device MUST send Announce, Sync and Follow_Up messages only in the claiming and master states (section 7). A follower is never a boundary clock and never forwards time.

**[TIME-15]** An unadopted device MUST NOT run the Tunnel PTP profile. It has no system key, so it cannot check the Tunnel Announce TLV.

The PTP domain comes from system creation or adoption (`adopt-secret` key 3) and is fixed for the life of the system. The PTP DSCP and the PTP multicast TTL are `system-config` keys 3 and 6 ([08-network.md](08-network.md), section 3). All devices store them.

## 5. Clock data set and priorities

The master writes priority1 and priority2. BMCA then elects the master with no separate election protocol.

| Device role | priority1 | clockClass | clockAccuracy | offsetScaledLogVariance | priority2 |
| --- | ---: | ---: | --- | --- | --- |
| Active master | 1 | 248 | `0x22` hardware class, `0x27` host class | `0xFFFF` | Stored fallback priority |
| Backup master | 2 | 248 | as above | `0xFFFF` | Stored fallback priority |
| Other master-capable device | 128 | 248 | as above | `0xFFFF` | Stored fallback priority |
| Device that is not master-capable | 255 | 255 (slaveOnly) | `0xFE` | `0xFFFF` | Stored value (never announced) |

BMCA compares priority1, then clockClass, then clockAccuracy, then offsetScaledLogVariance, then priority2, then clockIdentity (the device ID, lower wins). So, with no master and no backup present, BMCA prefers a hardware-class device (`0x22` is better than `0x27`), then the lower priority2, then the lower device ID.

**[TIME-16]** A device MUST use the data set values in the table for its role. Its latency class is capabilities key 0, and whether it is master-capable is capabilities key 1 ([cddl/common.cddl](cddl/common.cddl)).

**[TIME-17]** A master-capable device MUST accept priority1 values 1, 2 and 128 from a committed transaction ([05-authority-and-routing.md](05-authority-and-routing.md)), and MUST reject a Stage with any other priority1 value with `CAPABILITY`. A device that is not master-capable MUST reject a Stage whose priority1 is not 255 with `CAPABILITY`, and MUST accept any priority2. priority2 is 0 to 255. Its default is 128. The master sets it at adoption and by transaction.

**[TIME-18]** Apart from transactions, only the clock state machine changes priority1: section 7.4 rows 2, 5, 15, 16 and 17, the boot rule of TIME-19 and the listen rule of TIME-26. The device stores each change.

**[TIME-19]** A device MUST store its clock role (priority1 and priority2), the system settings and its stored epoch E_s in non-volatile memory, and restore them at boot ([05-authority-and-routing.md](05-authority-and-routing.md) ROUTE-30, [09-device-profiles.md](09-device-profiles.md) persistence). Exception: a stored priority1 of 1 is restored as 128, and the device stores 128. A device that is not master-capable always uses priority1 = 255.

So a restarted device never takes the master role back with a stale priority1 of 1, when its clock does not yet carry system time and another device may already be master. A backup keeps priority1 = 2 across a restart, so a takeover after a backup restart still has no dropout. After a power cycle of the whole system, the backup wins BMCA if there is one. Otherwise BMCA picks by latency class, then priority2, then device ID.

## 6. Tunnel Announce TLV

Every Announce from a Tunnel device carries one Tunnel TLV. The TLV binds the Announce to one system, carries the sender's epoch and control addresses, and authenticates the Announce with the system key. Devices ignore Announce messages without a valid TLV for their system, so foreign or stray masters never take part in the election.

### 6.1 Layout

The TLV is an ORGANIZATION_EXTENSION_DO_NOT_PROPAGATE TLV (clause 14.3). Offsets are from the start of the TLV. n is the number of control addresses, 1 or 2.

| Offset | Size | Field | Value |
| ---: | ---: | --- | --- |
| 0 | 2 | tlvType | `0x8000` (ORGANIZATION_EXTENSION_DO_NOT_PROPAGATE) |
| 2 | 2 | lengthField | 44 + 6 × n (50 or 56) |
| 4 | 3 | organizationId | `0A 54 4E` (development placeholder) |
| 7 | 3 | organizationSubType | `00 00 01` (Tunnel Announce TLV, version 0) |
| 10 | 16 | systemId | The system ID |
| 26 | 4 | epoch | The sender's epoch, unsigned 32-bit |
| 30 | 1 | flags | Bit 0: established (1 in the master state, 0 in the claiming state). Bits 1 to 7: 0 on send. Receivers ignore them. |
| 31 | 1 | addressCount | n |
| 32 | 6 × n | controlAddress[n] | Each: IPv4 address (4 bytes), UDP port (2 bytes). Entry 0 is path A. Entry 1, if present, is path B. |
| 32 + 6 × n | 16 | hmac | Authentication tag |

The organizationId `0A-54-4E` is a placeholder in the IEEE CID space. It MUST be replaced with a registered Quanta CID before release. The profileIdentifier in section 4 uses the same placeholder.

### 6.2 HMAC

**[TIME-20]** The sender MUST compute the tag as the first 16 bytes of HMAC-SHA256(system key, M). M is the whole PTP message, bytes 0 to messageLength − 1, with two changes: the correctionField (header bytes 8 to 15) is set to zero, and the hmac field is set to zero. The receiver MUST compute the tag the same way and compare it in constant time. UDP payload bytes after messageLength are not part of the message: the receiver ignores them, and they are not in M.

### 6.3 Sending

**[TIME-21]** Every Announce that a Tunnel device sends MUST carry exactly one Tunnel TLV, and it MUST be the last TLV of the message. The Announce fields MUST be:

| Field | Value |
| --- | --- |
| Header flagField | ptpTimescale = 1. currentUtcOffsetValid = 1 only if the master has a reliable UTC offset. Other flags 0. |
| Header logMessageInterval | −2 (`0xFE`) |
| Header controlField | `0x05` |
| originTimestamp | The sender's PTP time when it sends the message |
| currentUtcOffset | The TAI − UTC offset (37 s in 2026) if known, else 0 |
| grandmasterPriority1, grandmasterClockQuality, grandmasterPriority2 | The sender's own values (section 5) |
| grandmasterIdentity | The sender's device ID |
| stepsRemoved | 0 |
| timeSource | `0xA0` |

Tunnel does not use UTC. The UTC fields are for information only.

### 6.4 Validation

**[TIME-22]** A device MUST treat an Announce as a **valid Tunnel Announce** only if all of these are true:

1. versionPTP is 2, sdoId is `0x000`, and domainNumber is the system's PTP domain.
2. It has exactly one TLV with tlvType `0x8000`, organizationId `0A 54 4E` and organizationSubType `00 00 01`, and that TLV is the last TLV.
3. addressCount is 1 or 2, and lengthField is 44 + 6 × addressCount.
4. systemId is the device's system ID.
5. The hmac verifies with the device's system key.
6. sourcePortIdentity.clockIdentity equals grandmasterIdentity, and stepsRemoved is 0.
7. sourcePortIdentity.clockIdentity is not the device's own device ID.
8. The TLV epoch is at least the reference epoch. In the acquiring, locked and holdover states the reference epoch is the epoch in the parent's last valid Announce. In the master state it is E_m. In other states, or after the parent's Announce records have expired, there is no reference epoch and check 8 passes.

**[TIME-23]** A device MUST ignore every Announce that is not a valid Tunnel Announce. It MUST NOT enter it in its foreign master records, use it in BMCA, or take an epoch from it. A master MUST count, by source clockIdentity, the Announce messages with versionPTP 2 and the system's domainNumber that fail the sdoId test of check 1 or any of checks 2 to 6, for the preflight check ([08-network.md](08-network.md), section 10, PF-2). An Announce with another versionPTP cannot be decoded, and one with another domainNumber belongs to another PTP domain, so the master does not count them.

Check 8 makes the higher epoch win. A follower never leaves its master for a master with a lower epoch, and a master never yields to one, so a stale master cannot take followers back, even for a moment. A device with no parent accepts any epoch. It can then follow a master whose epoch is lower than an epoch that the device saw or accepted before. That master moves to a higher epoch when it learns of one: from a claimer's Announce (section 7.4, row 19), or from the device's Register, Status or `STALE_EPOCH` error, which carry the device's accepted epoch ([05-authority-and-routing.md](05-authority-and-routing.md), ROUTE-09 and ROUTE-12).

**[TIME-24]** For each valid Tunnel Announce, a device MUST set E_s = max(E_s, epoch from the TLV) and store E_s. E_s never decreases while the device is adopted.

A follower accepts Sync, Follow_Up and Delay_Resp messages only from its parent's sourcePortIdentity, as clause 9 requires. These messages are not authenticated in v0.

## 7. Clock state machine

This state machine runs on every adopted device. It is written for a sans-IO implementation: inputs are received messages, timer expiries and local commands; outputs are messages to send, clock actions and state changes.

### 7.1 States

| State | Meaning | 1588 port state | Sends Announce and Sync | Reported in Status |
| --- | --- | --- | --- | --- |
| off | Not adopted. No PTP. | DISABLED | No | Not reported |
| listening | After boot or link-up. Listens before it may claim. | LISTENING | No | `listening` |
| acquiring | Follows a parent. Offset not yet within bound A. | UNCALIBRATED or SLAVE | No | `acquiring` |
| locked | Follows a parent. Offset within bound A. | SLAVE | No | `locked` |
| holdover | Lost the parent's Sync. Free-runs at the last frequency. | SLAVE or LISTENING | No | `holdover` |
| claiming | PTP master. Waits T_settle before it takes authority. | MASTER | Yes, established = 0 | `claiming` |
| master | PTP master and Tunnel master. | MASTER | Yes, established = 1 (not for T_listen after a link-up, row 4a) | `master` |

### 7.2 Variables

| Variable | Stored | Meaning |
| --- | --- | --- |
| priority1 | Yes | Section 5. At boot, a stored 1 becomes 128 (TIME-19). |
| priority2 | Yes | Section 5 |
| E_s | Yes | Highest epoch seen in a valid Tunnel Announce, or used as master. 05 also keeps E_acc, the highest epoch of a master that the device accepted. E_s ≥ E_acc. |
| E_m | No | The device's own epoch while it is master |
| parent | No | sourcePortIdentity of the selected master, and the path it is selected on (the parent port, [03-redundancy.md](03-redundancy.md) AB-19). "F ≠ parent" in row 8 compares sourcePortIdentity only, so a change of parent port is not a row 8 event. |
| time_valid | No | True when the clock carries system time: it was set from a master of the system, or the device claimed. False at boot and after release. |
| offset_f | No | The servo's filtered offset from the parent, local time minus parent time. The filter MUST reject single delayed Syncs, and single delayed Delay_Req and Delay_Resp messages when it uses them ([TIME-54]). It MUST also compensate each sample for the phase that the servo applied after it and for the frequency error over the window, else the result lags by up to n Sync intervals of residual frequency error. For example: move each of the last n ≥ 8 samples to the time of the latest Sync, with the applied phase and the drift measured over the window, then take the sample with the smallest t2 − t1. The mean path delay that the offset subtracts MUST be filtered the same way, so that it sits as far above the delay floor as the chosen sample: for example, the smallest of the last 32 delay measurements. When the offset also uses the Delay_Req direction ([TIME-54]), "the chosen sample" is the chosen sample of the direction with the larger weight. A mean or median of the delays reads about 0.39 × J low under symmetric uniform jitter J, which breaks the host-class bound at 250 µs of jitter. The filter windows are cleared when the parent or the parent port changes, when the clock steps, and when the device enters holdover. "Full" means the Sync window holds at least 8 Syncs. |
| good_count, bad_count | No | Consecutive Sync results within or outside bound A |

**[TIME-54]** A host-class follower SHOULD also get an offset from the Delay_Req direction, and combine the two directions by their spread. Reason: a host stamps received messages late by a one-sided delay, for example the NAPI deferral of [TIME-53]. With several independent delays on one path (the master's send, the follower's poll), samples near the delay floor are rare. The smallest t2 − t1 of 12 Syncs then sits 60 to 90 µs above the floor, and an offset from the Syncs alone holds the follower that far behind the master. The early slack of a flow (TIME-45) is only N samples. A follower that does this:

- Takes the Sync estimate as section 7.2 says: the chosen Sync less the mean path delay.
- Takes the Delay_Req estimate: the mean path delay less the smallest t4 − t3 − correction of the last n ≥ 8 Delay_Req exchanges. It MUST move each exchange to the time of the latest Sync as it moves the Syncs. t4 − t3 falls as the offset rises.
- Uses the Sync estimate alone until both windows hold 8 samples, and while the Delay_Req window is not fresh. It MUST drop each exchange older than a bounded age at the latest Sync, for example 3 s. It MUST clear the Delay_Req window and the weights when no exchange is newer than a timeout, for example 1 s, or when fewer than 8 exchanges remain, and then needs 8 new exchanges. Reason: an exchange is moved to the latest Sync with the servo's own frequency estimate. While Delay_Resp messages are lost and Sync goes on, an old exchange carries that estimate, not the clock, and a frequency change of the oscillator goes unseen.
- MUST NOT be locked while it uses the Sync estimate alone (rows 10 and 11b). The Sync estimate keeps the clock rate, but it has the error that this rule removes: in a simulation of the board's delays it held the follower up to 192 µs off while Delay_Resp messages were sparse. One exception: after a change of the parent port ([03-redundancy.md](03-redundancy.md) AB-19) the windows fill again, and a locked follower stays locked on the Sync estimate until 3 s after the first change since its offset last used both directions on a current delay floor. A further change MUST NOT extend that time. Reason: ports that change every second would otherwise keep the follower locked on the Sync estimate without end.
- Sets offset_f to the weighted mean of the two estimates. The weight of each estimate MUST rise with the spread of the other direction, and MUST NOT rise with its own. For example: weight each estimate by the mean squared spread of the other direction, where the spread of a window is the median of its moved delays less their smallest. Under equal jitter both estimates get the same weight, and the mean path delay cancels. Under one-sided jitter the direction without it gets almost all the weight.
- MUST keep one delayed Sync, Delay_Req or Delay_Resp from changing the weights by more than a small part. For example: average the squared spreads over 64 Syncs.
- MUST filter the mean path delay as section 7.2 says. Under one-sided jitter the chosen Delay_Req sits near the delay floor, so the mean path delay must too, and the delay window is long: for example, the smallest of the last 1024 delay measurements.
- MUST NOT keep a delay floor that no longer holds in that long window:
  - It MUST drop a negative mean path delay. Such a measurement comes from an exchange whose Sync and Delay_Resp belong to two master timelines (a time jump between t1 and t4).
  - It MUST clear the delay window when the clock steps and when the device enters holdover.
  - It MUST age the window by exchanges, also while it adds no measurement that is compensated for the change of the offset (acquisition). It MUST also drop each measurement after a bounded time, however few exchanges arrive, for example 200 s.
  - It MUST compare the compensated measurements with the floor itself, not with a statistic that follows the new measurements: a running median follows a slow rise. A measurement close to the floor confirms it, for example within 60 µs. A floor without a confirmation for a bounded time, for example 30 s, is not current, and the follower MUST NOT be locked on it (rows 10 and 11b). Nor is a window without a measurement: at the start, and after the bounded age dropped every measurement. So after a loss of Delay_Resp messages the follower locks again only on fresh evidence.
  - It MUST find a rise of the delay floor, then restart the window from the measurements that show the rise and leave the locked state (row 11a). For example: 48 measurements in a row more than bound A above the floor, or the timeout above with at least 8 measurements and no confirmation. One delayed exchange, or a rise for a few seconds, MUST NOT do this. A restarted floor, and a floor that an empty window builds, is current once enough measurements set it, for example 128, because under jitter the smallest of a few sits far above the floor. A floor that an empty window builds MAY also be current once a few in a row lie close to it, for example 8 within 10 µs. A restarted floor MUST NOT use that shortcut: a quiet one-sided delay of 15 to 20 s would then qualify in 1 to 2 s and hold the follower far off while it reports locked. Without this, a clean Sync direction and the old floor move the follower behind the master by the whole rise, while it reports locked for minutes. A floor that falls is the new minimum at once.

The weights see only random delays. A delay that is the same for every Sync, for example a NAPI poll at a fixed phase, shows no spread and looks like path asymmetry; the Sync dither of [TIME-53] makes it random. A hardware-class device has precise timestamps and does not need this rule.

### 7.3 Timers and bounds

| Name | Value | Use |
| --- | --- | --- |
| T_listen | 1000 ms (announceReceiptTimeout × announce interval + 250 ms) | Listen before claim |
| T_announce_rx | 750 ms (announceReceiptTimeout × announce interval) | Announce receipt timeout (clause 9.2.6.12) |
| T_sync_rx | 375 ms (3 Sync intervals) | Sync receipt timeout, enters holdover |
| T_settle | 1000 ms (4 announce intervals) | Claiming to master |
| A | Hardware class: 0.5 µs with transparent clocks, 5 µs without. Host class: 100 µs | Accuracy bound (section 8) |
| S | Hardware class: 10 µs with transparent clocks, 50 µs without. Host class: 1 ms | Step threshold (section 8) |

"BMCA" below means the state decision event of clause 9.2.6.8, run over valid Tunnel Announce messages only. "Selects F" means BMCA recommends the SLAVE state with F as parent. "Recommends own clock" means BMCA recommends the MASTER state.

Foreign master records:

- A port keeps one record per foreign master. The record expires T_announce_rx after the last valid Tunnel Announce from that master on that port.
- A foreign master is qualified when the port received at least FOREIGN_MASTER_THRESHOLD (2) distinct valid Tunnel Announce messages from it within FOREIGN_MASTER_TIME_WINDOW (1 s). BMCA uses qualified foreign masters.
- The current parent is a BMCA candidate while it has a record, also when it is not yet qualified. Rows 17 to 19 act on one valid Announce, so after row 17 the new parent can have one Announce only. Without this rule, BMCA would recommend own clock and row 13 would claim.
- "The parent's Announce records have expired" (TIME-22 check 8, [05](05-authority-and-routing.md) ROUTE-09) means that no port has a record for the parent ([03-redundancy.md](03-redundancy.md) AB-18).

### 7.4 Transitions

| Row | From | Event | Condition | Actions | To |
| ---: | --- | --- | --- | --- | --- |
| 1 | off | Adoption completes ([06](06-discovery-and-adoption.md)) | | Start T_listen | listening |
| 2 | off | Create system ([06](06-discovery-and-adoption.md)) | Master-capable | E_s := 1. E_m := 1. priority1 := 1, stored. Set the clock from the local real-time clock (as TAI). time_valid := true. Start authority. | master |
| 3 | any except off | Release ([06](06-discovery-and-adoption.md)) | | Stop PTP. time_valid := false. | off |
| 4 | power-on, or any state except off and master | Boot with a stored system key, or link-up (at least one path up after all paths were down) | | If claiming: stop sending Announce and Sync. Start T_listen. | listening |
| 4a | master | Link-up (at least one path up after all paths were down) | | Stop sending Announce and Sync. Keep authority and E_m. Start T_listen. | master |
| 4b | master | T_listen of row 4a expires | | Send Announce and Sync again, with the same E_m. | master |
| 5 | listening | BMCA selects F | | If priority1 = 1: priority1 := 128, stored. parent := F. | acquiring |
| 6 | listening | T_listen expires | Master-capable, and BMCA recommends own clock | If not time_valid: set the clock from the local real-time clock, time_valid := true. Start T_settle. | claiming |
| 7 | listening | T_listen expires | Not master-capable | None. Keep listening. | listening |
| 8 | acquiring, locked, holdover | BMCA selects F ≠ parent | | parent := F. good_count := 0. | acquiring |
| 9 | acquiring, holdover | Sync from parent | Not time_valid, or the window is full and \|offset_f\| > S | Step the clock by offset_f. time_valid := true. Restart media (TIME-36). good_count := 0. | acquiring |
| 10 | acquiring, holdover | Sync from parent | Otherwise | Slew. good_count := good_count + 1 if the window is full, \|offset_f\| ≤ A and, for a follower that applies TIME-54, offset_f uses both directions, else 0. | acquiring, or locked when good_count ≥ 8 and, for a follower that applies TIME-54, its delay floor is current |
| 11 | locked | Sync from parent | | Slew. bad_count := bad_count + 1 if \|offset_f\| > A, else 0. If \|offset_f\| > S on 8 consecutive Syncs, act as row 9. | locked, or acquiring when bad_count = 8 |
| 11a | acquiring, locked | Delay_Resp from parent | A follower that applies TIME-54 finds that the delay floor rose | good_count := 0. | acquiring |
| 11b | locked | Sync from parent | A follower that applies TIME-54 uses the Sync estimate alone (except for the time that TIME-54 allows after a change of the parent port), or its delay floor is not current | good_count := 0. Then act as row 9 or 10. | acquiring |
| 12 | acquiring, locked | T_sync_rx expires | | Hold the last frequency correction (see the notes). | holdover |
| 13 | acquiring, locked, holdover | BMCA recommends own clock | Master-capable | Start T_settle. | claiming |
| 14 | claiming | BMCA selects F | | Stop sending Announce and Sync. parent := F. good_count := 0. | acquiring |
| 15 | claiming | T_settle expires | | E_m := E_s + 1. E_s := E_m, stored. priority1 := 1, stored. Set established. Start authority ([05](05-authority-and-routing.md)). | master |
| 16 | master | BMCA selects F | | Stop authority. If priority1 = 1: priority1 := 128, stored. parent := F. good_count := 0. | acquiring |
| 17 | master | Valid Tunnel Announce from F | F is established and F's epoch > E_m | Stop authority. If priority1 = 1: priority1 := 128, stored. parent := F. good_count := 0. | acquiring |
| 18 | master | Valid Tunnel Announce from F | F is established, F's epoch = E_m, and BMCA still recommends own clock | E_m := E_s + 1. E_s := E_m, stored. Restart the rebuild ([05](05-authority-and-routing.md)). | master |
| 19 | master | Valid Tunnel Announce from F | F is claiming and F's epoch > E_m | E_m := E_s + 1. E_s := E_m, stored. Restart the rebuild ([05](05-authority-and-routing.md)). | master |

Notes:

- Row 13 covers two cases. After a master loss, T_announce_rx expires with no qualified valid Announce. In a handover, a transaction sets this device's priority1 to 1 and the old master's to 2 ([05](05-authority-and-routing.md) ROUTE-19), so this device's own data set becomes the best.
- A device that is not master-capable never claims. When T_announce_rx expires it stays in holdover (or listening) until a master appears.
- Row 17: a master that hears an established master with a higher epoch steps down. Row 18: two established masters with the same epoch (a split where both parts elected from the same epoch): the BMCA winner moves to a new epoch, so the other part's devices accept it. Row 19: a claimer that has seen a higher epoch than the master (for example, a device from the other part of a split): the master moves above it, so followers keep the master.
- A master that hears a claimer with an epoch equal to or lower than its own does nothing. BMCA makes the claimer follow, because the master has priority1 = 1.
- 05 may raise E_m again while the new master rebuilds, if it reads a higher epoch from a device.
- Row 18 can fire on the first Announce of the other master, before it is qualified. Then both masters can move to a new epoch, and the survivor can move up more than one epoch before BMCA makes the other follow (row 16). Exactly one master still remains.
- "The last frequency correction" (row 12, TIME-35, TIME-49) is the servo's frequency estimate (its integral term). It does not include the proportional phase term of the last servo output, because that term would make the clock drift.

**[TIME-25]** Every adopted device MUST implement the transitions in section 7.4 with the timer values in section 7.3.

**[TIME-51]** While every link of a device is down, rows 6, 13 and 15 MUST NOT fire. A device in the claiming or master state stays in it until link-up, and row 4 (claiming) or row 4a (master) then applies. A device that hears nothing because its links are down MUST NOT claim and take a new epoch: it would store that epoch as E_acc (ROUTE-11), and later force the real master to a new epoch and a rebuild.

**[TIME-52]** Epoch 2^32 − 1 is the last epoch. A device MUST NOT take an epoch above it, and MUST NOT wrap. When the new epoch would be above 2^32 − 1: row 15 does not fire (the device stays claiming, with no authority), rows 18 and 19 do not change E_m, and the master does not raise its epoch for ROUTE-12 ([05](05-authority-and-routing.md)). A system that reaches this epoch gets no new master; the operator creates a new system ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)). In practice only a holder of the system key can push the epoch this far.

**[TIME-26]** Listen before claim: after boot or link-up, a device MUST NOT send Announce until T_listen has expired with no valid Tunnel Announce selected by BMCA. If, in the listening state, it receives a valid Tunnel Announce with established = 1 from another device while its priority1 is 1 (possible after link-up), it MUST set priority1 to 128, and store it, before BMCA uses that Announce. So it never takes over from an established master with a stale priority1 of 1. Other priority1 values stay as they are.

**[TIME-27]** A device in the claiming state MUST send its stored E_s as the TLV epoch with established = 0. It MUST NOT act as Tunnel master (send control commands) until it enters the master state.

**[TIME-28]** A device in the master state MUST send E_m as the TLV epoch with established = 1.

**[TIME-29]** A device that leaves the master state MUST stop acting as Tunnel master before it sends any further control message.

**[TIME-30]** Status reports the clock state (`status` key 2, table in section 7.1) and the offset from the master (`status` key 3): the value of offset_f with the largest magnitude in the Status interval, in nanoseconds, signed, local time minus master time. A device in the claiming or master state reports 0.

## 8. Accuracy per latency class

| Latency class | PTP timestamps | Accuracy bound A (absolute offset from the grandmaster) | Step threshold S |
| --- | --- | --- | --- |
| hardware, with transparent clocks | In the MAC or PHY, for PTP event messages, on send and receive | 0.5 µs | 10 µs |
| hardware, without transparent clocks | As above | 5 µs | 50 µs |
| host | In software. Kernel timestamps where the OS gives them. | 100 µs | 1 ms |

"With transparent clocks" means `system-config` key 7 is true: every switch on the system's paths is an E2E transparent clock, or the paths are direct cables. Otherwise queueing in the switches adds error to each Sync and Delay_Req, so the bound is wider. Two hardware-class devices are within 2 × A of each other: 1 µs or 10 µs. This is the clock error term e_clk in the latency budget ([08-network.md](08-network.md), section 6).

**[TIME-31]** A hardware-class device MUST timestamp PTP event messages in hardware on send and receive.

**[TIME-32]** While locked, a device MUST keep its absolute offset from the grandmaster within its class's bound A, when the grandmaster is hardware class and the network meets [08-network.md](08-network.md). A device MUST track a master whose frequency differs from its own nominal frequency by up to ±200 ppm.

**[TIME-33]** When the grandmaster is host class, only the host-class bound applies to every device. The master MUST then build every flow as host class ([05-authority-and-routing.md](05-authority-and-routing.md), flow building).

**[TIME-34]** A follower MUST step its clock only as rows 9 and 11 of section 7.4 say: when it is not time_valid, or when the absolute value of offset_f is greater than S over a full window (acquiring, holdover) or on 8 consecutive Syncs (locked). Otherwise it MUST slew. One delayed Sync never steps the clock.

**[TIME-35]** A master MUST NOT step or slew its clock while it is in the claiming or master state. It free-runs at its last frequency correction, or at its nominal frequency if it was never a follower. It MUST NOT follow any other time source (NTP, operating system clock changes) in these states.

**[TIME-36]** When a device steps its clock, it MUST discard its buffered RX samples, present zeros until packets of the new timeline arrive, and restart each TX flow at the next packet boundary of the new timeline. Receivers of its flows see a jump in media timestamps and count the gap as lost. The stepping device itself MUST NOT count the slots of its own step as lost: for each RX flow, it restarts lost counting (TIME-47) at the next accepted packet. It keeps its cumulative counters.

**[TIME-37]** A device MUST NOT send media, and MUST present zeros, while time_valid is false. While time_valid is true, it sends and presents media in every state except off.

> **Proposed amendment (protected flows, not in force).** Exception: while time_valid is true, a sender sends no packet of a protected TX half that holds a sample that its app marked as not rendered ([03-redundancy.md](03-redundancy.md) AB-25).

## 9. Media timing

Sections 9.1 to 9.4 define the media timing of audio flows. They apply to DMX flows too, with N the DMX tick and a slot one tick, except where section 9.5 says otherwise. Video flows follow section 9.6 instead.

### 9.1 Sender timestamp rule

**[TIME-38]** The media time of a sample is the media time at which the sender's PTP-locked sample clock hands that sample to the network engine (the send handoff). Exception: a host-class sender hands off one block of B samples at the start of each cycle c ([09-device-profiles.md](09-device-profiles.md) section 4.6, PROF-38 step 4); their media times are c to c + B − 1. Consecutive samples of a source channel have consecutive media times. The media timestamp of a packet is the media time of its first sample.

**[TIME-39]** A sender MUST send the packet that holds samples t to t + N − 1 as soon as sample t + N − 1 has reached its handoff. A hardware-class sender MUST NOT add more delay than its fixed processing time. A host-class sender SHOULD send the packet with as little delay as its scheduler allows. For a host-class sender, sample t + N − 1 reaches its handoff at the start of the cycle that holds it, so the packet MAY leave before instant(t + N − 1).

> **Proposed amendment (protected flows, not in force).** This rule does not apply to a withheld packet of a protected flow ([03-redundancy.md](03-redundancy.md) AB-25).

A host library assigns media times from its own PTP-locked sample counter. If an application delivers audio late, the timestamps do not move: the packet leaves late, and the receiver can count it late.

### 9.2 Presentation time

**[TIME-40]** A receiver MUST hand off the sample with media time t of a flow at instant(t + L), where L is the flow's declared latency (`flow-rx` key 5, in samples). This is the presentation time. Every receiver of a flow uses the same L, so all receivers present the flow in phase.

**[TIME-41]** A commit can change a flow's declared latency from L_old to L_new at commit time T. The receiver MUST present samples with media time before T at t + L_old, and samples at or after T at t + L_new. Presentation never goes back in time. If L_new > L_old, the receiver presents L_new − L_old samples of zeros between the two. If L_new < L_old, it MUST drop the first L_old − L_new samples from T, whose new presentation time is before instant(T + L_old).

### 9.3 Arrival, deadline and margin

**[TIME-42]** The arrival time of a packet is the PTP time of its receive timestamp. Each latency class defines which timestamp: the MAC receive timestamp on a hardware-class device, the most precise OS timestamp on a host-class device ([09-device-profiles.md](09-device-profiles.md), latency classes).

**[TIME-43]** The deadline of a packet with timestamp t0 is instant(t0 + L) − D: the latest arrival time at which the receiver can still hand off the packet's first sample at instant(t0 + L). D is the receiver's fixed internal time from arrival to handoff. [09-device-profiles.md](09-device-profiles.md) gives D per class: for hardware class, a design constant in nanoseconds that the device's profile states (PROF-12); for host class, (L mod B) sample periods, so the deadline is instant(t0 + L − (L mod B)) (PROF-15). A packet is late if its arrival time is after its deadline.

**[TIME-44]** The arrival margin of a packet is its deadline minus its arrival time, in microseconds, signed, rounded down. A late packet has a negative margin. A receiver MUST compute it for every packet that passes steps 1 to 8 of the drop rules ([01-wire-format.md](01-wire-format.md), section 7.2), including late packets and duplicate copies. Status reports the minimum arrival margin per RX flow in each Status interval.

**[TIME-45]** A packet that arrives before instant(t0 − N) is early. The receiver MUST drop it and count it as invalid. A receiver MUST NOT treat a packet that arrives at or after instant(t0 − N) as early. A receiver MUST be able to hold at least L + 2 × N samples per channel of each audio RX flow (DMX: TIME-59). During a layout change at T, the receiver holds samples of the old and the new map at once, so the flow needs max(L_old, L_new) + 2 × max(N_old, N_new) samples per channel. The Stage check of ROUTE-52 (`LIMIT`) uses this value for a put that replaces an RX half.

### 9.4 Late packets, lost packets and concealment

A slot is one packet period of an audio or DMX flow, identified by (flow ID, media timestamp) (README, Terminology). For a video flow, a slot is one frame (section 9.6).

**[TIME-46]** A receiver MUST drop a late packet as a whole, and MUST NOT present any of its samples. It MUST count every late copy as late, also when another copy of the same slot was accepted. A late path B copy then shows that path B alone would miss the deadline ([03-redundancy.md](03-redundancy.md), section 4).

**[TIME-47]** A receiver MUST count a slot as lost when no copy of it has arrived, on time or late, by L samples after its presentation time: at or before instant(t0 + 2 × L) for the slot with timestamp t0. The receiver decides just after that instant. Counting starts at the first accepted packet of the flow (the first by arrival) and stops when the flow is removed. It covers the slots whose timestamps are at or after the timestamp of that first packet. A copy with an earlier timestamp that is accepted later still counts as received. So each slot presented since the first accepted packet is in exactly one of three groups: accepted (counted in received), late only (its copies are counted in late), or lost. A copy that arrives more than L samples after its presentation time is still counted late, and its slot may already be counted lost.

**[TIME-48]** A receiver MUST present zeros for every sample that it does not have at its presentation time. It MAY fade over at most 1 ms at the edges of the gap. It MUST NOT move audio in time to fill a gap.

### 9.5 DMX flows

These rules replace or extend the rules of sections 9.1 to 9.4 for DMX flows. N is the DMX tick. A slot is one tick.

**[TIME-57]** The media timestamp of a DMX packet is the media time t of its tick start, a multiple of the DMX tick (TIME-03). The data of each universe is the source state at the tick start: the last data that the source gave to the network engine at or before the send handoff of media time t. A sender MUST send the packet as soon as media time t reaches its send handoff (for a host-class sender, at the start of the cycle that holds t). It MUST send one packet per DMX flow every tick, also when no data changed ([01-wire-format.md](01-wire-format.md) WIRE-22). TIME-38 and TIME-39 do not apply to DMX flows.

**[TIME-58]** A receiver MUST present the data of tick t, for each flow position p, to every sink universe that the applicable map pairs with p, at instant(t + L). L is the flow's declared latency (`flow-rx` key 5). For every DMX flow it is the system's host-class latency (`system-config` key 1, default 1.5 ms), whatever the flow's class ([05-authority-and-routing.md](05-authority-and-routing.md), latency): a sender sends all its DMX packets at the tick start, and a DMX512 packet takes 22.7 ms on the cable, so the host-class latency costs nothing. Every receiver of a flow uses the same L, so all receivers present the flow in phase. A sink universe keeps the data that was presented to it last until newer data is presented. A receiver MUST NOT present the data of a tick to a sink universe after it has presented the data of a newer tick (a later media timestamp) to it. This rule replaces TIME-40, and the zeros and drops of TIME-41: when a commit changes L at T, ticks before T are presented at t + L_old and ticks at or after T at t + L_new. If L_new > L_old, the sink universes hold their data between the two. If L_new < L_old, a tick before T whose presentation time is not before that of a newer tick is not presented. The same rule applies when a commit moves a sink universe from one flow to another ([01-wire-format.md](01-wire-format.md) WIRE-27).

**[TIME-59]** TIME-45 applies to DMX flows with N the DMX tick: a DMX packet that arrives before instant(t0 − N) is early. Its buffer clause does not apply. Instead, a receiver MUST be able to hold, per universe of each DMX RX flow, the data presented last and the data of up to 2 ticks that are not yet presented. During a layout change at T, it holds this for the universes of the old and the new map at once.

**[TIME-60]** TIME-46 does not apply to DMX flows. A receiver MUST count every late copy of a DMX packet as late. It MUST present the data of a late copy at once if it has accepted or presented no copy of the same tick, and has accepted no copy of a newer tick of the flow. Otherwise it MUST drop the copy. So the newest data wins, also when it is late. A late copy that the receiver presents is still counted late, not received, and it does not make its slot accepted ([03-redundancy.md](03-redundancy.md) AB-09). TIME-58 still applies to it.

**[TIME-61]** TIME-47 applies to DMX flows: a tick for which no copy has arrived by instant(t0 + 2 × L) is lost. TIME-48 does not apply. When a receiver has no data for a tick at its presentation time, it MUST keep the data that it presented last: it never presents zeros and does not fade. The same holds where TIME-36 and TIME-37 present zeros. What a sink does before it has had any data, and after a long loss (for example hold, or a blackout after a timeout), is product policy. Tunnel holds the data and counts the loss.

**[TIME-62]** A device that outputs a sink universe as DMX512 (a gateway) MUST start one DMX512 output packet, at its BREAK, at the presentation time instant(t + L) of every tick t, with the data that is presented at that time. So all gateways of a flow start their output in phase. Data that is presented between two such starts (a late copy) goes out in the next output packet. A full DMX512 packet takes about 22.7 ms on the cable, inside the 23.0 ms tick.

### 9.6 Video frames

Sections 9.1 to 9.4 do not apply to video flows, except TIME-42 (arrival time). A slot of a video flow is one frame, identified by (flow ID, frame index k).

**[TIME-63]** The media time of frame k is its frame start t_f(k) (section 2.5). Frame k is the frame that the source hands to the network engine at the send handoff of t_f(k). Time that the source spends before this handoff, for example to encode, is outside Tunnel. A sender MUST give every packet of frame k the RTP timestamp rtp_v(k). It MUST NOT send a packet of frame k before instant(t_f(k)). It MUST pace the packets of each frame as ST 2110-22 requires (the network compatibility model of ST 2110-21). After a clock step (TIME-36), it restarts each video TX flow at the next frame start of the new timeline.

**[TIME-64]** A receiver MUST present frame k at instant(t_f(k) + L), where L is the flow's declared latency (`flow-rx` key 5): the system's video latency (`system-config` key 10, default 3200 samples at 96 kHz, 1600 at 48 kHz, 33.3 ms). This is the presentation time of frame k. Every receiver of a flow uses the same L, so all receivers present the flow in phase. A frame is complete when the receiver has accepted every packet of it; the RTP sequence numbers, the marker bit and the RFC 9134 payload header show this. If frame k is not complete at its presentation time, the receiver MUST present the last frame that it presented again (repeat it), and MUST discard frame k. It MUST NOT present frame k later. A receiver also repeats the last frame where TIME-36 and TIME-37 present zeros. What a sink shows before it has had any frame is product policy. When a commit changes L at T, frames that start before T are presented at t_f(k) + L_old and frames that start at or after T at t_f(k) + L_new. Presentation never goes back in time: if L_new > L_old, the receiver repeats the last frame between the two. If L_new < L_old, it MUST drop each frame that starts at or after T and whose presentation time is not after the presentation time of the last frame before T.

**[TIME-65]** A packet of frame k that arrives before instant(t_f(k − 1)) is early: the receiver MUST drop it and count it as invalid. A packet that arrives after the presentation time of its frame is late: the receiver MUST drop it, and count the frame as late ([01-wire-format.md](01-wire-format.md) WIRE-37). The arrival margin of a video packet is the presentation time of its frame minus its arrival time, in microseconds, signed, rounded down. A receiver MUST compute it for every packet that passes steps 1 to 6 of WIRE-37, and Status reports the minimum per RX flow. A receiver MUST be able to hold the packets of every frame from arrival to presentation. The bound of the video latency (key 10: 1 sample to 100 ms, [09-device-profiles.md](09-device-profiles.md) PROF-56) sets how much that is.

**[TIME-66]** A receiver MUST keep these counters per video RX flow. Counting starts at the frame of the first accepted packet and stops when the flow is removed, as in TIME-47.

| Counter | Meaning |
| --- | --- |
| received | Frames that were complete at their presentation time |
| lost | Frames that were not complete at their presentation time (the receiver repeated the last frame instead) |
| late | Frames with one or more late packets. A frame counts once. A late frame can also be lost. |
| duplicate | Always 0. Video flows are never A/B, and the receiver does not merge copies. |
| minimum arrival margin | TIME-65 |

Informative: each endpoint declares the time that it adds outside Tunnel, for example to encode or decode video (`endpoint-decl` key 7, in microseconds). Tunnel does not apply it: no presentation time includes it. Clients use it for lip sync, for example by delaying audio to match video.

## 10. Holdover

**[TIME-49]** In holdover, a device MUST keep its clock running at the last frequency correction, keep its media time continuous, and keep sending and presenting media. It MUST NOT step its clock in holdover. Holdover has no time limit. It ends when Sync from a selected parent arrives (section 7.4, rows 9 and 10).

Informative: a hardware-class oscillator that holds its frequency to 0.05 ppm drifts about 50 ns in a 1 s gap. This is well within bound A. Over a long holdover, devices drift apart, and receivers start to count late or lost packets.

## 11. Master changes seen from the clock

| Event | What the clock does | Audio |
| --- | --- | --- |
| Handover | A transaction commits priority1 = 1 on the new device and 2 on the old master at media time T ([05](05-authority-and-routing.md) ROUTE-19). Within one announce interval, the old master sends Announce with its new priority1. The new device's own data set is now best: it claims (row 13) and sends Announce. The old master hears it and follows (row 16). Followers select the new device (row 8). After T_settle the new device enters the master state with epoch E_s + 1 and rebuilds. | No dropout. The new device was locked, so the timescale is continuous. |
| Loss, with backup | Followers lose Sync and enter holdover (after 375 ms). After T_announce_rx (750 ms) every master-capable device claims. The backup has priority1 = 2 and wins BMCA. The others follow it. After T_settle the backup enters the master state with epoch E_s + 1, sets priority1 to 1, and rebuilds. | No dropout between remaining devices. They ride holdover, then slew to the backup, which was locked. Flows from and to the lost master stop. |
| Loss, no backup | As above, but the claimers all have priority1 = 128. BMCA picks the best by clockAccuracy (hardware class first), then priority2, then device ID. | As above. Any interruption between remaining devices is under 1 s. |
| Fresh system | The device that creates the system enters the master state at once with epoch 1 (row 2). Its clock starts from its real-time clock. No other device has the system key, so there is no election. | No audio until devices are adopted. |
| Split, then rejoin | Each part can elect its own master. When the networks join, the masters hear each other. The higher epoch wins. The master with the lower epoch steps down and follows (row 17). Followers of the higher-epoch master ignore the lower one (TIME-22, check 8). Followers of the lower-epoch master lose its Sync and move to the higher-epoch master. If the epochs are equal, BMCA keeps one master (row 16 for the other) and the remaining master moves to a new epoch (row 18). The remaining master then reads the tables of the devices that join it ([05](05-authority-and-routing.md)). | The followers of the master that lost may need a clock step if the two timescales drifted more than S apart. They then have a short dropout. |
| Master link loss | The master's links go down: followers act as in "Loss". At link-up the old master listens with no Announce (row 4a). It hears the new master, which is established with a higher epoch, sets priority1 from 1 to 128, and follows (row 17). If it hears no other master in T_listen, for example because the only peer of a point-to-point link restarted, it stays master with the same epoch (row 4b): no new epoch and no rebuild ([05](05-authority-and-routing.md) ROUTE-29). | As in "Loss". |

**[TIME-50]** A master change MUST NOT interrupt media between devices that stay in the system, except when a device must step its clock (row 9). When the system has no backup master, any interruption MUST be shorter than 1 s.

## 12. Worked example: Announce with Tunnel TLV

A hardware-class active master. System key = bytes `00 01 02 … 1F` (32 bytes, test value). Values:

| Field | Value |
| --- | --- |
| domainNumber | 84 |
| Device ID (clockIdentity) | `02 00 00 FF FE 00 00 01`, portNumber 1 |
| sequenceId | `0x0123` |
| originTimestamp | 1 790 000 000 s, 500 000 000 ns |
| currentUtcOffset | 37, valid |
| priority1, clockClass, clockAccuracy, variance, priority2 | 1, 248, `0x22`, `0xFFFF`, 128 |
| System ID | `3b1f6c2e-8d4a-4f5b-9c7e-0a1b2c3d4e5f` |
| Epoch | 7, established |
| Control address | 192.168.1.10, port 5141 (path A only, n = 1) |

The message is 118 bytes: 34 header, 30 Announce body, 54 TLV.

```text
0000  0b 12 00 76 54 00 00 0c 00 00 00 00 00 00 00 00   header
0010  00 00 00 00 02 00 00 ff fe 00 00 01 00 01 01 23   header
0020  05 fe 00 00 6a b1 3b 80 1d cd 65 00 00 25 00 01   header end, body
0030  f8 22 ff ff 80 02 00 00 ff fe 00 00 01 00 00 a0   body
0040  80 00 00 32 0a 54 4e 00 00 01 3b 1f 6c 2e 8d 4a   TLV
0050  4f 5b 9c 7e 0a 1b 2c 3d 4e 5f 00 00 00 07 01 01   TLV
0060  c0 a8 01 0a 14 15 78 1e a8 a8 f5 cd d5 e7 77 67   TLV
0070  6e b5 b9 0c 95 4d                                 TLV (hmac end)
```

| Offset | Bytes | Field |
| ---: | --- | --- |
| 0 | `0b` | majorSdoId 0, messageType Announce (`0xB`) |
| 1 | `12` | minorVersionPTP 1, versionPTP 2 |
| 2 | `00 76` | messageLength 118 |
| 4 | `54` | domainNumber 84 |
| 5 | `00` | minorSdoId 0 |
| 6 | `00 0c` | flagField: currentUtcOffsetValid, ptpTimescale |
| 8 | `00` × 8 | correctionField |
| 16 | `00` × 4 | messageTypeSpecific |
| 20 | `02 00 00 ff fe 00 00 01 00 01` | sourcePortIdentity |
| 30 | `01 23` | sequenceId |
| 32 | `05` | controlField |
| 33 | `fe` | logMessageInterval −2 |
| 34 | `00 00 6a b1 3b 80 1d cd 65 00` | originTimestamp |
| 44 | `00 25` | currentUtcOffset 37 |
| 46 | `00` | reserved |
| 47 | `01` | grandmasterPriority1 |
| 48 | `f8 22 ff ff` | grandmasterClockQuality |
| 52 | `80` | grandmasterPriority2 128 |
| 53 | `02 00 00 ff fe 00 00 01` | grandmasterIdentity |
| 61 | `00 00` | stepsRemoved |
| 63 | `a0` | timeSource |
| 64 | `80 00` | tlvType |
| 66 | `00 32` | lengthField 50 |
| 68 | `0a 54 4e` | organizationId |
| 71 | `00 00 01` | organizationSubType |
| 74 | 16 bytes | systemId |
| 90 | `00 00 00 07` | epoch 7 |
| 94 | `01` | flags: established |
| 95 | `01` | addressCount 1 |
| 96 | `c0 a8 01 0a 14 15` | 192.168.1.10:5141 |
| 102 | `78 1e a8 a8 f5 cd d5 e7 77 67 6e b5 b9 0c 95 4d` | hmac |

The hmac is the first 16 bytes of HMAC-SHA256 over these 118 bytes with bytes 102 to 117 (and the correctionField) set to zero.
