# Zybo Z7-10 clock/network bench shell

Frozen implementation and regular image files for parent review. `VERIFICATION.json` records source hashes, artifact hashes, exact commands, tool versions, and the current evidence paths. `physical_hardware_tested=false`. Observer retains exclusive hardware ownership.

The actual `xc7z010clg400-1` implementation includes unchanged media ABI 1.0 at `0x43c10000`, clockbench ABI 1.0 at `0x43c11000`, and netloop ABI 1.0 at `0x43c12000`. Each aperture is 4096 bytes. All use 25 MHz PS FCLK0 and common `proc_sys_reset`. The clock's live 80-bit linear nanoseconds and timeline flush connect to full Ethernet TX → RX logic loopback. The optional standalone exact converter is omitted. The media core is instantiated once and retains its separate manual interface.

Current frozen outputs:

- Hardware, routed bit/XSA, matching FSBL: `target/zybo-test-shell/hardware-20261008-v3`.
- Linux, full board DTB, current static ARM client, BOOT.bin, checked rootfs and SD regular files: `target/zybo-test-shell/image-20261008-v2`.
- Final strict composition and client proof: `target/zybo-test-shell/qualification-20261008-v6/results.json`.
- Operator/UIO procedure and complete register protocol: [OPERATOR.md](OPERATOR.md).

The routed image uses 14,956 LUTs, 12,560 flip-flops, and 2.5 BRAM tiles. Setup slack is +11.505 ns; hold slack is +0.024 ns. DRC has zero violations, and every `check_timing` category is zero. The build packages the bitstream into its own XSA and regenerates its FSBL from that XSA. It does not load hardware.

Hardware-v2 and image-v1 are withdrawn from ready status. Their active-low unused auxiliary reset was tied low and kept all AXI/slaves in reset. Hardware-v3 explicitly configures PS `FCLK_RESET0_N` as active low and auxiliary reset as active high with a zero tie. Debug reset is tied zero; lock is tied one. All eight AXI/slave reset sinks share `peripheral_aresetn`. The actual HWH, XCI, and generated wrapper agree. The installed AMD reset model releases at 63 cycles for boot/lock return and 71 cycles for PS/debug reset, within a 128-cycle bound, and detects the old auxiliary/zero-tie mutant. Packaged proof and logs are in `hardware/reset-proof/`.

Qualification-v6 passed 446,138 cycles, 15,754 AXI writes, 52,925 reads, 153,112 held-response checks, and 250,197 C++ checks. The production C controller also runs against the actual Verilated clock/TX/RX composition and makes 27,311 comparisons. Eight distinct fixed Rust frame vectors include empty datagrams, unicast/multicast, tagged/untagged, computed nonzero UDP checksums, a maximum payload, and a real Tunnel media header/payload. Additional runs check another path, bad UDP checksum/FCS, TX queue refusal, RX overflow, explicit abort/reset, step/epoch flushing, and preserved diagnostics. Eight RAM-backed invalid identity/ABI/aperture cases attempt `--run` and refuse before changing either device. A valid probe keeps both mappings read-only.

RTL is checked with Verilator `--assert -Wall`. The generated-model makefiles have vendor warning options, so each model build also invokes the parent-owned `fpga/tools/strict_cpp.py`: actual C++20 `-O2 -Wall -Wextra -Werror -c`, no `-Wno` flags, project/generated headers checked through `-I`, and installed vendor headers supplied through `-isystem`. The baseline and both mutant models pass this independent driver compile. A bypassed synthetic-FCS verdict and mutable pending epoch each fail the intended assertion. Their copied sources and logs remain under the qualification directory.

Rebuild into new output directories only:

```sh
nix develop -c python3 fpga/board/test-shell/tests/run.py \
  --output target/zybo-test-shell/qualification-NEW --jobs 2

python3 fpga/tools/build_zybo_test_shell.py --stage hardware \
  --out target/zybo-test-shell/hardware-NEW \
  --ip target/zybo-test/hardware-20261008-v2/ip

python3 fpga/tools/build_zybo_test_shell.py --stage image \
  --out target/zybo-test-shell/image-NEW \
  --hardware target/zybo-test-shell/hardware-NEW \
  --cache-image target/zybo-test/image-20261008-v5 \
  --container-name tunnel-zybo-shell-image-NEW
```

The builder uses the installed Vivado/Vitis 2025.2 path and exact builder-container image recorded in the manifest. This rebuild reads the corrected manual image-v5 as a cache, including the fresh qualification-v2 CLI. It mounts that cache and vendor tools read-only and writes only new child directories under `target/zybo-test-shell`. Hardware guards cover the loaded helper bytes, both Tcl/FSBL and board XML/preset/pins/JSON/XDC dependencies, reset test, RTL and packaged IP. Image guards check the consumed hardware/helper/source/artifact manifest chain before and after assembly. The copy-only guard regression passed 28 refusals. Historical failed/gated outputs remain intact. The v6 functional proof above remains bound to its unchanged RTL/client/test source hashes; new reset and hardware evidence does not replace that proof.

This is a logic bench with synthetic FCS and calibrated/live fabric capture modes. It does not establish physical MAC/PHY behavior, hardware PTP accuracy, complete runtime flow-table/DMA/mixer behavior, physical audio I/O, or endpoint/product conformance. The separate manual media image was rebuilt with the same reset correction and fresh qualified CLI payload.
