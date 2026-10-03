# Tunnel

Tunnel is the Quanta protocol for low-latency network audio between Quanta devices: 128×128 channels at 96 kHz, under 0.25 ms one way on FPGA devices and under 2 ms on PCs, over UDP/IPv4 with PTP timing and one master per system.

Status: **v0 draft**. The spec is draft 0.1. The Rust library implements it and passes its own tests, but no FPGA implementation exists yet and the PC path has run only on Linux.

| Document | Contents |
| --- | --- |
| [Plan](plans/2026-10-02-tunnel-v0-protocol-plan.html) | Targets, the design review of 2 October 2026, phases |
| [Specification](spec/README.md) | Normative v0 spec: wire format, timing, A/B, control, routing, discovery, product channel, network, device profiles, conformance, CDDL, test vectors |
| [Architecture](docs/architecture.md) | Design of the Rust library and host runtime |

Tunnel replaces RTP/AES67-style audio between Quanta devices and does not interoperate with other protocols. AES67 and ST 2110-30 connect through the Qubit IO role. Qubit System Manager owns stream permissions (deferred in v0). See the [product split](../plans/2026-10-02-quanta-product-split.html), sections 04 and 05.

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
| `tunnel-os` | no | The few OS calls that std and socket2 do not wrap (the only crate with `unsafe`) |
| `tunnel-host` | no | Data plane runtime: UDP and simulated networks, software PTP clock, media cycle, threads and simulation scheduler |
| `tunnel-device` | no | Control plane, `Device` and `Client` API, `SimSystem` for multi-device tests |
| `tunnel-cli` | no | The `tunnel` command |
| `tunnel-conformance` | no | Test vector generator (`tunnel-vectors`) and vector checks |

The core crates are sans-IO: they take time, random bytes and datagrams as inputs and return actions. The same code runs in the threaded runtime on real sockets and in a deterministic simulator.

## Build

On NixOS, build inside the dev shell. It pins Rust 1.95 and the bare-metal target.

```sh
nix develop
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p tunnel-core --target thumbv7em-none-eabihf   # the core builds without std
cargo run -p tunnel-conformance --bin tunnel-vectors -- --check
cargo run -p tunnel-cli -- --help
```

The production end-to-end test (`crates/tunnel-cli/tests/production.rs`) runs two devices on real UDP sockets in a private network namespace. It is ignored by default because it needs real-time thread priority (`RLIMIT_RTPRIO`). Run it with `--include-ignored` on a machine that grants it.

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
- Stream permissions: deferred in v0 (plan section 13, question 7).
- Spec decisions waiting for sign-off: listed at the end of `docs/architecture.md`.
