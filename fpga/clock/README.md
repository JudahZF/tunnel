# Disciplined fabric time and event association

`rtl/tunnel_disciplined_clock.sv` is a local time actuator, exact media sample
scheduler, coherent snapshot interface, and two bounded timestamp queues.
`tunnel_ptp::ClockMachine` and its Rust servo remain on PS. Hardware does not
perform BMCA, authentication, delay filtering, or servo estimation.

All ports use the same `clk`; `rst` is synchronous. The default reference is
**125,000,000 Hz**, an explicit assumption, not proof of a Zybo clock source.
`REF_HZ` may be 1 MHz through 1 GHz. The runner exercises 125 MHz, 100 MHz,
122.88 MHz and **25 MHz**. A PS FCLK or other reference must be configured at the selected
frequency, and any CDC bridge must transfer each whole command and response.
The Zybo Z7-10's verified PS FCLK choices are 100/25/50 MHz; selecting or deriving
125 MHz requires separate board integration and timing constraints. The parent
has built a Zybo Z7-10 image with nominal 25 MHz PS/PL clocking; compose this
module with `REF_HZ=25000000` for that image. This does not measure the physical
reference frequency or establish PTP accuracy.

## Command contract

There is no physical PS address assignment. A PS bridge must stage all command
fields, then issue one `cmd_valid && cmd_ready` transfer. It must hold the fields
while stalled. One registered response is produced and held until
`cmd_rsp_valid && cmd_rsp_ready`; a new command can replace a consumed response
on that edge. Rejected commands leave time, rate, epoch, validity and frequency
unchanged; normal clock ticks continue. Commands apply on their transfer edge.
A valid FREQUENCY command prepares its rounded increment using 30 multiply
cycles and 128 divide cycles, with one start cycle. It accepts on the following
edge (160th edge including start); hold all command fields and valid throughout.
The old increment, reference ticks, samples and timestamp capture continue
during preparation. SEED and STEP use exact serial conversion and accept on
the 513th edge including start. STEP predicts that edge's pre-tick reading
using the 512 intervening increments; it does not freeze the clock or apply
the delta to a stale reading. No other command can be issued while the
producer is holding a pending command. STATE and immediate validation errors
have no preparation delay. STEP range errors return after its preparation.

| `cmd_op` | Fields used | Effect |
| --- | --- | --- |
| 0 SEED | seconds64, nanoseconds32, rate96, epoch32, state3, time_valid | Validate 48-bit seconds and ns < 10^9; load integer time; derive exact media seed in hardware; reset fractional phase; pulse `clock_step`; flush old events. |
| 1 STEP | signed delta_ns128 | Add delta to the **pre-edge** current integer ns, retain fraction, validate full PTP range, derive exact media seed; pulse `clock_step`; flush old events. |
| 2 FREQUENCY | signed frequency_ppt64 | Apply nominal rate × (1 + ppt / 10^12), with ±500,000,000 ppt bounds. The transfer-edge tick uses the old increment; later ticks use the new increment. Time and sample phase remain continuous. |
| 3 STATE | state3, time_valid, epoch32, rate96 | Explicit PS state and validity. The rate must match the existing rate. An epoch change or entry to off flushes timestamp queues and increments the timeline, without stepping time or media. |

State encodings 0..5 match `tunnel_types::ClockState`: listening, acquiring,
locked, holdover, claiming, master. Encoding 6 is off; 7 is rejected. Locked,
holdover, claiming and master require validity; off requires invalidity.
PS must initialize local time before asserting system validity. Local time can
be initialized while system validity remains false, for acquisition timestamps.
**SEED and STEP are rejected while the current state is master or claiming.**
PS must leave that state first. Holdover preserves the applied frequency;
PS can explicitly apply the Rust servo's holdover frequency action.

`ClockAction::SetFromRealTimeClock` maps to SEED with a PS-supplied TAI reading.
`ClockAction::Step { delta_ns }` maps to STEP without a read-modify-write race.
`ClockAction::Frequency(FrequencyAdjust(ppt))` maps to FREQUENCY, in the API's
actual units. PS must map state outputs and `ClockMachine::time_valid()` to
STATE, including validity becoming true after acquisition's first step.
Apply Rust outputs in order; in particular seed the RTC before entering master.

| Response error | Meaning |
| --- | --- |
| 0 | Applied |
| 1 | Unsupported operation |
| 2 | Seed/step attempted while master or claiming |
| 3 | Invalid seconds/ns, negative step result, or step beyond maximum PTP time |
| 4 | Uninitialized or PTP-overflowed time cannot step or become valid |
| 5 | Frequency outside ±500 ppm |
| 6 | Rate mismatch in STATE |
| 7 | Invalid state/validity combination |
| 8 | Timeline generation exhausted |

A SEED is a system initialization or time discontinuity; it can change the
rate. Ordinary system-rate changes are forbidden by TIME-05: PS may use a new
rate only for a newly created/adopted system, with the media engine flushed.

## Exact time, sample phase and limits

The live timestamp contains 48-bit seconds, normalized 32-bit nanoseconds,
and 32 fractional bits. `now_ns[79:0]` is the whole integer nanoseconds value
and fits the entire PTP range; it must not be narrowed to 64 bits. No normal
frequency or state action resets the fractional phase.

The increment, in nanoseconds × 2^32 per reference cycle, is

```text
round_nearest(10^9 × 2^32 × (10^12 + adjustment_ppt) / (REF_HZ × 10^12))
```

The fractional LSB is 2^-32 ns = 0.232830644 attoseconds. At 125 MHz the nominal
increment is exactly 8 ns; ±200 ppm and ±500 ppm are accepted. Increment
quantization is at most 2^-33 ns per cycle, or **0.014551916 ns/s** at 125 MHz
(14.551916 ppt), and at most 1.257286 µs/day. Adjacent achievable increments
differ by 29.103830 ppt at that reference. These are arithmetic limits only;
they exclude reference oscillator drift, servo error, capture latency and CDC.
At 25 MHz the nominal increment is exactly 40 ns, the drift bound from increment
rounding is 0.002910383 ns/s (0.251457 µs/day), and the worst +500 ppm edge
alignment delay is <40.02 ns. These remain nominal arithmetic bounds.

SEED and STEP derive `m = seconds × R + floor(ns × R / 10^9)` exactly.
The next edge is at `ceil((m+1) × 10^9 / R)`. A rational remainder scheduler
then advances its exact fixed-point distance to that integer threshold without
accumulated period rounding. The 48-bit Q32 countdown holds less than 2^16 ns;
seed conversion derives it, so arbitrary inconsistent time/media seeds cannot
enter the clock.
Every emitted edge increments the 64-bit `media_time` once; its new value is
the index to transfer to the media engine. The edge occurs on the first
reference cycle whose **new** time reaches that ceil instant, less than one
increment after it (at 125 MHz, <8.004 ns at +500 ppm). The seed's current
sample is not replayed. Reference ticks, media phase, and the counter continue
while invalid, but `sample_edge` is suppressed. Revalidating does not replay
old samples. A local media overflow remains invalid until a new seed/step.

A PTP time that cannot convert to media64 still seeds successfully: full PTP
time remains usable, `media_overflow=1`, `media_valid=0`, and no sample edge is
emitted. The invalid media output is zero. Reaching media64's maximum stops
media advancement and gates future edges; it never wraps. PTP seconds overflow
freezes the last valid reading and clears system validity. `time_overflow` and
`media_overflow` are explicit diagnostics; do not interpret an invalid output
as a successful wrapped or saturated conversion.

`clock_step` is a one-cycle pulse after every successful seed/step. The parent
media engine must use it to discard old timeline media while retaining its
configuration and counters, and must gate transfers during that pulse.
`timestamp_flush` also pulses on an epoch change or entry to off. The 64-bit
timeline increments on each flush; overflow rejects the changing command.
Reset clears all queues, validity and diagnostics. PS must discard its own
pending timestamp associations and CDC buffers on reset.

## Coherent snapshots

A snapshot request uses ready/valid. The response captures seconds, ns,
fraction, media, validity, state, frequency, epoch and timeline from one
**pre-edge** reading. All response fields remain stable while held. A held
snapshot can survive a later clock step; its timeline identifies the old
reading. PS must compare that timeline before using it with current events.

## Bounded RX/TX association

RX and TX use separate `EVENT_DEPTH` FIFOs, so both captures can transfer on
one edge. A transferred event latches the entire supplied identity, path,
message type, sequence, cookie, epoch, timeline, time validity and pre-edge
timestamp. Heads remain stable while held. Full queues backpressure each
producer; a simultaneous pop can make room for a push, including depth 1.
All depths ≥1 are supported, including non-powers of two.

The packed `rx_timestamp_data` / `tx_timestamp_data` record is 374 bits:

| Bits | Field |
| --- | --- |
| 31:0 | fractional ns |
| 63:32 | integer nanoseconds within second |
| 111:64 | PTP seconds48 |
| 112 | system time_valid at capture |
| 176:113 | opaque association cookie64 |
| 192:177 | PTP sequenceId16 |
| 196:193 | PTP messageType4 |
| 197 | path A=0 / B=1 |
| 277:198 | sourcePortIdentity80 (clockIdentity64 then portNumber16) |
| 309:278 | Tunnel epoch32 |
| 373:310 | local timeline64 |

`TxTimestampKey { path, message_type, sequence_id }` maps directly to the
corresponding fields; the identity/cookie protect reuse and pending packet
association. RX identities must be the packet's sourcePortIdentity. Drivers
must reject a result from an old timeline and handle sequenceId wrap using the
identity/path/cookie, not sequence alone. These inputs are trusted adapter
metadata; packet validation and correlation policy belong to the adapter/PS.

Captures require initialized local time, but not system validity: this permits
PTP acquisition. Their validity flag remains attached to the captured reading.
Sample transfer always requires `media_valid`. On seed, step, epoch change or
off entry the queues flush on the same edge and event ready/output valid are
gated low, so an old head cannot transfer across a timeline change.

A stalled ready/valid producer does **not** count as an overflow. A physical
capture boundary that cannot stall must pulse `*_event_dropped` for each
irretrievably lost event. This sets sticky overflow and increments a saturating
32-bit drop count, including drops reported on a flush edge. A separate
saturating flushed count reports queued records discarded by timeline changes.
Drop and flushed counters survive steps and clear on reset.

## PHY capture integration gate

The event input transfer edge is this module's **fabric capture boundary**.
The FIFO does not timestamp the PHY. Real hardware-class PTP requires a MAC/PHY
adapter that binds the actual receive/transmit boundary to a frame key and
accounts for measured fixed latency. Choose a precise boundary (for example,
the first SFD byte at a synchronous MAC receive/transmit interface), measure
RX and TX latency separately for each path/speed, and retain the frame cookie
through parsing/serialization. For RX, packet identity becomes known after
SFD: the adapter must preserve the original capture and associate the later
decoded identity; simply pulsing this input after parsing timestamps the parser,
not the SFD. Such an adapter must supply a calibrated capture interface or
extend this block with a bounded earlier-capture/later-key join. This module's
current event ports require the identity and boundary timestamp transfer to
be coherent; they do not implement that later join or PHY latency correction.
`fpga/mac` implements that adapter for RGMII at 1000 Mb/s: it captures this
module's time at the SFD, joins the later PTP identity, and keeps its own
bounded queues with this record layout (`fpga/mac/README.md`).

The Zybo Z7-10's onboard PHY is on PS MIO. It is not connected to a PL MAC by
these files. A measured supported PS timestamp mechanism, or a separately
wired PL MAC/PHY, is therefore an integration gate. No PHY timestamp accuracy,
hardware latency class, synchronized converter clock, or on-board operation
is claimed by passing these simulations. `sample_edge` is a fabric enable,
not a generated low-jitter audio clock.

## Checks and evidence

```sh
nix develop --command python3 fpga/clock/tests/run.py
cargo clippy --locked -p tunnel-conformance --bin tunnel-fpga-clock-oracle -- -D warnings
```

The runner clears child `LD_LIBRARY_PATH`, `NIX_LDFLAGS`, `NIX_CFLAGS_COMPILE`
and `NIX_CFLAGS_LINK`. Verilator `--assert -Wall` has no warning suppression;
the C++20 testbench builds with `-Wall -Wextra -Werror`. Generated per-reference
fixtures, logs and `evidence.json` are under ignored `fpga/clock/.build/`.
The independent C++ model uses 128-bit integer arithmetic to check every
cycle's full time, fractional phase, ceil sample edge, media count, status,
queue record and snapshot. Rust fixtures come from actual `PtpTimestamp`,
`ClockMachine`, `ClockAction` and `FrequencyAdjust` APIs, including a real
servo at ±200 ppm with ideal two-step Sync/E2E delay exchanges and holdover.
The official converter's 36 vectors remain owned by the time verification
agent. That converter is validated/frozen; this module derives its own exact
seed and does not depend on the converter's handshake or availability.

`tests/synth_ooc.tcl PART REF_HZ OUTPUT` optionally builds and routes this
module alone, with an explicit clock, 2 ns input delay and zero output delay.
These abstract OOC constraints must be replaced by the integrated bridge's
actual synchronous register paths. It does not assign board pins or prove
integrated board timing. Inspect its setup/hold and
resource reports before including the actuator in an integrated board build.

The frozen run on 8 October 2026 passed all four simulation configurations:
4,679,048 checked cycles, 5,345 sample edges, 4,920 timestamp captures,
13,704 held/current queue-head comparisons, 2,360 command results including
180 rejections, and 228 timeline flushes. Each reference compared 28 exact
Rust seed fixtures, 4 real ClockMachine step actions, 446 frequency fixtures
(441 ClockMachine outputs and 5 explicit FrequencyAdjust bounds), and 10 state
actions. See `VERIFICATION.json` for per-reference counts and source hashes.

Vivado 2025.2 routed this block alone on `xc7z010clg400-1` at **25 MHz**:
3,035 LUTs, 2,853 registers, 0 BRAM, 0 DSP; WNS +23.441 ns and WHS +0.069 ns,
with no failing setup/hold endpoints. The latest 100 MHz reference route
missed setup by 1.107 ns. Use `REF_HZ=25000000` in the parent's Zybo hardware
test shell. Integrated timing, physical clock measurement, MAC/PHY capture
and latency calibration remain separate qualification gates.

**125 MHz (13 October 2026).** For one clock domain with `fpga/mac`, three
exact restructurings shorten the per-cycle paths. Every output is unchanged:
- The second carry compares the current nanoseconds with a registered
  `1 s − increment` (updated with the increment), so the sum, the wrapped
  sum and the carry are parallel carry chains.
- `timeline == 2^64−1` is a register that changes only with the timeline.
  The ±500 ppm range check uses 30-bit signed arithmetic.
- In `tunnel_clock_initialize`, constant addends (seed nanoseconds, the +1
  sample and the +2 rounding term) start the product register instead of
  following a multiply or divide step. The 16-bit distance subtraction moves
  to the result wait state, long before the result is accepted (edge 513).

The strict suite gives results identical to the previous RTL on the same
fixtures (all four references). Routed alone at 125 MHz with this script's
abstract 2 ns input delay: `xc7z020clg400-2` WNS +0.284 ns, WHS +0.052 ns
(3,018 LUTs, 2,899 registers); `xc7z020clg400-1` WNS −0.039 ns, WHS
+0.065 ns. On −1 the failing paths start at command input ports (2 ns input
delay) and end in time loads or this module's own queue flushes. Integrated
with the MAC (`fpga/mac/vivado`: registered command sources, the MAC keeps
its own queues): with one MAC port, the clock met 125 MHz on both grades
(clock-register setup +0.284 ns on −1, +0.890 ns on −2; evidence in commit
3bb95fd). On the two-port Qubit 2 harness, −2 meets (clock-register setup
+0.607 ns, whole harness WNS +0.129 ns) and −1 misses by 0.159 ns on three
endpoints: the second carry compare to the `now_ns` clock enable. The Qubit 2
plan requires −2. Before 13 October the block alone
missed 125 MHz on `xc7z020clg400-2` by 0.831 ns.

The 13 October strict run used fixtures that the current Rust servo
produces (`tunnel-ptp` changed on 10–13 October): 4,531,208 checked cycles,
5,108 sample edges, 4,920 timestamp captures, 13,704 queue-head comparisons,
1,436 command results including 180 rejections and 228 timeline flushes. Each
reference compared 28 seed fixtures, 4 step actions, 215 frequency fixtures
and 10 state actions. The previous RTL gives identical per-reference results
on these fixtures.

The successful target command, from `fpga/clock/.build`, was:

```sh
env -u LD_LIBRARY_PATH -u NIX_CFLAGS_COMPILE -u NIX_CFLAGS_LINK -u NIX_LDFLAGS \
  nix develop /home/user/Projects/quanta/tunnel --command sh -c \
  'export LD_LIBRARY_PATH="$TUNNEL_VIVADO_LIBRARY_PATH"; \
   exec /opt/Xilinx/2025.2/Vivado/bin/vivado -mode batch -nojournal \
   -log vivado25.log \
   -source /home/user/Projects/quanta/tunnel/fpga/clock/tests/synth_ooc.tcl \
   -tclargs xc7z010clg400-1 25000000 \
   /home/user/Projects/quanta/tunnel/fpga/clock/.build/ooc25'
```
