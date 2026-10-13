# Post-MAC Ethernet / IPv4 / UDP transmit boundary

`rtl/tunnel_net_tx.sv` turns complete UDP payloads into an 8-bit Ethernet
stream. It is bounded, synthesizable test logic with 2, 3 or 4 packet banks.
The module uses one clock. It has no physical MAC/PHY, FCS generator, ARP,
IGMP, flow scheduler, timestamp capture, CDC or board connection.

Transport follows `spec/01-wire-format.md` WIRE-01/03/04/05/06/12/14/16/18.
Checksum arithmetic follows [RFC 1071](https://www.rfc-editor.org/rfc/rfc1071);
the pseudoheader and computed-zero rule follow
[RFC 768](https://www.rfc-editor.org/rfc/rfc768). IPv4 fields follow
[RFC 791](https://www.rfc-editor.org/rfc/rfc791).

## Input and configuration

All transfers use rising-edge valid AND ready. Reset is active-high and
synchronous. `rst` and `clock_step` suppress `tx_ready`, `cfg_ready` and
`mac_valid` and `reject_valid` immediately, before the flush edge.

| Ports | Contract |
| --- | --- |
| `tx_valid/ready/data/last` | Exactly one UDP payload, 0..1472 bytes. First transfer after last/abort/flush starts a datagram. Hold valid, data, last, empty and first-transfer metadata during backpressure. Pauses are allowed. |
| `tx_empty` | A zero-length payload is one event with valid=1, last=1, empty=1. Data is ignored; no fake payload byte is written or transmitted. Every nonempty byte has empty=0. An empty event inside a packet, or without last, rejects the whole packet. |
| `tx_packet_id[31:0]`, `tx_time_ns[79:0]` | Captured on the first input transfer; later values are ignored. ID is opaque diagnostic identity, separate from media flow ID/time. Time is integration-supplied absolute nanoseconds; this module does not capture actual egress time. |
| `tx_abort` | Cancels only an incomplete input datagram. Queued/output frames remain. Ready is low during abort. An active abort reports reason 4; idle abort produces no event. |
| `cfg_valid/ready/error` | Atomic transaction. Ready is high outside reset/step, including partial input and queued output. Error pulses after an invalid transaction; the previous valid config remains. |
| `cfg_src/dst_mac`, `cfg_src/dst_ip`, `cfg_src/dst_port` | Committed path socket and externally resolved destination MAC. No ARP lookup is performed. Unicast requires `cfg_resolved=1`; zero/group MACs, zero IPs, IPv4 class D/E unicast IPs and zero ports reject configuration. Source MAC/IP must be unicast. |
| `cfg_multicast` | Group address must be in 239/8 and destination MAC must equal `01:00:5e` plus its low 23 bits. A wrong pair rejects configuration. Joining, reachability and collision policy belong to the integration. |
| `cfg_dscp[5:0]`, `cfg_udp_zero` | DSCP is copied exactly; ECN is zero. Configure 34 for the system default. UDP checksum is computed when zero=0; zero=1 explicitly selects the hardware-class checksum exception. Reset defaults zero=0. |
| `cfg_tagged`, `cfg_vlan_tci[15:0]` | Optional one local 0x8100 tag, including PCP/DEI. Tagged VID must be 1..4094. Untagged ignores TCI. No stacked/provider tags or VID 0 priority tags. |
| `cfg_path`, `cfg_epoch[31:0]` | Opaque path A=0/B=1 and external configuration epoch; captured with the network settings. Epoch has no scheduling semantics inside this module. |

Each datagram snapshots **the previous accepted configuration at its first
input transfer**. A simultaneous config commit and first byte use the old
configuration. New settings apply to the next datagram. Partial, queued and
stalled output packets keep their original settings. An unconfigured packet
remains rejected even if a configuration is accepted during its collection.
The integration must schedule committed flow changes and resolved ARP updates
before the intended first transfer. This adapter cannot infer media timestamp
or generation boundaries from a configuration epoch.

The adapter treats payload bytes as opaque. The frozen media engine supplies
its real header and sample packing. Its current TX emits path A in its media
header, so the tested composition uses path A. A path-B integration must supply
a correct path-B media copy upstream; `cfg_path` does not rewrite UDP bytes.

## Output and cancellation

| Ports | Contract |
| --- | --- |
| `mac_valid/ready/data/last` | Byte 0 is destination MAC. Exactly one complete frame, including padding to at least 60 bytes, excluding FCS. Last identifies the final padding/payload byte. Data, last, length and metadata remain stable while stalled. |
| `mac_frame_length[10:0]` | Exact output byte count, 60..1514 untagged or 60..1518 tagged. Valid only with `mac_valid`. |
| `mac_packet_id`, `mac_time_ns`, `mac_path`, `mac_epoch` | Original first-transfer identity/time and snapshotted path/epoch on every frame byte. These sidebands are not extra wire fields. |
| `mac_abort` | Asserted immediately during reset/step if an output frame is active. The external MAC **must cancel its current frame**, including any prefix already transferred. It must not add FCS to a cancelled prefix. |
| `accepted_count`, `sent_count`, `rejected_count` | Wrapping 32-bit counters: complete valid input commits, output last handshakes, and rejected EOF/active input aborts. Flushes do not create reject events or undo accepted counts. |
| `reject_valid/reason/packet_id` | One-cycle unbuffered diagnostic after rejection/active abort. Capture every cycle. Reasons: 1 unconfigured, 2 oversize, 3 invalid empty event, 4 explicit active abort. First detected input error persists until EOF; active abort reports 4. |

Reset flushes partial input, queued frames, output and configuration, and clears
counters. Clock step flushes all data and output, preserves accepted config and
cumulative counters, and cancels outstanding diagnostics on its edge. RAM is
never reset; ownership hides old data. Signals other than the gated handshakes
and `mac_abort` are meaningful only at their documented valid event.

No output can start before a valid EOF commits the complete datagram. Oversize
input drains without counter wrap or out-of-range RAM writes; only its first
1472 bytes can be stored. Missing EOF requires explicit abort/reset/step: there
is no invented timeout. It holds one bank until cancellation or EOF.

The external MAC supplies preamble, SFD, FCS, IFG and physical serialization.
It must support ready/valid stalls and frame cancellation. A MAC without that
contract needs an integration-owned bridge. A clock step can cancel a frame
that was valid before the step; it cannot retract an already sent frame.

## Wire offsets and storage

Let E=14 untagged or E=18 tagged, and L be the payload length.

| Field | Byte offset / value |
| --- | --- |
| Destination / source MAC | 0..5 / 6..11, network order |
| Untagged EtherType | 12..13 = 0x0800 |
| Tagged TPID / TCI / EtherType | 12..13 = 0x8100 / 14..15 / 16..17 = 0x0800 |
| IPv4 header | E..E+19; version/IHL 0x45, total length 28+L, ID = packet ID low 16 bits, DF=1, fragment offset=0, UDP protocol=17 |
| TTL / header checksum | E+8 = multicast 1 or unicast 64 / E+10..E+11 |
| UDP header | E+20..E+27; length 8+L, committed ports |
| UDP checksum | E+26..E+27; pseudoheader plus full UDP datagram, odd byte padded with zero for arithmetic only. Computed zero transmits 0xffff; explicit zero mode transmits 0. |
| UDP payload / Ethernet padding | E+28..E+27+L / zero bytes through frame length max(60,E+28+L) |

Each bank stores 1472 payload bytes plus packet metadata. Payload storage is one
inferred synchronous read port and one synchronous write port. Header generation
prefetches byte 0; following transfers read the next byte. Stalls hold the read
register and packet ownership. Output can transfer one byte per clock, with a
one-cycle inter-frame bubble. Simultaneous output completion/input commit is
supported. A full queue backpressures the next input packet; it does not drop a
packet or implement Ethernet PAUSE. A bank freed at an edge becomes available
on the following cycle. The active input bank plus committed banks never exceed
`PACKET_SLOTS`; depth 3 explicitly exercises non-power-of-two wrapping.

## Qualification and evidence

From the repo root:

```sh
nix develop --command python3 fpga/net_tx/tests/run.py --jobs 2
nix develop --command python3 fpga/net_tx/tests/run.py --output /absolute/output --jobs 2
```

`--fixtures-only` generates Rust fixtures and runs Clippy/rustfmt.
`--standalone-only` omits composition. Default output is ignored `.build/`.
The runner clears inherited `LD_LIBRARY_PATH`, `NIX_LDFLAGS`,
`NIX_CFLAGS_COMPILE` and `NIX_CFLAGS_LINK` only in child environments.

The independent Rust oracle generates complete frames with a wide word-oriented
checksum implementation. It uses actual `MediaHeader::encode`, `PayloadShape`
and `pack` for media examples, verifies all 22 official header vectors, and
checks the fixed RFC 1071 section 3 octets (`0001f203f4f5f6f7`, complement
`0x220d`) plus a fixed checksummed IPv4 header. There is no existing Rust
Ethernet TX API. The expected network bytes are independently constructed.

The corpus contains 280 cases: zero/odd/max lengths, tagged/untagged,
unicast/multicast low-23-bit mapping, custom ports, DSCP, both checksum modes,
computed-zero-to-ffff, repeated maximum-length carry cases and 128 varied cases.
Each standalone run adds 22 state/ownership scenarios. They cover held valid,
no-gap bursts, mixed minimum/MTU bursts, bank-full backpressure, simultaneous
commit/drain, config commit during collection/queueing and on the first byte,
invalid config retention, EOF errors, abort, reset and clock step, including
cancellation after a MAC prefix was transferred. Every compared frame carries
an ID with high bits set and time with bit 72 set; changed input metadata during
collection must not affect the output.

Six standalone runs cover depths 2/3/4 and continuous/stalled output. Six real
composition runs connect frozen `tunnel_media_engine` -> new TX -> frozen
`tunnel_net_rx`, at C2/C128, N3/96 kHz, with continuous and bounded stalls. They
compare the full Ethernet bytes and recovered payload/metadata against Rust.
This is generic same-clock logic composition. It makes no CDC claim.

The finite paced C128 runs feed 32 packets (12,288 samples) on a 50 MHz schedule
at 96 kHz. Stalled mode blocks frame output for 5 of every 64 cycles and RX
payload for 5 of every 61 cycles. Both runs must have zero source backpressure
and zero schedule lateness. A frame is 1210 bytes, or 309.76 Mbit/s of post-MAC
bytes at this packet rate. The 50 MHz 8-bit boundary has a 400 Mbit/s fabric
ceiling. This finite traffic test does not demonstrate physical 1 GbE or qualify
arbitrary stalls, indefinitely sustained traffic, or routed frequency.

Verilator uses `--assert -Wall`; C++20 uses `-Wall -Wextra -Werror` with no
project warning waivers. Rust Clippy denies warnings and rustfmt checks format.
Three fixture mutations separately corrupt expected payload bytes, expected
epoch metadata and expected UDP checksum bytes; each must fail the driver with
the expected error. Yosys runs `check -assert`, verifies a 5888-byte 8-bit clocked
1R/1W payload RAM at depth 4, and performs generic `synth_xilinx -family xc7`
mapping. Mapping is unconstrained and unrouted.

`results.json` schema 1 has `pass` (boolean), `status` (`passed`, `failed`, or
`fixtures_only`), `runs` (kind, pass, numeric counts), `totals`, `oracle`,
`mutations`, `synthesis`, `tools`, `commands` (argv/log/exit_code),
`sources_sha256`, `frozen_sources_sha256`, `fixtures_sha256`, and `inputs_frozen`.
A failed run writes pass=false plus `error`; partial runs omit unfinished fields.
`totals.bytes` is standalone compared frame bytes, including cancelled prefixes;
`totals.frame_bytes` is composition frame bytes; `totals.payload_bytes` is
composition roundtrip bytes. Frames count completed outputs only.
Logs, fixtures/manifest.json and synthesis netlists accompany this report.
`evidence/frozen-inputs.json` pins the existing core, RX, Rust media/types,
specification/vector and lockfile inputs. The runner checks those hashes before
and after qualification and rejects a changed TX source during the run.
`evidence/results.json` records the final local pass; rerun results always live
under the selected output path. Inputs and source results are frozen at handoff.

These checks qualify the generic adapter for integration tests. They do not
qualify a physical network, ARP/IGMP behavior, a routed bitstream, timestamp
accuracy, the Zybo board image or hardware execution. Those remain parent-owned.
