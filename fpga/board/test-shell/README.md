# Zybo Z7-10 clock/network bench shell

The `xc7z010clg400-1` implementation includes the media ABI 1.0 at `0x43c10000`, clockbench ABI 1.0 at `0x43c11000`, and netloop ABI 1.0 at `0x43c12000`. Each aperture is 4096 bytes. All use 25 MHz PS FCLK0 and common `proc_sys_reset`. The clock's live 80-bit linear nanoseconds and timeline flush connect to full Ethernet TX → RX logic loopback. The media core is instantiated once and retains its separate manual interface.

The operator procedure, the image to load and the register protocol are in [OPERATOR.md](OPERATOR.md). No board has run this image.

The unused auxiliary reset of `proc_sys_reset` must be configured active high with its zero tie; active low, it holds the whole fabric in reset. The builder proves the emitted reset wrapper against the vendor model: see [the reset regression](../reset-tests/README.md).

Rebuild into new output directories only:

```sh
nix develop -c python3 fpga/board/test-shell/tests/run.py \
  --output target/zybo-test-shell/qualification-NEW --jobs 2

python3 fpga/tools/build_zybo_test_shell.py --stage hardware \
  --out target/zybo-test-shell/hardware-NEW \
  --ip target/zybo-test/hardware-CURRENT/ip

python3 fpga/tools/build_zybo_test_shell.py --stage image \
  --out target/zybo-test-shell/image-NEW \
  --hardware target/zybo-test-shell/hardware-NEW \
  --cache-image target/zybo-test/image-CURRENT \
  --container-name tunnel-zybo-shell-image-NEW
```

The builder uses the installed Vivado/Vitis 2025.2 path and the exact builder-container image recorded in the manifest. The cache image is a manual image from `fpga/tools/build_zybo.py`; it supplies Linux and the rootfs. The builder mounts the cache and the vendor tools read-only and writes only new child directories under `target/zybo-test-shell`. Hardware guards cover the builders, both Tcl/FSBL and board XML/preset/pins/JSON/XDC dependencies, reset test, RTL and packaged IP. Image guards check the consumed hardware/helper/source/artifact manifest chain before and after assembly.

This is a logic bench with synthetic FCS and calibrated/live fabric capture modes. It does not establish physical MAC/PHY behavior, hardware PTP accuracy, complete runtime flow-table/DMA/mixer behavior, physical audio I/O, or endpoint/product conformance.
