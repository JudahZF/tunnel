# Video over Tunnel

> **Decision, 19 October 2026 (Judah):** Tunnel carries video. Video uses ST 2110-20/-22 payloads under Tunnel's PTP, discovery, master routing and staged commit (option b below), not option (c). Links stay at 1 GbE, so in practice video means ST 2110-22 (JPEG XS). The master sets the queue for each essence type per system. This note's analysis stands; its recommendation is superseded.

Research note, 19 October 2026. Read-only: no code or spec changed. Question: how should Tunnel add video transport for Wavefront, the Quanta video processor, if it adds it at all?

Context: the product split says "Tunnel covers audio only for now" and asks, as open question 4, "Does Tunnel carry only audio, or also control and video later? … Video would change the bandwidth assumptions for 1 GbE." The Wavefront role plan (15 July 2026) exchanges video with "external SDI, HDMI, or ST 2110 gateways", names a "Qubit 16 or 32 on a Versal-class device" as the minimum platform, and leaves the first format open (1080p60 ST 2110-20, 2160p60 ST 2110-20, or JPEG XS). The IO role plan (13 October 2026) already bridges Tunnel audio to ST 2110-30.

Citation keys [S1]–[S22] refer to Sources. Spec links point into this repo. "My analysis" marks numbers that I computed and that no source states.

## Summary

- **Tunnel and ST 2110 already share one clock model.** The SMPTE Epoch is the PTP epoch [S7, 6.1], and ST 2110 RTP timestamps have zero offset from it [S1, 7.3]. So a Tunnel device can compute the 90 kHz video RTP timestamp from media time with one exact formula: `floor(m × 15 / 16)` at 96 kHz. Lip sync needs no new clock.
- **The 1 GbE assumption holds only with compression.** 128 × 128 audio at 96 kHz uses 317 Mb/s. Uncompressed 1080p60 4:2:2 10-bit needs about 2.68 Gb/s on the wire, and 2160p60 needs about 10.7 Gb/s, more than one 10 GbE link. JPEG XS at 2 bpp (10:1) puts 1080p60 at about 265 Mb/s, so two such streams fit next to full audio on 1 GbE.
- **Video can share an audio path without breaking the audio budget, under two conditions:** video uses a queue below the media DSCP (34), and every video frame is at most 1522 bytes. Then video adds at most one frame of blocking per hop, which [08 §6](../../spec/08-network.md) already budgets (t_blk). If video shares the audio queue, one ST 2110-21 burst of 4 packets adds about 49 µs per hop at 1 GbE, and the hardware-class target fails (my analysis).
- **Qubit 2 cannot do useful video.** The XC7Z020 has no serial transceivers [S20], so its data ports stay at 1 GbE RGMII. One uncompressed 1080p60 frame (5.2 MB) nearly fills the 8 MiB media reserve. Wavefront needs 10 GbE for 1080p uncompressed, 25 GbE for 2160p60 uncompressed, transceivers of the GTH/GTY class [S21], DDR frame buffers, and a JPEG XS core such as intoPIX TicoXS [S19].
- **If Tunnel ever carries video, use option (b), not (a).** Keep standard ST 2110-20/-22 RTP packets on the wire, and reuse Tunnel PTP, discovery, master routing and staged commit for them. A new Tunnel media type (a) would rebuild RFC 4175 inside a header that has no sequence number, a fixed audio payload and a one-packet-per-slot model.

## Findings

### 1. The standards

**ST 2110-10, system timing [S1].** All ST 2110 streams are RTP over UDP. The Standard UDP Size Limit is 1460 octets; every receiver accepts it. An optional Extended UDP Size Limit is 8960 octets [S1, 6.3, 6.4]. The common reference clock is PTP per ST 2059-2 [S1, 7.2]. With `mediaclk:direct`, the RTP clock offset at the epoch "shall be zero" [S1, 7.3]. Video RTP timestamps advance by regular frame increments; for 60/1.001 Hz they alternate 1501 and 1502 ticks of the 90 kHz clock [S1, 7.6.1]. Capture devices stamp the image sampling instant; SDI sources stamp the SDI alignment point [S1, 7.6.2, 7.6.4]. A receiver has a constant Link Offset Delay D_LO; it reconstructs at T_NOW the packet whose RTP time is T_NOW − D_LO [S1, 7.8]. Redundant streams use ST 2022-7 [S1, 6].

**ST 2110-20, uncompressed active video [S2].** Based on RFC 4175 [S10]. Only active pixels are sent. A packet holds one or more Sample Row Data (SRD) segments, each with a 6-octet header (length, field, row number, continuation, offset) after a 2-octet extended sequence number [S2, 6.1.4]. 4:2:2 10-bit packs 2 pixels into a 5-octet pgroup [S10]. Block Packing Mode (BPM) uses 7 × 180 = 1260 octets per packet, which is 504 pixels of 4:2:2 10-bit [S2, 6.3.3, Table A.1]. The RTP clock is 90 kHz, and the marker bit ends a frame or field [S10].

**ST 2110-21, traffic shaping [S3].** Senders must pass two leaky-bucket models at their egress: a Network Compatibility Model (bucket drained every T_DRAIN = (T_FRAME / N_PACKETS) / β, with β = 1.10; fill never above C_MAX) and a Virtual Receiver Buffer model (VRX_FULL) [S3, 6.6.1, 6.6.2]. Sender types:

| Type | Read schedule | C_MAX | SDP |
| --- | --- | --- | --- |
| N (narrow) | Gapped: no packets in the vertical blanking time; T_RS = T_FRAME × (1080/1125) / N_PACKETS | max(4, ⌊N_PACKETS / (43200 × R_ACTIVE × T_FRAME)⌋) | `TP=2110TPN` |
| NL (narrow linear) | Linear over the whole frame | max(4, ⌊N_PACKETS / (43200 × T_FRAME)⌋) | `TP=2110TPNL` |
| W (wide, for software senders) | Linear, VRX_FULL up to 720 packets | max(16, ⌊N_PACKETS / (21600 × T_FRAME)⌋) | `TP=2110TPW` |

The C_MAX values assume links loaded to U = 90 % [S3, Annex A]. For 1080p60 BPM (4115 packets per frame), type N gives T_RS = 3.89 µs and C_MAX = 5 (my analysis from [S3, 6.3.2, 7.1.2]). The default first-packet offset TRO_DEFAULT is 43/1125 of a frame for 1080 lines and above [S3, 6.3.2].

**ST 2110-22, CBR compressed video [S4].** Compression or packetization must give a constant number of bytes and RTP packets per frame. The RTP clock is 90 kHz. Senders follow the ST 2110-21 Network Compatibility Model (type N, NL or W); the VRX model does not apply [S4, 4, 5.2, 5.3]. JPEG XS rides in -22 with the RFC 9134 payload [S11, S13].

**ST 2110-40, ancillary data [S5].** Carries SMPTE ST 291-1 ANC packets (captions, timecode, AFD and so on) in their own RTP stream [S9]. Wavefront needs it only for formats that carry ANC; it is not part of a first step.

**ST 2022-7, seamless protection [S6].** Two or more identical RTP streams on separate paths. The receiver rebuilds one stream "on a datagram by datagram basis" by RTP sequence number, with timestamps added for high bit-rate streams [S6, 1, 7]. Skew classes: A ≤ 10 ms, B ≤ 50 ms, C ≤ 450 ms (≤ 150 ms for high bit rate), D ("ultra low-skew") ≤ 150 µs [S6, Table 1]. Tunnel A/B ([03](../../spec/03-redundancy.md)) is the same idea with (flow ID, media timestamp) as the key instead of a sequence number.

**IPMX (AIMS, VSF TR-10) [S14, S15, S16].** IPMX is "based on the SMPTE ST 2110 standard", and TR-10 is "a set of differences between SMPTE ST 2110 and IPMX" for Pro AV [S14]. The main differences: senders may run without PTP on a free-running clock, and RTCP sender reports with an IPMX Info Block describe each stream [S14, 7.1, 8.7]; HDCP, privacy encryption, USB and non-CBR compressed video (H.264/H.265) are added [S15]. TR-10-15 Part 1 (final, 22 September 2026) sets JPEG XS codec requirements [S15].

**JPEG XS (ISO/IEC 21122) [S12, S11, S13, S19].** The JPEG committee gives "an end-to-end latency of a few lines", ratios "up to 10:1" for 4:4:4, 4:2:2 and 4:2:0, and hardware "that do[es] not require external memory" [S12]. RFC 9134 says latency "can be confined to a fraction of a video frame, typically between a small number of lines down to below a single line" and gives about 2:1 to 10:1 for visually lossless quality; it has a codestream mode and a slice mode, a 90 kHz clock, and recommends ST 2110-21 shaping [S11]. VSF TR-08:2026 targets an end-to-end latency of "approximately one tenth of a video frame" (about 1.7 ms at 60 Hz) excluding network delay, caps rates at 4 bpp, and adds a "2Bpp over 1Gbps" capability set (E/F) for up to 4096 × 2160 at 60 Hz [S13, 6, 10, Table 5]. intoPIX states CBR "down to 36:1 (1bpp)" and visually lossless "down to 1.5 bpp" depending on content; this is a vendor claim [S19]. ISO/IEC 21122-1 itself is paywalled; I did not read it (unverified beyond [S11–S13]).

**NDI (Vizrt) [S17, S18].** Not an open standard; it is an SDK. Full NDI uses a DCT codec (SpeedHQ) and gives "up to 150 Mbps" for 1080p60. It has "a technical latency of 16 video scan lines", but "in practice, most implementations would be one field of latency"; hardware can reach 8 lines [S17, S18]. NDI HX2 is about 16 Mb/s (H.264) at 1080p60, with "under 150ms average" latency; NDI HX3 is about 62 Mb/s (H.264) or 50 Mb/s (H.265), "under 100ms on average" [S18]. The NDI docs say "NDI is not deterministic" [S18]. So NDI suits previews and PC workflows, not a frame-accurate program path with Tunnel's latency targets.

### 2. Bandwidth (my analysis)

Assumptions. Audio: 128 channels, 96 kHz, 24-bit, N = 3, one flow: 1238 bytes on the wire × 32 000 packets/s = 317 Mb/s per direction ([08 §6](../../spec/08-network.md), NET-05). Wire overhead per frame: preamble and SFD 8, MAC 14, 802.1Q 4, FCS 4, inter-frame gap 12 = 42 bytes, plus IPv4 20 and UDP 8 (the same terms as Tunnel's 86-byte overhead). Video:

- Uncompressed 4:2:2 10-bit = 20 bits per pixel, active pixels only. 1080p60: 1920 × 1080 × 20 × 60 = 2 488.3 Mb/s. 2160p60: 3840 × 2160 × 20 × 60 = 9 953.3 Mb/s.
- ST 2110-20 BPM: 1260 payload + 14 payload header (ESN and two SRD headers, worst case) + 12 RTP + 28 + 42 = 1356 bytes per packet. 1080p60: ⌈2 073 600 / 504⌉ = 4115 packets/frame → 4115 × 60 × 1356 × 8 = 2 678 Mb/s.
- JPEG XS: bits per frame = W × H × bpp. 1080p60: 124.4 Mb/s per bpp. 2160p60: 497.7 Mb/s per bpp. Packet: 1436 data + 4 RFC 9134 header + 12 RTP + 28 + 42 = 1522 bytes on the wire (IPv4 packet 1480 bytes). Overhead is about 6 %.
- Ratio = 20 bpp / JPEG XS bpp. "Fits" = streams that fit with the audio under 90 % link load, the U of [S3, Annex A].

### Bandwidth table

| Stream (60 Hz, 4:2:2 10-bit) | Payload | On the wire | Fits on 1 GbE with 317 Mb/s audio (583 Mb/s free) | Fits on 10 GbE with audio (8.68 Gb/s free) | Fits on 25 GbE with audio (22.2 Gb/s free) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1080p60 uncompressed (ST 2110-20) | 2 488 Mb/s | 2 678 Mb/s | 0 | 3 | 8 |
| 1080p60 JPEG XS 4 bpp (5:1) | 498 Mb/s | 528 Mb/s | 1 | 16 | 41 |
| 1080p60 JPEG XS 2 bpp (10:1) | 249 Mb/s | 265 Mb/s | 2 | 32 | 83 |
| 1080p60 JPEG XS 1 bpp (20:1) | 124 Mb/s | 132 Mb/s | 4 | 65 | 167 |
| 2160p60 uncompressed (ST 2110-20) | 9 953 Mb/s | 10 712 Mb/s | 0 | 0 | 2 |
| 2160p60 JPEG XS 4 bpp (5:1) | 1 991 Mb/s | 2 111 Mb/s | 0 | 4 | 10 |
| 2160p60 JPEG XS 2 bpp (10:1) | 995 Mb/s | 1 056 Mb/s | 0 | 8 | 21 |
| 2160p60 JPEG XS 1 bpp (20:1) | 498 Mb/s | 528 Mb/s | 1 | 16 | 41 |
| Reference: NDI full, 1080p60 [S18] | up to 150 Mb/s | — | 3 | — | — |

Notes. 59.94 Hz rates are 0.1 % lower. 2160p60 uncompressed does not fit one 10 GbE link at all; RP 2110-23 can split it over several streams [S9], but each still needs its own link capacity. Full duplex: each figure is per direction. One 1080p 4:2:2 10-bit frame is 5.18 MB uncompressed and 0.52 MB at 2 bpp. One 2160p frame is 20.7 MB uncompressed.

### 3. Effect of video on the Tunnel audio budget (my analysis)

The hardware-class model [08 §6.2](../../spec/08-network.md) has t_blk = t(1542) = 12.336 µs per hop for one best-effort frame in transmission, and NET-07 puts all non-PTP, non-media traffic in lower queues. A JPEG XS packet as above is 1522 bytes on the wire: 12.18 µs at 1 GbE.

- **Video in a queue below DSCP 34:** an audio frame waits for at most one video frame per egress. That is inside t_blk. The model is unchanged at switches. The sender's own MAC needs a priority queue too: the model has no sender-side blocking term today. With one video frame at the sender, the 3-switch worked example goes from 124.27 µs to 136.45 µs, B = ⌈13.1⌉ = 14 samples, still under the 16-sample default.
- **Video in the DSCP 34 queue with audio:** a type N burst of C_MAX = 4 packets (JPEG XS 1080p60 at 2 bpp, 362 packets/frame) can sit ahead of an audio frame: 4 × 12.18 = 48.7 µs per egress. Over the sender and 3 switches that adds about 195 µs, so B ≈ 319 µs ≈ 31 samples. This misses the 23-sample hardware-class target.
- **Jumbo frames:** the ST 2110 Extended UDP Size Limit (8960) [S1, 6.4] breaks NET-08 (74 µs or more per hop at 1 GbE). Video on an audio path must use the standard limit.
- **At 10 or 25 GbE** all wire terms shrink by 10× or 25×, so the audio budget gets easier, not harder.

### 4. Timing and lip sync

**Same epoch.** The SMPTE Epoch "shall be 01 January 1970 00:00:00 TAI", "the same as the PTP Epoch" [S7, 6.1]. Tunnel media time counts samples from the PTP epoch ([02 §2.2](../../spec/02-timing.md)). ST 2110 RTP offsets are zero ([S1, 7.3]). So these formulas are exact, with no re-timing (my analysis; integer arithmetic as in TIME-02):

```text
PTP time of media time m:    t = m / R                     (02 §2.3, instant(m))
Audio RTP (ST 2110-30) at R: rtp_a = m mod 2^32            (already in the 02 §2.3 note)
Video RTP, 90 kHz:           rtp_v = floor(m × 90000 / R) mod 2^32
                             R = 96 000: floor(m × 15 / 16);  R = 48 000: floor(m × 15 / 8)
Frame k start, rate p/q Hz:  t_k = k × q / p (+ TR_OFFSET)  [S3, 6.2: T_VD = N × T_FRAME + TR_OFFSET]
Frame k start in media time: m_k = ceil(k × q × R / p)
```

At 96 kHz, a 60 Hz frame is exactly 1600 samples and a 50 Hz frame is 1920 samples. A 59.94 Hz frame is 1601.6 samples; the pattern repeats every 5 frames (8008 samples). So frame starts are not always on a sample, in the same way that 90 kHz ticks alternate 1501/1502 [S1, 7.6.1]. A Tunnel video design must name frames by index (or 90 kHz time), not by sample time alone.

**Clock domains.** Tunnel uses its own PTP profile: domain 84, an authenticated Announce TLV, no boundary clocks ([02 §4](../../spec/02-timing.md), NET-13). ST 2059-2 defaults to domain 127, Sync 2^-3 s, Announce 2^0 s (range 2^-3 to 2^1), announceReceiptTimeout 3 [S8]. Tunnel's intervals are inside the 2059-2 ranges. Whether a 2059-2 follower can follow a Tunnel master directly is unverified (sdoId and TLV handling not checked). The IO role plan already chooses a safer path: the IO role is PTP master on the external port, in a separate domain, driven from the Tunnel timeline ("locked" mode). Wavefront can use the same pattern on its video ports.

**Lip sync.** EBU R37: per stage, audio from 5 ms early to 15 ms late; end to end, sound at most 40 ms before or 60 ms after picture [S22]. Tunnel audio latency is 0.167 ms (hardware) or 1.5 ms (host) ([README constants](../../spec/README.md)). Video latency is larger and varies: JPEG XS about 0.1 frame (1.7 ms at 60 Hz) [S13]; NDI about one field in practice [S17]; any frame synchronizer or frame-based processing adds up to one or more frame periods (16.7 ms each at 60 Hz). So the risk is not Tunnel; it is uncompensated video processing delay. The fix is the ST 2110 one: the video receiver presents frame k at t_k + D_LO [S1, 7.8], and the audio for that program is presented at the same delay. Tunnel presents sample t at t + L with one L per class (TIME-40, ROUTE-40). An audio sink that must follow video needs extra delay D_LO − L, and the system needs a place to declare D_LO. The IO role plan reports the same gap: "Tunnel endpoint declarations have no latency field" (IO role, 05).

### 5. Hardware realism

**Qubit 2.** XC7Z020: 85K logic cells, 53 200 LUTs, 4.9 Mb block RAM, **no GTP/GTX transceivers** [S20]. The Qubit platform plan gives two 1000BASE-T data ports on PL pins over RGMII (§07). So:

- Uncompressed video: impossible (2.68 Gb/s per 1080p60 stream versus 1 Gb/s per port).
- JPEG XS forwarding: one or two 1080p60 streams per port would fit by bandwidth (table above). But Qubit 2 has no video I/O ("no GPIO"; the Wavefront plan excludes native SDI/HDMI PHYs), and the PL already holds the Tunnel engine and Lambda. intoPIX lists Zynq among supported families [S19]; whether a JPEG XS codec fits beside the Tunnel engine on a Z-7020 is unverified.
- Frame memory: one uncompressed 1080p frame (5.18 MB = 4.94 MiB) uses most of the 8 MiB media reserve that the product split gives the Tunnel engine.

Conclusion: Qubit 2 does no video. At most it carries Wavefront's audio and control as a normal Tunnel device.

**Wavefront.** For the first formats in the role plan:

| First format | Link per port | Streams per port with full audio | FPGA need | Codec IP |
| --- | --- | --- | --- | --- |
| 1080p60 ST 2110-20 | 10 GbE | 3 | Transceivers for 10GBASE-R (GTH 16.3 Gb/s class [S21]), DDR frame buffers | None |
| 2160p60 ST 2110-20 | 25 GbE | 2 | GTY 32.75 Gb/s class [S21], DDR (20.7 MB per frame) | None |
| JPEG XS (-22, TR-08) | 1 GbE (2 × 1080p60 at 2 bpp) or 10 GbE (4 × 2160p60 at 4 bpp) | see table | Any FPGA with the codec; 10 GbE needs GTH class | intoPIX TicoXS: AMD Zynq, UltraScale+, Versal listed; "No external DDR required"; ST 2110-22 bridge sub-system offered [S19] |

The Wavefront plan's "Versal-class Qubit 16 or 32" covers all three rows (Versal has GTY-class transceivers; exact part not chosen, unverified). JPEG XS is the only route to video on 1 GbE, and it is the route that TR-08 set E/F and IPMX already define [S13, S15].

## Options compared

(a) New media type in the Tunnel header and flow model. (b) A separate video protocol (standard ST 2110-20/-22 RTP payloads) that shares Tunnel PTP, control, discovery and master routing. (c) No native video: Wavefront speaks ST 2110 / IPMX itself; Tunnel carries audio and control; clocks bridge as in the IO role.

| Criterion | (a) Native Tunnel video type | (b) ST 2110 payloads, Tunnel control plane | (c) No native video |
| --- | --- | --- | --- |
| Header fields ([01 §2](../../spec/01-wire-format.md)) | Type 1 is free (WIRE-07, WIRE-08). But the header has no sequence number and no line/offset (WIRE-11); a video sub-header must be added: this rebuilds RFC 4175 / RFC 9134. | No Tunnel header. RTP header plus the standard payload header. | None. |
| Flow model ([05 §8](../../spec/05-authority-and-routing.md)) | Routes are mono channel to channel (ROUTE-34); flows split by the frame rule (ROUTE-36). Video needs stream-level routes and a new endpoint kind. | Same new route and endpoint kind as (a). | None. |
| Packet time | N ∈ {3, 6, 12, 24} samples and one packet per period (WIRE-22) do not fit: 1080p60 BPM sends 247 000 packets/s, about 2.6 per audio sample. | Set by ST 2110-21 (T_RS, C_MAX). Tunnel packet time unused. | — |
| Jitter buffers | Audio: L + 2N samples per channel in BRAM (TIME-45, PROF-05). Video: line or frame buffers in DDR. New buffer rules. | ST 2110-21 VRX plus D_LO. New buffer rules, but defined by SMPTE. | — |
| A/B merge ([03 §4](../../spec/03-redundancy.md)) | Key (flow ID, media timestamp) is not unique: one frame has hundreds of packets with one timestamp. Needs a packet index (AB-09, AB-10). | ST 2022-7 by RTP sequence number [S6]. Bridge-compatible. | Wavefront does 2022-7 itself. |
| Latency budget ([08 §6–9](../../spec/08-network.md)) | Needs a video model plus a sender blocking term for audio. | Same. | Only the queue and frame-size rules of Finding 3. |
| Staged commit ([05 §9](../../spec/05-authority-and-routing.md)) | T is a multiple of 24 samples (TIME-04, ROUTE-49). Video must switch on a frame start: new rule "first frame start at or after T". | Same rule. | — |
| Interop and IP reuse | None. Every Quanta video device needs custom RTL; the IO role must re-packetize. | High: standard packets, vendor IP (for example IPX-RTP-XS [S19]); a bridge only changes PTP domain and naming. | Highest: plain ST 2110 / IPMX / NMOS. |
| Spec size | Largest: touches 01, 02, 03, 05, 08, 09, CDDL. | Large: 02, 03, 05, 08, 09, CDDL (01 untouched). | None now. |
| Fit with the product split | Breaks "Tunnel does not interoperate; the IO role does". | Keeps it, but grows Tunnel scope. | Keeps it exactly. |

## Open questions

1. **First Wavefront format.** The role plan leaves it open. 1080p60 JPEG XS needs only 1 GbE; 1080p60 uncompressed needs 10 GbE; 2160p60 uncompressed needs 25 GbE. This choice sets the board, not Tunnel.
2. **PTP sharing.** Can ST 2059-2 followers lock directly to a Tunnel master in domain 84 (sdoId, Announce TLV, Delay_Req handling)? Unverified. Until checked, use the IO role's locked mode with a separate external domain.
3. **IPMX or plain ST 2110?** IPMX adds asynchronous senders, HDCP and H.264/H.265 [S14, S15]. Pro AV customers may need it; broadcast customers need ST 2110 and NMOS.

## Sources

SMPTE made its standards library free to read [S9]; the SMPTE PDFs below were read in full text.

- [S1] SMPTE ST 2110-10:2022, System Timing and Definitions. https://pub.smpte.org/latest/st2110-10/st2110-10-2022.pdf
- [S2] SMPTE ST 2110-20:2022, Uncompressed Active Video. https://pub.smpte.org/latest/st2110-20/st2110-20-2022.pdf
- [S3] SMPTE ST 2110-21:2022, Traffic Shaping and Delivery Timing for Video. https://pub.smpte.org/latest/st2110-21/st2110-21-2022.pdf
- [S4] SMPTE ST 2110-22:2022, Constant Bit-Rate Compressed Video. https://pub.smpte.org/latest/st2110-22/st2110-22-2022.pdf
- [S5] SMPTE ST 2110-40:2023, SMPTE ST 291-1 Ancillary Data. https://pub.smpte.org/latest/st2110-40/st2110-40-2023.pdf
- [S6] SMPTE ST 2022-7:2019, Seamless Protection Switching of RTP Datagrams. https://pub.smpte.org/latest/st2022-7/st2022-7-2019.pdf
- [S7] SMPTE ST 2059-1:2021, Generation and Alignment of Interface Signals to the SMPTE Epoch. https://pub.smpte.org/latest/st2059-1/st2059-1-2021.pdf
- [S8] SMPTE ST 2059-2:2021, SMPTE Profile for Use of IEEE-1588 PTP. https://pub.smpte.org/latest/st2059-2/st2059-2-2021.pdf
- [S9] SMPTE, ST 2110 suite overview (parts, RP 2110-23, RP 2110-25) https://www.smpte.org/standards/st2110 and free standards library https://www.smpte.org/setting-the-standards-free
- [S10] IETF RFC 4175, RTP Payload Format for Uncompressed Video. https://www.rfc-editor.org/rfc/rfc4175.html
- [S11] IETF RFC 9134, RTP Payload Format for ISO/IEC 21122 (JPEG XS). https://www.rfc-editor.org/rfc/rfc9134.html
- [S12] JPEG committee, JPEG XS overview. https://jpeg.org/jpegxs/
- [S13] VSF TR-08:2026, Transport of JPEG XS Video in ST 2110-22. https://static.vsf.tv/download/technical_recommendations/VSF_TR-08_2026-05-26.pdf
- [S14] VSF TR-10-1:2024, IPMX System Timing and Definitions. https://static.vsf.tv/download/technical_recommendations/VSF_TR-10-1_2024-02-23.pdf
- [S15] VSF Technical Recommendations index (TR-10 parts, TR-10-11, TR-10-15). https://vsf.tv/technical_recommendations.shtml
- [S16] AIMS, About IPMX. https://ipmx.io/about/
- [S17] NDI, White paper: Encoding and Decoding. https://docs.ndi.video/all/getting-started/white-paper/encoding-and-decoding
- [S18] NDI, White paper: Bandwidth https://docs.ndi.video/all/getting-started/white-paper/bandwidth ; NDI HX2 https://docs.ndi.video/brand/ndi-formats/understanding-ndi-formats/ndi-hx2 ; NDI HX3 https://docs.ndi.video/brand/ndi-formats/understanding-ndi-formats/ndi-hx3
- [S19] intoPIX, TicoXS FPGA/ASIC IP cores (vendor claims). https://www.intopix.com/tico-xs-ip-cores
- [S20] AMD, Zynq-7000 SoC Data Sheet: Overview (DS190 v1.11.1, distributor copy) https://www.mouser.com/datasheet/2/903/ds190_Zynq_7000_Overview-1595492.pdf ; AMD Zynq 7000 product page https://www.amd.com/en/products/adaptive-socs-and-fpgas/soc/zynq-7000.html
- [S21] AMD, UltraScale+ FPGAs Product Selection Guide (GTH 16.3 Gb/s, GTY 32.75 Gb/s). https://docs.amd.com/api/khub/documents/Fz8MLna3N2KIo_xWN_Iv3w/content
- [S22] EBU R37, The relative timing of the sound and vision components of a television signal. https://tech.ebu.ch/docs/r/r037.pdf

Internal: product split (§04, §05, §09 Q4), Wavefront role plan, IO role plan, Qubit platform plan, spec [01](../../spec/01-wire-format.md), [02](../../spec/02-timing.md), [03](../../spec/03-redundancy.md), [05](../../spec/05-authority-and-routing.md), [08](../../spec/08-network.md), [09](../../spec/09-device-profiles.md).
