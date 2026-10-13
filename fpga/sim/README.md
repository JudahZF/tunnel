# Media RTL differential tests

Run from the repository root in the FPGA development shell:

```sh
nix develop -c python3 fpga/sim/run.py --output /tmp/tunnel-fpga
```

The default suite runs 18 media profiles and the exact time converter. Each runs
with continuous transfers and deterministic input bubbles/output stalls. Builds
use Verilator `-Wall --assert` and C++20 `-Wall -Wextra -Werror`.

Expected bytes, signed samples, missing-sample flags, and counters come from real
Rust `MediaHeader`, packing APIs, `Receiver`, `TxFlow`, and PTP/media time APIs.
A second real receiver with nonzero marker samples identifies sample presence,
including valid zero samples. The harness rejects intentional changes to a
capture sample, TX byte, receiver counter, and time-conversion result.

| Profiles | Rate | N | Channels | L | Internal time |
| --- | --- | --- | --- | --- | --- |
| `c2`, `c128`, `n3-c1`, `n3-c3`, `n3-c161` | 96 kHz | 3 | 1/2/3/128/161 | 16 | Hardware D=0 |
| `n6-c1`, `n6-c3`, `n6-c4`, `n6-c80` | 96 kHz | 6 | 1/3/4/80 | 16 | Hardware D=0 |
| `n12-c1`, `n12-c6`, `n12-c40` | 96 kHz | 12 | 1/6/40 | 24 | Hardware D=0 |
| `n24-c1`, `n24-c20` | 96 kHz | 24 | 1/20 | 48 | Hardware D=0 |
| `host-48k` | 48 kHz | 12 | 4 | 72 | Host cycle N12; exact hardware D=0 |
| `d5000` | 96 kHz | 3 | 2 | 16 | Hardware D=5000 ns |
| `d500000` | 96 kHz | 3 | 2 | 16 | Hardware D=500000 ns; epoch saturation |
| `host-cycle-48k` | 48 kHz | 12 | 4 | 73 | Host cycle N12; exact hardware D=20834 ns |

All profiles use a 16-packet ring. The suite covers the exact N/C shapes of all
25 packing vectors, plus one channel at every N and the maximum channel counts
161/80/40/20. Every signed edge value is tested even in one-channel/N3 packets.

The committed sets are 22 media-header, 25 payload-packing, 36 media-time, and
12 A/B-merge vectors: 95 unique IDs. Header tests include zero-byte UDP via
`rx_empty`. The header is exact; the payload uses the selected profile. Packing
vectors use their exact committed payloads in matching profiles. A/B traces
replay stable chronological arrivals before equal-time presentations, compare
every sample, and advance through the final loss decision. The 48 kHz/N12/C4/L72
case keeps its actual profile and large absolute time.

Nanosecond trace fields use decimal unsigned 128-bit parsing into the core's
80-bit ports. Tests include legal absolute PTP times above u64 nanoseconds.
Clock-step tests use `Receiver::clock_step()` and `TxFlow::restart()`: a stalled
capture frame, two held TX packets, and partial RX/TX data are flushed while
configuration and cumulative counters survive. Explicitly flushed output
expectations are counted separately from completed transfers.

The `c128` profile also sends 64 packets with each 128-channel source frame paced
at 96 kHz on a 50 MHz simulation clock. Continuous mode requires each frame to
complete before the next sample handoff. Stalled mode reports missed handoffs.
A separate eight-packet burst checks both-bank FIFO order and requires source
backpressure when both packet banks fill.

## Artifacts and narrower runs

```sh
# Generate and verify real Rust fixtures; no RTL PASS is claimed.
python3 fpga/sim/run.py --fixtures-only --output /tmp/tunnel-fixtures

# Legacy channel selection remains supported.
nix develop -c python3 fpga/sim/run.py --channels 2 --channels 128 --output /tmp/tunnel-small

# Select profiles; the time converter still runs.
nix develop -c python3 fpga/sim/run.py --profile host-48k --profile d5000 --output /tmp/tunnel-focused

# Record bounded VCDs; default bound is 20000 cycles per file.
nix develop -c python3 fpga/sim/run.py --waves --wave-cycles 20000 --output /tmp/tunnel-waves
```

`coverage.json` records committed set hashes, per-vector canonical JSON hashes,
verified/replayed IDs, per-mode passed counts, source/trace hashes, profile
parameters, comparison totals, and waveform paths/hashes. It reports partial
coverage for selected profiles and zero RTL passes for fixtures-only runs. A
source change during verification fails the run. Each profile directory contains
its `trace.txt`, `manifest.json`, build, and continuous/stalled logs. Waveforms
cover the clock-step case and the time converter's bounded initial command run.

The converter under `fpga/time` checks all 36 official vectors directly in RTL,
plus 520 deterministic supplemental cases. It accepts full PTP seconds48/ns32
values, rejects malformed seconds via its wider 64-bit command input, and
reports range/overflow errors. Floor PTP-to-media takes 64 divider cycles; ceil
media-to-PTP takes 128. Responses remain stable under backpressure. Serial
restoring division and reduced constant shift/add fractions use no division or
multiplication operators. Both directions have reset-cancellation tests.

These are port-level simulation results. The paced TX case is a bounded 64-packet
case; it does not qualify sustained RX/TX wire rate, Ethernet framing, DMA,
physical clock recovery, or the board. N/C/L/rate/D remain build parameters.
Runtime variable profiles, flow maps, and multiple-flow routing are outside this
harness. Runtime/compiler environment cleanup applies only to child processes.
