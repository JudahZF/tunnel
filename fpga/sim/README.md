# FPGA media differential verification

From the repository root, inside the FPGA development shell:

```sh
python3 fpga/sim/run.py
```

The runner builds `tunnel-fpga-oracle` through Cargo's automatic binary discovery,
generates fixtures for N3/C2/L16/96k and N3/C128/L16/96k, compiles
`tunnel_media_engine` and runs each build with continuous transfers and bounded
input/output stalls. No Python packages are required. The parent supplies Cargo,
Verilator, a C++ compiler and make through the development shell.
Verilator runs with strict `-Wall`; C++ uses C++20 and `-Wall -Wextra -Werror`.
There are no warning waivers.
Simulator subprocesses remove the inherited `LD_LIBRARY_PATH` so T3 application
libraries cannot override the Nix executable's compiled runtime paths.
The standalone C++ build also removes inherited `NIX_LDFLAGS`,
`NIX_CFLAGS_COMPILE` and `NIX_CFLAGS_LINK` and forces make to rebuild its objects. This prevents T3's
host `/usr` search paths or older objects from mixing host and Nix libc versions.

```sh
# Prepare vectors and traces while the RTL or simulator is unavailable.
python3 fpga/sim/run.py --fixtures-only
# Select one channel count, or select both by repeating --channels.
python3 fpga/sim/run.py --channels 2 --jobs 4
# Generate a trace directly after building the binary.
cargo run --locked -p tunnel-conformance --bin tunnel-fpga-oracle -- fpga/sim/.build/c2 2
```

Generated files live in ignored `fpga/sim/.build/`. Each configuration has a
`manifest.json` with exact scenario names, stimulus/expectation counts and scope,
a human-readable `trace.txt`, a Verilator `obj/` build and separate continuous
and stalled logs. All failures return nonzero and identify the scenario, fixture
line, simulation cycle, expected value and actual value. A successful run prints
the exact number of compared samples, bytes, packets and counter snapshots.
It also reports the queued TX bytes discarded by the reset test. Those discarded
bytes are generated expectations, but are not completed output comparisons.
The runner cross-checks the driver's totals against the generated manifest and
requires three deliberate sample/byte/counter corruptions to fail with exit 1.

## Reference and vector boundary

`tunnel-fpga-oracle` calls the actual `tunnel-media` `MediaHeader`, `PayloadShape`,
`pack`, `unpack`, `pack_test_pattern`, `Receiver` and `TxFlow` APIs. It does not
implement a second receiver or packetizer. Every generation checks all **22
official header vectors and 25 official packing vectors** against their committed
JSON expectations before it writes a trace.

All **21 nonempty header vectors** are replayed at the RTL port with an
engine-shaped payload. This includes reserved flag bits, version/type/flow
validation order and maximum wire fields. A timestamp that cannot fit the
target's 64-bit nanosecond timeline is rejected. The empty UDP header vector is
checked in Rust only: this byte-stream interface has no zero-byte frame marker.

Only official packing vectors with the exact compile-time N/C are replayed in
RTL. C2 has **six** such vectors: worked-example pack/unpack, short/long/empty
payload length rejection and the two-channel pattern. The header supplies the
frame even when its payload is empty. No committed packing vector has N3/C128;
that build runs the same custom traffic traces at 128 channels. Other packing
shapes remain Rust vector checks and are not claimed as RTL coverage.

Capture values and counters come from `Receiver::receive`, `advance`, `present`
and its counters. TX byte streams come from `TxFlow::send`. A second real receiver
gets the same datagrams, with valid-size payloads replaced through `pack` with
nonzero markers. Its `present` result determines `sample_missing`. This tests
valid zero samples without using zero audio as a loss indicator.

The narrow hardware adapter has extra behavior around these pure APIs: reset
recreates both reference halves; invalid time gates RX and presentation and
pauses a queued TX packet; gated RX counts invalid. Single-flow configuration
rejection follows `fpga/INTERFACE.md`. These adapter checks are stated explicitly
rather than attributed to `Receiver` or `TxFlow`.

## Lasting checks

The traces cover A-first and B-first acceptance, different duplicate payloads,
loss and missing audio, channel/sample order and signed 24-bit boundaries,
valid zeros, TX split across source frames, capture-to-TX loopback, future
generation selection before activation, old-generation presentation, invalid
packet atomicity, oversize input, stale ring tags, long idle loss catch-up,
partial RX/TX reset, stalled TX reset, clock-invalid behavior and re-arming.

The exact boundaries are:

- `arrival == instant(t-N)-1ns` rejects; earliest equality accepts.
- `arrival == instant(t+L)` accepts or duplicates; `+1ns` is late.
- Late validation precedes duplicate validation.
- Loss is unchanged at `instant(t+2L)`; `+1ns` decides the missing slot.
- A late copy received through loss equality prevents lost accounting while
  still presenting missing audio.
- Generation is chosen by packet/source time across the commit boundary.

Every accepted output transfer compares all ports, including channel, time,
last and missing metadata. While stalled, valid and data/metadata must remain
stable. Deterministic source bubbles are at most three cycles, capture readiness
stalls at most four cycles, and TX readiness stalls at most five cycles. An
explicit queued-TX reset test holds readiness until reset. Each handshake/drain
has a 20,000-cycle limit; the full run has a 20-million-cycle limit.

MAC/IPv4 validation, the PTP servo, changing N/C/L at commits, hardware timing
closure and actual board wiring remain outside this verification target.
