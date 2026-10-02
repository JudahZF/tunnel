# Tunnel

Tunnel is the Quanta protocol family for low-latency network audio between Quanta devices. **It is not specified yet.** This file records the context and decisions so far, so that design work can start from them.

## Decisions so far

- Tunnel **replaces** RTP/AES67-style audio between Quanta devices. It does not try to interoperate with other protocols.
- External protocols such as AES67 and ST 2110-30 (with ST 2022-7) connect through a **Qubit IO role**, which converts between Tunnel and those protocols.
- Tunnel moves audio. It does not decide who may subscribe to a stream: Qubit System Manager owns stream permissions. Products own what the audio means.

See the [Quanta product split](../plans/2026-10-02-quanta-product-split.html), sections 04 and 05.

## Expected scope

These are the areas the split plan assigns to Tunnel. None of them is designed yet.

- Audio packet format and timing.
- Clock distribution and sample alignment between devices.
- Stream naming, discovery, publish and subscribe.
- A/B network redundancy and how receivers merge both paths.
- A declared latency for each stream.
- A conformance test suite that every implementation passes.

## Expected users

| User | Use |
| --- | --- |
| Qubit | FPGA network engine; replaces the RTP/AES67-style I/O in the Qubit 2 mixer plan. |
| Lambda | 128×128 network audio for the mixer on Qubit 2; later, federation across several Qubits. |
| Entangle | Named fabric endpoints: packs, groups, programs and returns. |
| Coherence (playback switcher) | Streams from primary and backup playback systems. |
| Observer (personal monitor) | Endpoints subscribe to Lambda stems. |
| Superposition (option) | A Mac running VST3 plug-ins as an external Lambda insert. |

## Constraints from current plans

- Qubit 2 / Z7020 target: 96 kHz audio, 128×128 streams over 1 GbE, an 8 MiB DDR media reserve, and no local audio I/O. See `../qubit/plans/2026-09-24-qubit-2-mixer-plan.html`.
- Lambda's latency target is below 1 ms from FPGA input handoff to output handoff, **excluding** network buffering. Tunnel's per-stream latency fills that gap.

## Open questions

1. Raw Ethernet (layer 2) or UDP/IP?
2. PTP or a Tunnel-native clock?
3. Target latency per hop and the smallest packet time.
4. Audio only, or also control and video later?
5. Where the IO role runs in a Lambda system that has a single Qubit 2.
