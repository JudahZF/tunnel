# Tunnel

Tunnel is the Quanta protocol for low-latency network audio between Quanta devices: 128×128 channels at 96 kHz, under 0.25 ms one way on FPGA devices and under 2 ms on PCs, over UDP/IPv4 with PTP timing and one master per system. The spec also defines DMX flows (for Photon), ST 2110-22 video streams (for Wavefront) and 256×256 host profiles under the same control plane; the library does not implement them yet ([plan](plans/2026-10-19-tunnel-v0-dmx-video-256.html)).

Status: **v0 draft**. The spec is draft 0.1. The Rust library implements it and passes its own tests. A [one-flow FPGA media test target](fpga/README.md) now implements payload RX, scheduled samples and TX, with injected time and a PS-controlled AXI test interface; board and Ethernet/PTP qualification remain open. The PC path has run only on Linux. The Linux sound card (a PipeWire driver) passes isolated release checks up to 128 channels at 48/96 kHz, with WirePlumber policy, plus a five-minute bit-exact stream. Later soak and short-matrix reruns exposed intermittent capture gaps and graph discontinuities. The host was also running unrelated builds during the later matrix reruns; the cause is not isolated. Repeatable qualification under load remains open. A full desktop/DAW session, an eight-hour recording and physical-network timing remain unverified. Protected flows (spec 03 section 9, 05 section 8.8: a main and a backup sender for redundant Lambda servers) are implemented in the library and pass their conformance tests and a simulated-system test; Phonon and Observer firmware for them is open.

| Document | Contents |
| --- | --- |
| [Plan](plans/2026-10-02-tunnel-v0-protocol-plan.html) | Targets, the design review of 2 October 2026, phases |
| [DMX, video and 256×256 plan](plans/2026-10-19-tunnel-v0-dmx-video-256.html) | Decisions of 19 October 2026: DMX and video under the Tunnel control plane, per-system queues, link admission, 256×256 mode. Research in [docs/research](docs/research/) |
| [Protected flows](plans/2026-11-05-tunnel-protected-flows-proposal.html) | **Accepted 5 November 2026** (as drafted). Main and backup flows from two senders for redundant Lambda servers. Its rules are in the spec (03 section 9, 05 section 8.8) |
| [Specification](spec/README.md) | Normative v0 spec: wire format, timing, A/B, control, routing, discovery, product channel, network, device profiles, conformance, CDDL, test vectors |
| [Architecture](docs/architecture.md) | Design of the Rust library and host runtime |

Tunnel replaces RTP/AES67-style audio between Quanta devices and does not interoperate with other protocols. AES67 and ST 2110-30 connect through the Qubit IO role. Qubit System Manager owns stream permissions: it writes an optional route policy, and the Tunnel master refuses routes that the policy does not allow (spec 05 section 8.6). With no policy, every route is allowed. The policy is admission control, not security. See the [product split](../plans/2026-10-02-quanta-product-split.html), sections 04 and 05.

## Crates

| Crate | `no_std` | Contents |
| --- | --- | --- |
| `tunnel-types` | yes | Identifiers, media time, CBOR data model, constants, HMAC |
| `tunnel-media` | yes | Media header, payload, packetiser, receive buffers, A/B merge |
| `tunnel-ptp` | yes | PTP messages, Tunnel Announce TLV, BMCA, clock state machine, servo |
| `tunnel-control` | yes | Control envelope and messages, retries, duplicate cache, adoption crypto, mDNS TXT |
| `tunnel-routing` | yes | Flow building, latency budget, staged commit, master and device authority, preflight |
| `tunnel-product` | yes | Product control channel |
| `tunnel-core` | yes | One facade over the six crates above |
| `tunnel-os` | no | The few OS calls that std and socket2 do not wrap (`unsafe`, like the PipeWire driver calls of `tunnel-pipewire`) |
| `tunnel-host` | no | Data plane runtime: UDP and simulated networks, software PTP clock, media cycle, threads and simulation scheduler; for the hardware class the PS driver of the PL MAC (`mac`) and the MAC-timestamp time base of the PTP driver |
| `tunnel-device` | no | Control plane, `Device` and `Client` API, `SimSystem` for multi-device tests |
| `tunnel-pipewire` | no | The Linux sound card: two PipeWire nodes that Tunnel media time drives (Linux only) |
| `tunnel-cli` | no | The `tunnel` command |
| `tunnel-conformance` | no | Test vector generator (`tunnel-vectors`) and vector checks |

The core crates are sans-IO: they take time, random bytes and datagrams as inputs and return actions. The same code runs in the threaded runtime on real sockets and in a deterministic simulator.

## Build

On NixOS, build inside the dev shell. It pins Rust 1.95 and the Cortex-M/ARMv7-A targets.

```sh
nix develop
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p tunnel-core --target thumbv7em-none-eabihf   # the core builds without std
cargo run -p tunnel-conformance --bin tunnel-vectors -- --check
cargo run -p tunnel-cli -- --help
```

The production end-to-end test (`crates/tunnel-cli/tests/production.rs`) runs two devices on real UDP sockets in a private network namespace. It is ignored by default because it needs real-time thread priority (`RLIMIT_RTPRIO`). Run it with `--include-ignored` on a machine that grants it.

The sound card test (`crates/tunnel-cli/tests/sound_card.rs`) loops a signal through the PipeWire nodes and another device, with a private PipeWire daemon in a private namespace, and checks that it comes back bit-exact. It is ignored by default because it needs the PipeWire tools (`pipewire`, `pw-play`, `pw-record`, `pw-link`). Like the production test, it passes reliably only with real-time priority.

## Isolated Linux qualification

Run the release audio matrix and the strict network-latency checks:

```sh
nix develop -c python3 tools/test_linux_sandbox.py --case all
nix develop -c python3 tools/test_linux_sandbox.py --case soak --soak-seconds 300
```

The runner requires Docker. It builds the tests, checks real-time scheduling in
an isolated container, and runs each case with a private network, PipeWire
instance and (when enabled) D-Bus/WirePlumber session. It uses a read-only root
filesystem and source/tool mounts, with only `NET_ADMIN` for the private
loopback interface. It does not connect to the host audio server or sound
devices. Logs and per-case results are printed under a temporary evidence
directory; use `--output PATH` to choose one.

`--case private`, `policy`, `latency`, or `soak` selects a subset. The normal
matrix has eight sound-card cases and network-latency checks at 8 and 128
channels. The soak streams 128 channels at 96 kHz through bounded buffers;
its stdio feeder uses FIFO priority 40, below PipeWire and Tunnel threads;
it does not write a long WAV file. Use release builds for high-load checks:
expanded debug runs missed capture frames on the development host.

The integration tests also support `TUNNEL_TEST_CHANNELS` (1–128); the
sound-card test supports `TUNNEL_TEST_RATE` (48000 or 96000),
`TUNNEL_TEST_SECONDS`, `TUNNEL_TEST_WIREPLUMBER`, and
`TUNNEL_TEST_SOAK_SECONDS`. Set `TUNNEL_TEST_KEEP_ARTIFACTS` to retain a
successful private fixture. Failures retain their fixture by default.
Direct namespace runs still need real-time permission; the Docker runner
supplies a real-time limit of 95 without changing the host setting.

The 1.5 ms network presentation result is from real UDP on one machine's
loopback. It is separate from the PipeWire app-loop offset and from physical
NIC/switch measurements. These checks do not qualify macOS, Zynq PS or FPGA.

Build the FPGA logic test target and static ARMv7 Linux binaries:

```sh
nix develop -c python3 fpga/tools/test_target.py
cargo build -p tunnel-core --target armv7a-none-eabi
```

The CLI links without PipeWire. The [test target guide](fpga/README.md) covers
Rust/RTL comparisons, AXI tests, XC7 mapping and optional reference IP routing.
The board image, Linux boot/ABI, PS interconnect timing, PHY routing, DMA,
timestamp accuracy and combined mixer fit still need verification.

## Linux sound card

`tunnel run --app pipewire` shows the device to PipeWire as two nodes (spec 09 section 5.5): `tunnel.<name>.capture` (`Audio/Source`) carries the first `--sink` endpoint from the network, and `tunnel.<name>.playback` (`Audio/Sink`) carries the first `--source` endpoint to the network. The capture node drives its PipeWire graph on Tunnel media time, so the card converts no sample rate. The nodes appear when the device is adopted, at the system rate.

```sh
tunnel run --name studio-pc --interface 192.168.10.20/24 --state-dir ~/.local/state/tunnel \
    --sink from-net:8 --source to-net:8 --app pipewire --quantum 128 --safety 32
```

`--quantum` sets the PipeWire cycle Q in frames. The audio that apps play gets media timestamps 2Q + `--safety` frames after the capture block of the same cycle: a loop through a PipeWire app adds that much latency, which `tunnel run` prints. Give the process real-time priority (for example `@audio - rtprio 95` in `limits.conf`) so that the cycles start on time. `--no-default-features` builds the CLI without PipeWire.

## Users

| User | Use |
| --- | --- |
| Qubit | FPGA network engine; replaces the RTP/AES67-style I/O in the Qubit 2 mixer plan. |
| Lambda | 128×128 network audio for the mixer on Qubit 2; later, federation across several Qubits. |
| Entangle | Named fabric endpoints: packs, groups, programs and returns. |
| Coherence (playback switcher) | Streams from primary and backup playback systems, using A/B and atomic commits. |
| Observer (personal monitor) | Endpoints subscribe to Lambda stems. |
| Superposition (option) | A Mac running VST3 plug-ins as an external Lambda insert. |

## Open items

- Where the IO role runs in a Lambda system with a single Qubit 2 (split plan question 5; Qubit owns it).
- Stream permissions: the route policy is specified and implemented (spec 05 section 8.6). Qubit System Manager does not use it yet. Product channel permissions remain deferred.
- Spec decisions waiting for sign-off: listed at the end of `docs/architecture.md`.
