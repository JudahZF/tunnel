#!/usr/bin/env python3
"""Build isolated Zybo Z7-10 artifacts. Never accesses a board or block device."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[2]
BOARD = ROOT / "fpga/board/zybo-z7-10"
PART = "xc7z010clg400-1"


def sha(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def frozen(paths: list[Path]) -> dict[str, str]:
    return {str(path.relative_to(ROOT)): sha(path) for path in sorted(set(paths))}


def guard(hashes: dict[str, str]) -> None:
    changed = [name for name, value in hashes.items()
               if not (ROOT / name).is_file() or sha(ROOT / name) != value]
    if changed:
        raise ValueError(f"frozen source changed: {changed}")


def tree_hashes(directory: Path) -> dict[str, str]:
    return {str(path.relative_to(directory)): sha(path)
            for path in sorted(directory.rglob("*")) if path.is_file()}


def guard_tree(directory: Path, hashes: dict[str, str]) -> None:
    if tree_hashes(directory) != hashes:
        raise ValueError(f"frozen dependency tree changed: {directory}")


def hardware_sources(tcl: str) -> list[Path]:
    return [Path(__file__).resolve(), ROOT / "fpga/board/tcl" / tcl,
            ROOT / "fpga/board/tcl/build_zybo_z7_10_fsbl.tcl", BOARD / "board.json",
            BOARD / "tunnel.xdc", *(p for p in (BOARD / "board_files").rglob("*") if p.is_file()),
            *(p for p in (ROOT / "fpga/board/reset-tests").iterdir() if p.suffix in (".py", ".sv"))]


def hardware_artifacts(output: Path) -> dict[str, str]:
    paths = [output / "source-hashes.json", output / "reset-proof/evidence.json",
             output / "fsbl/tunnel_zybo_z7_10_fsbl.elf"]
    paths += [output / "fpga" / name for name in
              ("tunnel_zybo_z7_10.bit", "tunnel_zybo_z7_10.xsa", "system.hwh", "result.json",
               "drc.rpt", "check-timing.rpt", "timing.rpt", "utilization.rpt")]
    paths += [p for p in (output / "reset-proof").iterdir() if p.is_file() and p.suffix != ".wdb"]
    return {str(path.relative_to(output)): sha(path) for path in paths}


def reset_vendor_hashes(vendor: Path) -> dict[str, str]:
    return {str(path): sha(path) for path in
            (vendor / "Vivado/data/ip/xilinx/proc_sys_reset_v5_0/hdl/proc_sys_reset_v5_0_vh_rfs.vhd",
             vendor / "Vivado/data/verilog/src/glbl.v")}


def guard_hardware(output: Path, manifest: dict[str, object]) -> None:
    guard(manifest["source_hashes"])
    if not manifest.get("reset_proof", {}).get("passed") or "artifact_hashes" not in manifest:
        raise ValueError("hardware lacks a passing vendor reset proof and closed artifact manifest")
    guard(manifest["vendor_reset_hashes"])
    guard(manifest["reset_proof"]["source_hashes"])
    for name, value in manifest["artifact_hashes"].items():
        if not (output / name).is_file() or sha(output / name) != value:
            raise ValueError(f"hardware artifact changed: {name}")
    guard_tree(output / manifest["ip_directory"], manifest["ip_hashes"])
    if manifest.get("frozen_rtl_hashes") is not None:
        guard_tree(output / "source", manifest["frozen_rtl_hashes"])


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def clean_env() -> dict[str, str]:
    # T3's Chromium libraries and Nix wrapper flags break standalone vendor GCC.
    excluded = {"LD_LIBRARY_PATH", "LD_PRELOAD", "LIBRARY_PATH", "CPATH",
                "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "CC", "CXX", "AR",
                "AS", "LD", "CFLAGS", "CPPFLAGS", "CXXFLAGS", "LDFLAGS"}
    return {key: value for key, value in os.environ.items()
            if not key.startswith("NIX_") and key not in excluded}


def vendor_env(vendor: Path) -> dict[str, str]:
    env = clean_env()
    libraries = os.environ.get("TUNNEL_VIVADO_LIBRARY_PATH", "")
    if not libraries and Path("/nix/store").is_dir():
        found: list[str] = []
        entries = sorted(Path("/nix/store").iterdir())
        for name in ("libtinfo.so.6", "libncurses.so.5", "libpng16.so.16"):
            for entry in entries:
                library = entry / "lib" / name
                try:
                    with library.open("rb") as stream:
                        if stream.read(5) == b"\x7fELF\x02":
                            found.append(str(library.parent))
                            break
                except OSError:
                    continue
        libraries = ":".join(found)
    if libraries:
        env["LD_LIBRARY_PATH"] = libraries
    env["PATH"] = ":".join((str(vendor / "tps/lnx64/make-4.2.1/bin"),
                            str(vendor / "gnu/aarch32/lin/gcc-arm-none-eabi/bin"),
                            env["PATH"]))
    env["MAKEFLAGS"] = "-j2"
    env["JAVA_TOOL_OPTIONS"] = "-XX:-UseContainerSupport"
    return env


def run(command: list[str], output: Path, label: str,
        env: dict[str, str] | None = None, cwd: Path | None = None) -> None:
    print(f"START {label}", flush=True)
    log = output / "logs" / f"{label}.log"
    with log.open("x") as stream:
        result = subprocess.run(command, cwd=cwd or output,
                                env=env or clean_env(), stdout=stream,
                                stderr=subprocess.STDOUT, check=False)
    if result.returncode:
        raise RuntimeError(f"{label} failed ({result.returncode}); see {log}")
    print(f"PASS {label}", flush=True)


def elf_check(path: Path, static: bool) -> dict[str, object]:
    data = path.read_bytes()
    if data[:6] != b"\x7fELF\x01\x01" or struct.unpack_from("<H", data, 18)[0] != 40:
        raise ValueError(f"not a little-endian ARM ELF32: {path}")
    kind = struct.unpack_from("<H", data, 16)[0]
    if kind != 2:
        raise ValueError(f"not an executable ELF: {path}")
    start = struct.unpack_from("<I", data, 28)[0]
    stride, count = struct.unpack_from("<HH", data, 42)
    types = [struct.unpack_from("<I", data, start + i * stride)[0] for i in range(count)]
    is_static = 2 not in types and 3 not in types  # PT_DYNAMIC and PT_INTERP
    if static and not is_static:
        raise ValueError(f"dynamic executable: {path}")
    return {"elf_class": 32, "machine": "ARM", "little_endian": True,
            "static": is_static, "sha256": sha(path), "bytes": len(data)}


def handoff_identity(path: Path) -> dict[str, object]:
    root = ET.parse(path).getroot()
    modules = {module.attrib["INSTANCE"]: module for module in root.findall(".//MODULE")}
    media, ps = modules["media"], modules["ps7"]
    parameters = {node.attrib["NAME"]: node.attrib["VALUE"] for node in media.findall("./PARAMETERS/PARAMETER")}
    ps_parameters = {node.attrib["NAME"]: node.attrib["VALUE"] for node in ps.findall("./PARAMETERS/PARAMETER")}
    expected = {"CHANNELS": 2, "PACKET_SAMPLES": 3, "LATENCY_SAMPLES": 16,
                "RATE_HZ": 96000, "RING_SLOTS": 16}
    if any(int(parameters[name]) != value for name, value in expected.items()):
        raise ValueError("hardware parameters do not match the TME1 ABI 1.0 client")
    ranges = [node for node in ps.findall(".//MEMRANGE") if node.attrib.get("INSTANCE") == "media"]
    if len(ranges) != 1:
        raise ValueError("expected one PS GP0 media aperture")
    aperture = ranges[0].attrib
    base = int(aperture["BASEVALUE"], 0)
    size = int(aperture["HIGHVALUE"], 0) - base + 1
    block = media.find(f'./ADDRESSBLOCKS/ADDRESSBLOCK[@NAME="{aperture["ADDRESSBLOCK"]}"]')
    if block is None or int(block.attrib["RANGE"]) != size:
        raise ValueError("HWH memory range and IP address block disagree")
    clock = media.find('./PORTS/PORT[@NAME="clk"]')
    reset = media.find('./PORTS/PORT[@NAME="aresetn"]')
    if clock is None or clock.attrib.get("CLKFREQUENCY") != "25000000":
        raise ValueError("media clock is not 25 MHz")
    if clock.attrib["SIGNAME"] != ps.find('./PORTS/PORT[@NAME="FCLK_CLK0"]').attrib["SIGNAME"]:
        raise ValueError("media clock is not PS FCLK0")
    if reset is None or reset.attrib.get("POLARITY") != "ACTIVE_LOW":
        raise ValueError("media reset polarity mismatch")
    if aperture["MASTERBUSINTERFACE"] != "M_AXI_GP0" or (base, size) != (0x43C10000, 4096):
        raise ValueError("unexpected PS GP0 media aperture")
    if float(ps_parameters["PCW_ACT_FPGA0_PERIPHERAL_FREQMHZ"]) != 25:
        raise ValueError("actual PS FCLK0 frequency mismatch")
    return {"hwh_sha256": sha(path), "uio_name": media.attrib["INSTANCE"],
            "map_name": block.attrib["NAME"], "base_address": base, "bytes": size,
            "clock_hz": 25000000, "clock_signal": clock.attrib["SIGNAME"],
            "reset_signal": reset.attrib["SIGNAME"], "parameters": expected,
            "ps_clock_hz": round(float(ps_parameters["PCW_CRYSTAL_PERIPHERAL_FREQMHZ"]) * 1000000),
            "fclk_divisors": [int(ps_parameters[f"PCW_FCLK0_PERIPHERAL_DIVISOR{i}"]) for i in (0, 1)],
            "io_pll_feedback_divisor": int(ps_parameters["PCW_IOPLL_CTRL_FBDIV"]),
            "gem0_mio": ps_parameters["PCW_ENET0_ENET0_IO"],
            "uart1_mio": ps_parameters["PCW_UART1_UART1_IO"]}


def hardware(args: argparse.Namespace, output: Path) -> dict[str, object]:
    ip = args.ip.resolve()
    if not (ip / "component.xml").is_file():
        raise ValueError("--ip must contain component.xml")
    source_hashes = frozen([*hardware_sources("build_zybo_z7_10.tcl"),
                            *(ROOT / "fpga/rtl").glob("*.sv"), ROOT / "fpga/board/tunnel_media_axi.sv"])
    vendor_reset_hashes = reset_vendor_hashes(args.vendor)
    ip_hashes = tree_hashes(ip)
    shutil.copytree(ip, output / "ip")
    guard_tree(output / "ip", ip_hashes)
    for source in (output / "ip/src").glob("*.sv"):
        matches = [ROOT / "fpga/rtl" / source.name, ROOT / "fpga/board" / source.name]
        original = next((candidate for candidate in matches if candidate.is_file()), None)
        if original is None or sha(source) != sha(original):
            raise ValueError(f"packaged source does not match repository: {source.name}")
    write_json(output / "source-hashes.json", source_hashes)
    guard(source_hashes)
    guard(vendor_reset_hashes)
    guard_tree(ip, ip_hashes)
    env = vendor_env(args.vendor)
    run([str(args.vendor / "Vivado/bin/vivado"), "-mode", "batch", "-nojournal",
         "-source", str(ROOT / "fpga/board/tcl/build_zybo_z7_10.tcl"),
         "-log", str(output / "logs/vivado.log"), "-tclargs", str(output / "ip"),
         str(output / "fpga")], output, "hardware", env)
    guard(source_hashes)
    guard(vendor_reset_hashes)
    guard_tree(output / "ip", ip_hashes)
    guard_tree(ip, ip_hashes)
    result = json.loads((output / "fpga/result.json").read_text())
    xsa = output / "fpga/tunnel_zybo_z7_10.xsa"
    bit = output / "fpga/tunnel_zybo_z7_10.bit"
    with ZipFile(xsa) as archive:
        system = ET.fromstring(archive.read("sysdef.xml"))
        if system.find("SYSTEMINFO").attrib["PART"] != PART:
            raise ValueError("XSA target part mismatch")
        bit_names = [name for name in archive.namelist() if name.endswith(".bit")]
        if len(bit_names) != 1 or archive.read(bit_names[0]) != bit.read_bytes():
            raise ValueError("XSA embedded bitstream mismatch")
        hwh_names = [name for name in archive.namelist() if name.endswith(".hwh")]
        if len(hwh_names) != 1:
            raise ValueError("expected one hardware handoff")
        (output / "fpga/system.hwh").write_bytes(archive.read(hwh_names[0]))
    run([sys.executable, str(ROOT / "fpga/board/reset-tests/run.py"),
         "--hardware", str(output / "fpga"), "--out", str(output / "reset-proof"),
         "--vendor", str(args.vendor)], output, "reset-proof", env)
    reset_proof = json.loads((output / "reset-proof/evidence.json").read_text())
    run([str(args.vendor / "Vitis/bin/xsct"),
         str(ROOT / "fpga/board/tcl/build_zybo_z7_10_fsbl.tcl"), str(xsa),
         str(output / "fsbl")], output, "fsbl", env)
    fsbl = output / "fsbl/tunnel_zybo_z7_10_fsbl.elf"
    fsbl_identity = elf_check(fsbl, True)
    guard(source_hashes)
    guard(vendor_reset_hashes)
    guard_tree(output / "ip", ip_hashes)
    guard_tree(ip, ip_hashes)
    return {"kind": "hardware", "result": result, "xsa_sha256": sha(xsa),
            "bit_sha256": sha(bit), "fsbl": fsbl_identity,
            "handoff": handoff_identity(output / "fpga/system.hwh"),
            "source_hashes": source_hashes, "ip_hashes": ip_hashes, "ip_directory": "ip",
            "artifact_hashes": hardware_artifacts(output), "reset_proof": reset_proof,
            "vendor_reset_hashes": vendor_reset_hashes,
            "physical_hardware_tested": False}


def docker_command(args: argparse.Namespace, output: Path, mounts: list[tuple[Path, str]],
                   script: Path) -> list[str]:
    command = ["docker", "run", "--rm", "--name", args.container_name,
               "--mount", f"type=bind,source={output},target=/out",
               "--mount", f"type=bind,source={args.vendor},target=/opt/Xilinx/2025.2,readonly"]
    for source, target in mounts:
        command.extend(["--mount", f"type=bind,source={source.resolve()},target={target},readonly"])
    command.extend([args.docker_image, "bash", "-eu", f"/out/{script.name}"])
    return command


def linux(args: argparse.Namespace, output: Path) -> dict[str, object]:
    kernel = args.kernel_cache.resolve()
    uboot = args.uboot_cache.resolve()
    inputs = {"kernel_config": sha(kernel / ".config"),
              "uboot_config": sha(uboot / ".config"),
              "base_rootfs": sha(args.base_rootfs)}
    shutil.copy2(args.base_rootfs, output / "base-rootfs.tar")
    script = output / "linux-build.sh"
    # No writable sibling mount and no hard links into the copied build trees.
    script.write_text("""#!/usr/bin/env bash
set -euo pipefail
cp -a --reflink=auto /kernel-cache /out/kernel
cp -a --reflink=auto /uboot-cache /out/uboot
sdk=/opt/Xilinx/2025.2/gnu/aarch32/lin/gcc-arm-linux-gnueabi/bin/arm-linux-gnueabihf-
cd /out/kernel
scripts/config --enable UIO --enable UIO_PDRV_GENIRQ --disable LOCALVERSION_AUTO
make ARCH=arm CROSS_COMPILE="$sdk" olddefconfig
make ARCH=arm CROSS_COMPILE="$sdk" -jJOBS uImage LOADADDR=0x8000 modules
make ARCH=arm CROSS_COMPILE="$sdk" INSTALL_MOD_PATH=/out/modules INSTALL_MOD_STRIP=1 modules_install
mkdir /out/artifacts
cp arch/arm/boot/uImage /out/artifacts/uImage
cp .config /out/artifacts/linux.config
cp include/config/kernel.release /out/artifacts/kernel.release
cd /out/uboot
scripts/config --set-str DEFAULT_DEVICE_TREE zynq-zybo-z7 --enable USE_BOOTCOMMAND \\
  --set-str BOOTCOMMAND 'mmc dev 0; if fatload mmc 0:1 0x04000000 boot.scr; then source 0x04000000; fi' \\
  --enable ENV_IS_NOWHERE --disable ENV_IS_IN_FAT --disable ENV_IS_IN_NAND \\
  --disable ENV_IS_IN_SPI_FLASH --disable ENV_IS_IN_MMC --disable ENV_IS_IN_EXT4 \\
  --disable TOOLS_MKEFICAPSULE
make ARCH=arm CROSS_COMPILE="$sdk" DEVICE_TREE=zynq-zybo-z7 olddefconfig
make ARCH=arm CROSS_COMPILE="$sdk" DEVICE_TREE=zynq-zybo-z7 -jJOBS all u-boot.elf
cp u-boot.elf /out/artifacts/u-boot.elf
cp u-boot.bin u-boot.dtb .config /out/artifacts/
mv /out/artifacts/.config /out/artifacts/uboot.config
""".replace("JOBS", str(args.jobs)))
    run(docker_command(args, output, [(kernel, "/kernel-cache"), (uboot, "/uboot-cache")], script),
        output, "linux-build")
    config = (output / "artifacts/linux.config").read_text()
    for required in ("CONFIG_UIO=y", "CONFIG_UIO_PDRV_GENIRQ=y", "CONFIG_ARCH_ZYNQ=y"):
        if required not in config.splitlines():
            raise ValueError(f"missing built-in kernel feature: {required}")
    config = (output / "artifacts/uboot.config").read_text()
    if "CONFIG_ENV_IS_NOWHERE=y" not in config.splitlines():
        raise ValueError("U-Boot temporary environment is absent")
    for store in ("FAT", "NAND", "SPI_FLASH", "MMC", "EXT4"):
        if f"CONFIG_ENV_IS_IN_{store}=y" in config.splitlines():
            raise ValueError(f"persistent U-Boot environment enabled: {store}")
    if sha(kernel / ".config") != inputs["kernel_config"] or sha(uboot / ".config") != inputs["uboot_config"]:
        raise ValueError("read-only cache input changed concurrently")
    source_files = ("Makefile", "drivers/uio/uio_pdrv_genirq.c", "drivers/of/address.c",
                    "arch/arm/boot/dts/xilinx/zynq-zybo-z7.dts", "arch/arm/boot/dts/xilinx/zynq-7000.dtsi")
    return {"kind": "linux", "inputs": inputs, "docker_image": args.docker_image,
            "kernel_release": (output / "artifacts/kernel.release").read_text().strip(),
            "kernel_source_hashes": {name: sha(kernel / name) for name in source_files},
            "uio_builtin": True, "uboot": elf_check(output / "artifacts/u-boot.elf", True),
            "artifact_hashes": {path.name: sha(path) for path in sorted((output / "artifacts").iterdir())},
            "physical_hardware_tested": False}


def image(args: argparse.Namespace, output: Path) -> dict[str, object]:
    hw, linux_output = args.hardware.resolve(), args.linux.resolve()
    hw_manifest = json.loads((hw / "build-manifest.json").read_text())
    linux_manifest = json.loads((linux_output / "build-manifest.json").read_text())
    if hw_manifest["status"] != "passed" or linux_manifest["status"] != "passed":
        raise ValueError("input build did not pass")
    source_hashes = frozen([Path(__file__).resolve(), BOARD / "board.json", BOARD / "image/assemble.py",
                            BOARD / "README.md", ROOT / "fpga/board/client/tunnel_uio_test.c"])
    guard_hardware(hw, hw_manifest)
    input_paths = [hw / "build-manifest.json", linux_output / "build-manifest.json",
                   args.tunnel_bin.resolve(), args.uio_bin.resolve(), linux_output / "base-rootfs.tar"]
    input_paths += [linux_output / "artifacts" / name for name in linux_manifest["artifact_hashes"]]
    input_paths += [linux_output / "kernel" / name for name in
                   ("drivers/uio/uio_pdrv_genirq.c", "drivers/of/address.c")]
    # Freeze the full include trees and modules consumed by DT preprocessing/rootfs assembly.
    linux_trees = {name: tree_hashes(linux_output / name) for name in
                   ("kernel/arch/arm/boot/dts", "kernel/include", "modules")}
    if args.binary_evidence:
        input_paths.append(args.binary_evidence.resolve())
    input_hashes = {str(path): sha(path) for path in input_paths}
    identity = handoff_identity(hw / "fpga/system.hwh")
    drc = (hw / "fpga/drc.rpt").read_text()
    if not re.search(r"Checks found:\s+0\b", drc):
        raise ValueError("hardware DRC report contains violations")
    timing_checks = (hw / "fpga/check-timing.rpt").read_text()
    if any(int(value) for value in re.findall(r"^\d+\. checking \S+ \((\d+)\)", timing_checks, re.MULTILINE)):
        raise ValueError("hardware has unconstrained paths or timing-check failures")
    expected_hw = {"fpga/tunnel_zybo_z7_10.xsa": hw_manifest["xsa_sha256"],
                   "fpga/tunnel_zybo_z7_10.bit": hw_manifest["bit_sha256"],
                   "fsbl/tunnel_zybo_z7_10_fsbl.elf": hw_manifest["fsbl"]["sha256"]}
    for name, digest in expected_hw.items():
        if sha(hw / name) != digest:
            raise ValueError(f"hardware input changed: {name}")
    for name, digest in linux_manifest["artifact_hashes"].items():
        if sha(linux_output / "artifacts" / name) != digest:
            raise ValueError(f"Linux input changed: {name}")
    (output / "boot").mkdir()
    (output / "hardware").mkdir()
    (output / "bin").mkdir()
    for name in ("tunnel_zybo_z7_10.bit", "tunnel_zybo_z7_10.xsa", "system.hwh",
                 "timing.rpt", "drc.rpt", "check-timing.rpt", "utilization.rpt", "result.json"):
        shutil.copy2(hw / "fpga" / name, output / "hardware" / name)
    shutil.copy2(hw / "fsbl/tunnel_zybo_z7_10_fsbl.elf", output / "hardware")
    for name in ("uImage", "u-boot.elf", "u-boot.dtb", "linux.config", "uboot.config", "kernel.release"):
        shutil.copy2(linux_output / "artifacts" / name, output / "boot" / name)
    shutil.copy2(args.tunnel_bin, output / "bin/tunnel")
    shutil.copy2(args.uio_bin, output / "bin/tunnel-uio-test-reference")
    shutil.copy2(ROOT / "fpga/board/client/tunnel_uio_test.c", output / "tunnel_uio_test.c")
    binaries = {"tunnel": elf_check(output / "bin/tunnel", True),
                "tunnel-uio-test-reference": elf_check(output / "bin/tunnel-uio-test-reference", True)}
    binary_evidence: dict[str, object] = {}
    if args.binary_evidence:
        evidence = json.loads(args.binary_evidence.read_text())
        for source, name in (("tunnel-arm", "tunnel"), ("tunnel-uio-test-arm", "tunnel-uio-test-reference")):
            if evidence["arm_binaries"][source]["sha256"] != binaries[name]["sha256"]:
                raise ValueError(f"static binary differs from crosscompile evidence: {source}")
        client_source = "fpga/board/client/tunnel_uio_test.c"
        if evidence["source_sha256"][client_source] != sha(ROOT / client_source):
            raise ValueError("reference client source differs from crosscompile evidence")
        shutil.copy2(args.binary_evidence, output / "binary-evidence.json")
        binary_evidence = {"evidence_sha256": sha(args.binary_evidence), "binary_hashes_match": True,
                           "uio_source_matches": True,
                           "note": "Existing test bundle establishes static program builds; hardware timing is this image's own result"}
    write_json(output / "hardware/handoff.json", identity)
    shutil.copytree(hw / "reset-proof", output / "hardware/reset-proof",
                    ignore=shutil.ignore_patterns("xsim.dir", "*.wdb"))
    bif = output / "tunnel.bif"
    bif.write_text('the_ROM_image:\n{\n    [bootloader] "hardware/tunnel_zybo_z7_10_fsbl.elf"\n'
                   '    "hardware/tunnel_zybo_z7_10.bit"\n    "boot/u-boot.elf"\n}\n')
    run([str(args.vendor / "Vitis/bin/bootgen"), "-arch", "zynq", "-image", str(bif),
         "-o", str(output / "boot/BOOT.bin")], output, "bootgen", vendor_env(args.vendor))
    run([str(args.vendor / "Vitis/bin/bootgen"), "-arch", "zynq", "-read", str(output / "boot/BOOT.bin")],
        output, "bootgen-read", vendor_env(args.vendor))
    shutil.copy2(BOARD / "image/assemble.py", output / "assemble.py")
    shutil.copy2(BOARD / "README.md", output / "OPERATOR.md")
    write_json(output / "image-input.json", {"handoff": identity, "kernel_release": linux_manifest["kernel_release"]})
    script = output / "image-build.sh"
    script.write_text("#!/usr/bin/env bash\nset -euo pipefail\npython3 /out/assemble.py\n")
    guard(source_hashes)
    guard_hardware(hw, hw_manifest)
    run(docker_command(args, output, [(linux_output, "/linux-ro")], script), output, "image-assemble")
    guard(source_hashes)
    guard_hardware(hw, hw_manifest)
    if input_hashes != {str(path): sha(path) for path in input_paths}:
        raise ValueError("frozen image input changed")
    for name, hashes in linux_trees.items():
        guard_tree(linux_output / name, hashes)
    binaries["tunnel-uio-test"] = elf_check(output / "bin/tunnel-uio-test", True)
    checks = json.loads((output / "image-check.json").read_text())
    if not checks["passed"]:
        raise ValueError("image checks failed")
    hashes = {str(path.relative_to(output)): sha(path) for folder in ("boot", "bin", "hardware")
              for path in sorted((output / folder).rglob("*")) if path.is_file()}
    hashes.update({name: sha(output / name) for name in ("rootfs.ext4", "rootfs.tar", "boot.vfat", "sdcard.img", "sdcard.img.gz",
                                                       "OPERATOR.md", "image-check.json", "image-input.json", "assemble.py", "tunnel_uio_test.c")})
    if args.binary_evidence:
        hashes["binary-evidence.json"] = sha(output / "binary-evidence.json")
    tool_versions = dict(checks["tool_versions"])
    tool_versions["vivado"] = re.search(r"Tool Version : (.+)", (hw / "fpga/drc.rpt").read_text()).group(1).strip()
    tool_versions["xsct"] = re.search(r"Software Commandline Tool \(XSCT\) (.+)", (hw / "logs/fsbl.log").read_text()).group(1).strip()
    tool_versions["bootgen_banner"] = (output / "logs/bootgen.log").read_text().splitlines()[:8]
    (output / "SHA256SUMS").write_text("".join(f"{digest}  {name}\n" for name, digest in sorted(hashes.items())))
    return {"kind": "sd-test-image", "board": json.loads((BOARD / "board.json").read_text()),
            "hardware_build": hw_manifest, "linux_build": linux_manifest, "handoff": identity,
            "binaries": binaries, "artifact_hashes": hashes, "checks": checks,
            "binary_evidence": binary_evidence, "tool_versions": tool_versions,
            "artifact_ready_to_test": True, "physical_readiness_verified": False,
            "physical_hardware_tested": False, "hardware_ptp": False,
            "scope": {"timeline": "manual PS-injected timeline; no autonomous or disciplined clock",
                      "media": "AXI-injected UDP payloads; deterministic PS logic roundtrip",
                      "network": "onboard PHY belongs to PS GEM0 MIO; no PL MAC or net RX/TX integration",
                      "sample_io": "AXI capture/source registers; no physical audio output",
                      "abi": "TME1 1.0", "capabilities": 31,
                      "channels": 2, "packet_samples": 3, "latency_samples": 16, "rate_hz": 96000},
            "drc_violations": 0, "timing_check_failures": 0,
            "pcb_revision_verified": False, "phy_revision_verified": False,
            "source_hashes": source_hashes, "input_hashes": input_hashes, "linux_tree_hashes": linux_trees,
            "hardware_manifest_sha256": input_hashes[str(hw / "build-manifest.json")]}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", choices=("hardware", "linux", "image"), required=True)
    parser.add_argument("--out", type=Path, required=True, help="new directory under target/zybo-test")
    parser.add_argument("--ip", type=Path)
    parser.add_argument("--vendor", type=Path, default=Path("/opt/Xilinx/2025.2"))
    parser.add_argument("--kernel-cache", type=Path)
    parser.add_argument("--uboot-cache", type=Path)
    parser.add_argument("--base-rootfs", type=Path)
    parser.add_argument("--hardware", type=Path)
    parser.add_argument("--linux", type=Path)
    parser.add_argument("--tunnel-bin", type=Path)
    parser.add_argument("--uio-bin", type=Path)
    parser.add_argument("--binary-evidence", type=Path,
                        help="test_target.py evidence for the supplied static programs")
    parser.add_argument("--docker-image", help="explicit builder image ID or tag")
    parser.add_argument("--container-name", help="unique name for this build only")
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    if args.stage == "hardware" and args.ip is None:
        parser.error("hardware needs --ip")
    if args.stage == "linux" and any(getattr(args, name) is None for name in
            ("kernel_cache", "uboot_cache", "base_rootfs", "docker_image", "container_name")):
        parser.error("linux needs --kernel-cache, --uboot-cache, --base-rootfs, --docker-image, --container-name")
    if args.stage == "image" and any(getattr(args, name) is None for name in
            ("hardware", "linux", "tunnel_bin", "uio_bin", "docker_image", "container_name")):
        parser.error("image needs --hardware, --linux, --tunnel-bin, --uio-bin, --docker-image, --container-name")
    if args.jobs < 1 or args.jobs > 32:
        parser.error("--jobs must be between 1 and 32")
    if args.container_name and not re.fullmatch(r"tunnel-zybo-[a-zA-Z0-9_.-]+", args.container_name):
        parser.error("--container-name must start with tunnel-zybo- and contain safe name characters")
    output = args.out.resolve()
    allowed = (ROOT / "target/zybo-test").resolve()
    if not output.is_relative_to(allowed) or output == allowed:
        parser.error("--out must be a new child directory under target/zybo-test")
    output.mkdir(parents=True, exist_ok=False)
    (output / "logs").mkdir()
    started = time.time()
    try:
        manifest = {"hardware": hardware, "linux": linux, "image": image}[args.stage](args, output)
        manifest["elapsed_seconds"] = round(time.time() - started, 3)
        manifest["status"] = "passed"
        write_json(output / "build-manifest.json", manifest)
        print(f"PASS artifacts: {output}", flush=True)
    except Exception as error:
        write_json(output / "FAILED.json", {"status": "failed", "error": str(error),
                   "elapsed_seconds": round(time.time() - started, 3),
                   "physical_hardware_tested": False})
        raise


if __name__ == "__main__":
    main()
