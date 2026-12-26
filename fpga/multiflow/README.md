# Fixed four-flow host N12 fabric

`tunnel_multiflow.sv` composes four unchanged `tunnel_media_engine` instances at the accepted UDP payload boundary. The fixed profile is 96 kHz, N12, L144, D0, flow IDs 42–45, generation 7, activation 96000, carried channels 40/40/40/8 and 32 ring slots per flow. Aggregate channel offsets are 0/40/80/120. Rust uses `InternalTime::Host { cycle: N12 }` and the real `Receiver` and `TxFlow` APIs.

The ingress router retains eight header bytes, decodes the flow ID, replays the prefix and then streams the packet into its selected core. It accepts at most one in-progress datagram. The upstream producer must retain a packet during backpressure and hold packet ID, arrival timestamp and path constant from the first through last accepted byte. A metadata change, frame error or length over 1472 marks the routed packet invalid. Unknown flow IDs drain without entering any core. A short prefix is refused. Diagnostic counters expose routing, refusal and metadata errors. The first-byte identity remains visible while the packet is dispatched. Ingress storage is eight bytes; each core has 32 RX slots plus one staging bank and two TX packet banks.

One source interface accepts aggregate channels 0–127 in order at each source timestamp. It maps aggregate channel numbers into the local flow channels, with a local last flag at each flow boundary. An invalid aggregate channel or last flag is refused. The presentation request enters all four cores atomically, then the capture serializer emits aggregate channels 0–127. Source and presentation advance at 96 kHz against a 50 MHz clock. The source timestamps are their original capture times. The capture output timestamps are presentation times; a consumer that loops capture into the source must preserve those presentation timestamps.

TX uses round-robin selection after each complete packet. Selection locks when a packet becomes visible, including while downstream is stalled. Only the selected core receives ready until its last byte transfers. This prevents interleaving and preserves valid/data/last/flow under backpressure. The finite test enforces a 6250-clock pending-to-first-byte service budget. It compares every packet byte, local flow identity, per-flow packet order and completion count.

Run from the repository root in the FPGA Nix shell, using an empty destination:

```sh
nix develop -c python3 fpga/multiflow/tests/run.py --output target/fpga-multiflow-NEW --jobs 4
```

The Rust oracle supplies 64 coincident four-packet bursts at 6250-clock intervals, covering 768 source frames and 8 ms of source time. Presentation continues for L144 after the source interval. Each mode compares 256 RX packets, 256 TX packets, 299008 bytes in each direction, 98304 source samples and 98304 capture samples. The VCD clock period is 20000 ps (50 MHz). There are two separately bounded 6000-clock VCD windows: initial packet activity and presentation overlap. Diagnostics cover duplicates, wrong generations, late packets, path mismatch, unknown IDs, short prefixes, metadata drift, oversized datagrams and frame errors. Data are nonzero, so absent sample flags can be compared independently. Sample, byte, counter and RX routing mutants must fail. A new RTL warning must also fail.

Continuous mode has no injected stalls. Stalled mode pauses ingress valid for 7 of every 97 clocks, source valid for 4 of every 59, capture ready for 6 of every 43 and TX ready for 15 of every 127. The report includes service ages, source start delay, missed source/capture deadlines, capture lateness, simultaneous activity, ingress backpressure, TX bank occupancy and RX ring occupancy. Any missed frame deadline fails the finite test. These periodic stalls have a defined bound; the result does not guarantee progress under an indefinitely stalled consumer.

Result on 8 October 2026 (added in commit `6ca3115`): both modes passed with zero missed source or capture deadlines. The longest TX service wait was 4,280 of 6,250 clocks in continuous mode and 4,876 in stalled mode.

The runner freezes source, workspace and crate Cargo manifests, specification, vector and oracle inputs before commands run. It verifies the freeze at completion. `results.json` records exact argv, tool paths and versions, source/tool/oracle/driver/trace/log/VCD hashes and observed counts. C++ is checked independently with the unchanged `fpga/tools/strict_cpp.py`, C++20 and `-Wall -Wextra -Werror`, with only installed Verilator headers treated as system headers. Inherited LD_LIBRARY_PATH and Nix compile/link flags are removed in child processes.

RTL uses `-Wall`, with one explicit exception: Verilator 5.052 reports `VARHIDDEN` for the unchanged module-local `media_scaled` helper in `fpga/rtl/tunnel_media_tx.sv:43` when the media core is instantiated repeatedly. The `.vlt` waiver targets only that declaration line and the frozen source hash is recorded. The raw failing diagnostic is retained. Both C40 and C8 standalone core elaborations pass plain `-Wall`. A copied wrapper with a new unused signal must still fail with the waiver enabled.

This is finite shared-fabric simulation for the fixed profile. Physical wire rate, MAC/PHY integration, DMA, runtime variable profiles, timing closure and board fit require separate qualification.
