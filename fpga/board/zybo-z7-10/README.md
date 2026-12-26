# Zybo Z7-10 media test image

This target builds a complete SD bench image for the user-selected Digilent
Zybo Z7-10, `xc7z010clg400-1`, using the vendored Digilent preset 1.2.
The physical PCB and PHY revisions have not been inspected. No physical test
has run. `board.json`, `SOURCES`, and `LICENSE` record the board inputs.

The image to load is `target/zybo-test/image-20261008-v5`, built from
`target/zybo-test/hardware-20261008-v3` on 8 October 2026:

- `sdcard.img`: SHA-256 `b42c559fcf55476b91ed348a76f29b5240feec66be7080c33ac2bb04fd38d1d2`
- `boot/BOOT.bin`: SHA-256 `14214ce8835faa10a0db119b1738328ce80e0630d799b612f0eaf42e2a49301b`

Do not load image-v4: its unused auxiliary reset was active low and tied low,
which holds the fabric in reset (`../reset-tests/README.md`). It may serve as a
read-only Linux/rootfs cache only.

The fixed PL image is TME1 ABI 1.0, capabilities 31: two channels, three samples
per packet, latency 16, 96 kHz, 16 ring slots. PS FCLK0 is nominal 25 MHz. GP0
maps `0x43c10000..0x43c10fff`. The matching XSA HWH defines device name `media`
and register block name `reg0`. The builder derives and verifies the UIO names,
aperture, and clock from that HWH. UIO and `uio_pdrv_genirq` are built into
Linux. SD boot arguments select `generic-uio`. This device has no interrupt.

The onboard PHY connects to PS GEM0 on MIO16..27; MDIO uses MIO52..53. Reset
uses EMIO GPIO54 on E17. This PL image has no MAC, DMA, physical audio output,
hardware PTP, or disciplined clock integration. Time and samples are injected
by the AXI test. Separate network and clock RTL are not connected here. This
is the C2 hardware profile; it does not claim a 128-channel hardware test.

## Build

Each stage needs a **new** directory under `target/zybo-test`. Existing outputs
are rejected. Failed attempts retain logs and `FAILED.json`. No stage accesses
a board, JTAG, SD device, remote network target, or other block device.

Vendor child processes remove inherited T3 libraries, compiler flags, and
`NIX_*` variables. Only vendor processes receive dependency libraries from
`TUNNEL_VIVADO_LIBRARY_PATH` or Nix store detection. Host compiler defaults
are unchanged. FSBL uses vendor make and bare-metal GCC. Docker container names
are unique. Cache mounts and the vendor mount are read-only. Copied build trees
use independent files or reflinks; no hard links enter sibling build trees.

Run from the repository root:

```sh
python3 fpga/tools/build_zybo.py --stage hardware \
  --ip IP_PACKAGE_DIR \
  --out target/zybo-test/hardware-NEW

python3 fpga/tools/build_zybo.py --stage image \
  --out target/zybo-test/image-NEW \
  --hardware target/zybo-test/hardware-NEW \
  --linux target/zybo-test/linux-DIR \
  --tunnel-bin QUALIFICATION_DIR/tunnel-arm \
  --uio-bin QUALIFICATION_DIR/tunnel-uio-test-arm \
  --binary-evidence QUALIFICATION_DIR/evidence.json \
  --docker-image sha256:d7fa83065c848ed377394250b406f4bb2574382c8c8933e72c8b6ebb6cc09de8 \
  --container-name tunnel-zybo-image-NEW
```

`IP_PACKAGE_DIR` is the `ip` directory that `fpga/board/tcl/package_ip.tcl`
writes. `QUALIFICATION_DIR` is the output of `fpga/tools/test_target.py`. The
`linux` stage takes copies of a completed kernel and U-Boot build tree
(`--kernel-cache`, `--uboot-cache`) and a `--base-rootfs`.
`--vendor` explicitly selects the vendor root; containers mount it at
`/opt/Xilinx/2025.2` for the SDK wrappers.

The hardware build checks the XSA's embedded bitstream byte for byte. FSBL is
generated from that XSA. `BOOT.bin` contains that FSBL, bitstream, and the new
SD-only U-Boot. Image assembly strictly recompiles the current UIO C client and
checks all supplied ARM executables as static little-endian ELF32. It retains
the supplied UIO binary as a reference. The final folder has `sdcard.img`,
`sdcard.img.gz`, `boot.vfat`, `rootfs.ext4`, `rootfs.tar`, `boot/`, `bin/`,
`hardware/`, `SHA256SUMS`, `image-check.json`, and `build-manifest.json`.
The manifest records timing, sources, tool versions, binary identity, device
tree checks, partition checks, and physical test status. Keep the folder intact.
Freeze the core during hardware builds. Changed core RTL requires repackaging,
a new hardware build, and a regenerated SD image.

The build checks the reset configuration in the HWH, XCI and generated HDL and
simulates the installed AMD reset model before it declares hardware success. The
packaged `hardware/reset-proof/evidence.json` and logs retain the proof.

Hardware guards freeze the builder, Tcl/FSBL, board JSON/XML/preset/pins/XDC,
reset test, repository RTL, packaged IP, and vendor reset sources before vendor
invocation and check them afterward. Image guards check that hardware manifest,
its source-hash file, reset proof, bit/XSA/FSBL/HWH and IP tree, plus image source,
payload/evidence and consumed Linux inputs before and after assembly.

## Operator procedure

1. Check the manifest and local artifact hashes:

   ```sh
   cd target/zybo-test/image-20261008-v5
   sha256sum --check SHA256SUMS
   ```

2. Confirm the physical board is a **Zybo Z7-10**. Record PCB and PHY markings.
   Select the board's labelled SD boot mode. Use an approved SD imaging tool to
   write `sdcard.img` to a spare card after confirming the destination. This
   destroys the card's previous contents. No card has been written by this build.

3. Connect the onboard USB UART: **115200 baud, 8 data bits, no parity, 1 stop
   bit, no hardware flow control**. Insert the card and power on. Capture the
   full boot log. U-Boot loads only `boot.scr` from SD partition 1. A boot failure
   stays at the UART prompt. There is no network fallback or saved U-Boot
   environment. Linux uses partition 2. `ttyPS0` is the alias for preset UART1
   on MIO48..49.

4. The isolated bench image starts a **root shell directly on the physical
   UART**, without a password. Password logins remain locked. No SSH server,
   DHCP, network time service, media command, or register test starts at boot.
   Use this console only on a physically controlled test bench.

5. Run these commands on the UART shell:

   ```sh
   uname -a
   cat /etc/tunnel/handoff.json
   tunnel-uio-info
   ```

   The helper reads sysfs only. Select the reported `/dev/uioX`; its index is
   assigned at boot. Check `name=media`, `map=reg0`, address `0x43c10000`, size
   `0x1000`, and offset `0`. Stop on any mismatch and inspect the boot log and
   artifact hashes.

6. Replace `/dev/uioX` with that exact device. Run the read-only capability check:

   ```sh
   tunnel-uio-test /dev/uioX --uio-name media --map-name reg0 --probe-only
   ```

   It verifies TME1, ABI 1.0, capabilities 31, C2/N3/L16/96k.

7. When ready to reset and exercise the media prototype, manually run:

   ```sh
   tunnel-uio-test /dev/uioX --uio-name media --map-name reg0 --timeout-ms 1000
   ```

   This writes AXI registers, injects packets and timeline values, and checks
   RX, capture, source, TX, and counters. Expected result:
   `PASS: RX/capture/source/TX deterministic 34-byte packet and counters`.
   Save the output and boot log with the manifest hashes. Stop after an identity
   failure or timeout. Do not select another device by guess.

8. The static CLI is `/usr/bin/tunnel`. Run `tunnel --help` manually. Network
   setup and media commands need explicit operator configuration. A software
   network test through PS GEM0 does not establish a PL MAC, hardware PTP,
   physical audio output, or disciplined clock. Power off after the checks.

Artifact checks establish build coherence. Board boot, DDR, UART, actual UIO
binding, AXI roundtrip, PHY wiring/revision, and physical behavior remain
unverified until an operator records successful results.
