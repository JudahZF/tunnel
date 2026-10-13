# Zybo Z7-10 clock and network logic bench

This image contains one unchanged media ABI 1.0 IP, a live 25 MHz clock actuator, and a full Ethernet TX → RX logic loopback. All three AXI slaves use PS FCLK0 and the same `proc_sys_reset`. External stimulus comes from an explicit PS/UIO command. No test starts at boot.

The loopback connects the transmitter's full Ethernet frame to the receiver's byte parser. The receiver checks IPv4 and nonzero UDP checksums before it exposes payload bytes. FCS is an explicit synthetic bench verdict. Ethernet FCS bytes, preamble, link timing, the physical MAC/PHY, and PTP accuracy are outside this test. The onboard PHY belongs to PS GEM0 MIO16–27. There are no invented PL Ethernet pins. The media IP remains a separate injected-timeline bench; this image does not connect a complete endpoint, DMA, mixer, or physical audio path.

## Before a physical test

Observer currently owns the hardware. This package was built and inspected without opening, programming, resetting, or contacting a board. Arrange the hardware handoff through the parent agent. `physical_hardware_tested=false` remains the artifact status until an independent physical test records its result.

Use the final package named in `VERIFICATION.json`: corrected hardware-v3 and combined image-v2. Preserve the older combined image-v1 and manual image-v4 as withdrawn/gated evidence; their auxiliary reset wiring held the fabric in reset. The corrected combined image uses manual image-v5 only as a read-only Linux/rootfs cache. Verify the new package's regular files:

```sh
cd /path/to/new/image
sha256sum -c SHA256SUMS
```

`BOOT.bin` contains the newly generated FSBL, the new PL bitstream, and the cached board-specific U-Boot ELF in that order. Its partition headers, FSBL load segments, bitstream payload, and U-Boot load segments were reopened and checked. `sdcard.img` and `sdcard.img.gz` are regular files. This build did not write an SD device. Use an independently authorized loading procedure after the hardware handoff. Do not combine an old FSBL or DTB with this bitstream.

The actual routed HWH/XCI/generated HDL configure external PS reset active low and unused auxiliary reset active high. Auxiliary/debug ties are zero and lock is one. All AXI/slaves use the same peripheral reset. `hardware/reset-proof/evidence.json` and `simulate.log` record the installed AMD reset-model proof: PS/lock assertion and stable synchronized release in 63–71 cycles, plus detection of the old stuck-reset configuration. This offline proof gates artifact readiness; it does not establish physical boot or UIO behavior.

## Run from the board's physical UART console

The cached Linux rootfs keeps network and SSH services masked and uses the physical UART root shell. Start with:

```sh
tunnel-uio-info
cat /etc/tunnel/handoff.json
```

Confirm each device's actual `/sys/class/uio/uioN/name`, `maps/map0/name`, `addr`, `size`, and `offset`. UIO numbering can change. Select the devices explicitly; do not infer a device number from the register address.

| HWH instance / UIO name | HWH map | Base | Bytes | Signature | ABI |
|---|---|---|---|---|---|
| `media` | `reg0` | `0x43c10000` | 4096 | `TME1` / `0x544d4531` | 1.0 |
| `clockbench` | `reg0` | `0x43c11000` | 4096 | `TCK1` / `0x54434b31` | 1.0 |
| `netloop` | `reg0` | `0x43c12000` | 4096 | `TNL1` / `0x544e4c31` | 1.0 |

These identities are extracted and checked from the matching routed XSA's HWH. The production client's `handoff.h` is generated from that same handoff. The client uses map0 only. It checks UIO names, map names, exact address and 4096-byte bounds, zero map offset, character-device major/minor against sysfs, signature, ABI, and the 25 MHz reference before any write to either device. It has no `/dev/mem` path and no device discovery fallback.

Replace the placeholders with the two verified device paths:

```sh
tunnel-bench --clock /dev/uioCLOCK --network /dev/uioNET --probe
tunnel-bench --clock /dev/uioCLOCK --network /dev/uioNET --run
```

`--probe` maps both devices read-only. `--run` requires a fresh bench and then seeds a wide clock, applies positive and negative frequency corrections and time steps, checks master step rejection, held wide snapshots, both timestamp queues, eight fixed independent Rust frame vectors, empty datagrams, VLAN/unicast/multicast, computed UDP checksums, a maximum-length datagram, payload and 80-bit metadata, a second path, bad checksum/FCS injection, held RX, step flushing, and explicit queue reset. Each wait has its own two-second monotonic deadline. Timestamp checks use fabric snapshot bounds or the measured software read limit; they do not claim PHY timing accuracy. Reboot through the authorized operator procedure before repeating a complete run. The client does not silently reset old counters.

The expected final line begins `PASS clock actuator + Ethernet TX/RX logic loopback`. Save the complete UART output, hardware revision, image hashes, and explicit UIO identities for physical test evidence. A logic PASS does not establish endpoint/product conformance.

The old `tunnel-uio-test` is also retained for the unchanged media IP. Its operator procedure remains in `fpga/board/zybo-z7-10/README.md`; pass its independently verified media UIO device explicitly.

## Register protocol

All registers are little-endian 32-bit words within an explicitly decoded 4 KiB aperture. AW and W are accepted independently; B and R stay stable under backpressure. Staging registers support byte strobes, including a zero-strobe no-op. Commands and network control require all four strobes. Invalid or unaligned accesses, invalid commands, reserved command fields, unavailable heads, and busy/full command pushes return AXI `SLVERR`. Directly testing those errors on an ARM CPU can cause a bus exception; the strict AXI simulation tests them instead.

Write all staging words, then issue one PUSH. A pending command owns an immutable copy. Responses and queue heads stay held until an explicit POP or a documented flush. Only power/global fabric reset clears configuration and counters. Seed, accepted time step, changed epoch, and transition to off flush clock capture queues and all associated network streams. Network flush preserves its active configuration, cumulative RX/TX diagnostics, and staged register values. The wrapper retains RX counter offsets and last rejection records while it resets/re-arms the immutable RX core. It blocks every MAC byte and RX head through the flush and one reconfiguration cycle. Pending old-timeline commands and partial streams are discarded. Bench flush/discard counts record this action; bench and native network counters wrap as 32-bit hardware counters. Clock capture loss/flush counters saturate.

### Clock aperture

| Offset | Access | Meaning |
|---|---|---|
| `0x00/04/08/0c` | R | signature / ABI / capabilities `7` / reference Hz |
| `0x10` | R | status: pending bit0, response bit1, snapshot bit2, RX/TX pending bits3/4, initialized bit5, time/media valid bits6/7, time/media overflow bits8/9, RX/TX loss flags bits10/11, 96 kHz bit12, clock state bits15:13 |
| `0x14/18/1c` | R | clock response error / completed commands / flush events |
| `0x20/24` | R | RX/TX queue levels; depth is two each |
| `0x28/2c` | R | RX/TX reported capture losses |
| `0x30/34/38` | R | RX/TX flushed records / discarded pending captures or snapshots |
| `0x40` | W | action: 1 command PUSH, 2 response POP, 3 snapshot PUSH, 4 snapshot POP, 5/6 RX/TX event PUSH, 7/8 RX/TX queue POP, 9/10 report RX/TX dropped capture |
| `0x80..ac` | RW | 12 command staging words |
| `0xc0..d4` | RW | six capture event staging words |
| `0x100..138` | R | 15 immutable snapshot words; valid only while snapshot status is set |
| `0x180..1ac` / `0x1c0..1ec` | R | 12 immutable RX / TX queue head words; valid only for a nonempty queue |

Command words in order: operation (0 seed, 1 signed step, 2 frequency, 3 state/epoch); seconds low/high (upper 16 high bits must be zero for seed); nanoseconds; four little-endian words of signed 128-bit delta nanoseconds; two words of signed 64-bit frequency ppt; epoch; flags (state bits2:0, time-valid bit3, 96 kHz bit4). Validation errors are the actual clock core's response codes; see `fpga/clock/README.md`.

Event words: 80-bit identity low/mid/high (upper 16 bits zero), metadata (path bit0, type bits4:1, sequence bits20:5), 64-bit cookie low/high. Capture time is the live clock at the event handshake. A full/uninitialized queue rejects PUSH; a stalled valid is not counted as a lost event. Actions 9/10 explicitly report a producer loss.

Snapshot words: seconds low/high; nanoseconds; fraction Q32; media low/high; timeline low/high; epoch; flags (state bits2:0, time-valid bit3, media-valid bit4); signed frequency low/high; linear nanoseconds low/mid/high (upper 16 bits zero). They represent one fabric sampling edge. The queues pack fraction bits31:0, nanoseconds bits63:32, seconds bits111:64, validity bit112, cookie bits176:113, sequence bits192:177, type bits196:193, path bit197, identity bits277:198, epoch bits309:278, timeline bits373:310. The top ten read bits are zero padding.

### Network aperture

| Offset | Access | Meaning |
|---|---|---|
| `0x00/04/08/0c` | R | signature / ABI / capabilities `15` / reference Hz |
| `0x10` | R | config pending/wait bit0, held ack bit1, ack error bit2, beat pending bit3, RX/MAC head bits4/5, flush block bit6, configured bit7, RX re-arm bit8 |
| `0x14/18/1c` | R | native TX accepted/rejected/sent counts |
| `0x20/24/28` | R | cumulative RX accepted/rejected/overflow counts, preserved across flush |
| `0x2c/30/34/38/3c` | R | flushes / discarded visible pending associations / config completions / ingress beats / explicit abort requests |
| `0x40` | W | action: 1 config PUSH, 2 config ack POP, 3 payload beat PUSH, 4 RX POP, 5 abort all network queues/streams, 6 explicit queue/stream reset, 7 advance one manual MAC byte |
| `0x44` | RW | full-strobe control: manual MAC bit0, synthetic arrival bit1, bad synthetic FCS bit2, corrupt UDP checksum bit3; changes rejected in a partial MAC frame |
| `0x48/4c/50` | R | last RX reason in bits7:4 and TX reason bits2:0 / last RX ID / last TX ID; preserved across flush |
| `0x60..78` | R | held MAC head, ID, epoch, frame length, transmit time low/mid/high |
| `0x7c` | R | next MAC byte offset within current frame |
| `0x80..bc` | RW | 16 config staging words |
| `0xc0..d0` | RW | payload byte/flags, packet ID, transmit time low/mid/high |
| `0xd4..dc` | RW | synthetic calibrated arrival low/mid/high; ignored when control bit1 is zero |
| `0x100..110` | R | held RX payload head, packet ID, arrival low/mid/high |

Config words: source MAC low/high; destination MAC low/high; source/destination IPv4; source port bits15:0 and destination port bits31:16; TX flags (DSCP bits5:0, multicast bit6, resolved bit7, zero UDP checksum bit8, VLAN bit9, path bit10); VLAN TCI; TX epoch; RX local MAC low/high; RX local IPv4; RX multicast group; RX port bits15:0 and unicast/multicast/untagged/tagged enable bits16/17/18/19; RX VLAN ID bits11:0. Unused high bits must be zero. Invalid core configuration holds an error ack and disables payload PUSH until a valid config commits. Configuration PUSH is refused while a payload, MAC stream, RX head, or config response is active.

Payload staging flags: byte bits7:0, last bit8, empty bit9. An empty datagram uses one last+empty event; it is not a fabricated payload byte. The first accepted payload beat fixes packet metadata in the TX core. TX/RX each have two packet slots. Full queues reject new bench pushes instead of holding a software command forever.

MAC head: byte bits7:0, last bit8, abort bit9, path bit12. RX head: byte bits7:0, last bit8, validated frame-ok bit9, empty bit10, path bit11, DSCP bits17:12. RX is always held for PS POP. In manual mode, each action 7 advances exactly one MAC byte into RX. In automatic mode, the fabric advances bytes when RX is ready. Arrival is latched from live `now_ns` at the first loopback byte handshake, or from the synthetic calibration register in that explicit mode. Calibration and fault controls latch for a frame; update them only while idle. There is no physical timestamp calibration claim.

`discarded_count` counts pending config/beat requests and visible partial ingress/MAC/RX associations at a flush. It is not a complete packet loss accounting interface. Explicit abort increments its own diagnostic and uses the same queue flush/re-arm path as reset. Native checksum/FCS/parser reject counters remain independent.
