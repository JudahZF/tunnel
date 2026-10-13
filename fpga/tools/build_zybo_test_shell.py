#!/usr/bin/env python3
"""Build new Zybo clock/network bench artifacts; never accesses real hardware."""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import sys
import time
from types import ModuleType
import xml.etree.ElementTree as ET
from zipfile import ZipFile

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]
SHELL = ROOT / "fpga/board/test-shell"
HELPER_PATH = ROOT / "fpga/tools/build_zybo.py"
HELPER_BYTES = HELPER_PATH.read_bytes()
HELPER_SHA256 = hashlib.sha256(HELPER_BYTES).hexdigest()
legacy = ModuleType("legacy_builder")
legacy.__file__ = str(HELPER_PATH)
# Hash and execute the same bytes; a later helper edit must fail the guard.
exec(compile(HELPER_BYTES, str(HELPER_PATH), "exec"), legacy.__dict__)


def rtl_sources() -> list[Path]:
    return sorted([*(SHELL / "rtl").glob("*.sv"), *(ROOT / "fpga/clock/rtl").glob("*.sv"),
                   *(ROOT / "fpga/net/rtl").glob("*.sv"), *(ROOT / "fpga/net_tx/rtl").glob("*.sv")])


def frozen(paths: list[Path]) -> dict[str, str]:
    hashes = legacy.frozen([*paths, HELPER_PATH])
    if hashes[str(HELPER_PATH.relative_to(ROOT))] != HELPER_SHA256:
        raise ValueError("imported helper differs from the loaded code")
    return hashes


def guard(hashes: dict[str, str]) -> None:
    legacy.guard(hashes)
    if legacy.sha(HELPER_PATH) != HELPER_SHA256:
        raise ValueError("imported helper differs from the loaded code")


def handoff(path: Path) -> dict[str, object]:
    tree = ET.parse(path).getroot()
    modules = {m.attrib["INSTANCE"]: m for m in tree.findall(".//MODULE")}
    ps = modules["ps7"]
    ps_params = {p.attrib["NAME"]: p.attrib["VALUE"] for p in ps.findall("./PARAMETERS/PARAMETER")}
    assert float(ps_params["PCW_ACT_FPGA0_PERIPHERAL_FREQMHZ"]) == 25
    assert ps_params["PCW_ENET0_ENET0_IO"] == "MIO 16 .. 27"
    clk = ps.find('./PORTS/PORT[@NAME="FCLK_CLK0"]')
    assert clk is not None
    results = []
    for name, base, signature in (("media", 0x43C10000, 0x544D4531),
                                   ("clockbench", 0x43C11000, 0x54434B31),
                                   ("netloop", 0x43C12000, 0x544E4C31)):
        if name not in modules:
            assert name == "media"
            continue
        module = modules[name]
        ranges = [r for r in ps.findall(".//MEMRANGE") if r.attrib.get("INSTANCE") == name]
        assert len(ranges) == 1
        aperture = ranges[0].attrib
        low, high = int(aperture["BASEVALUE"], 0), int(aperture["HIGHVALUE"], 0)
        assert (low, high-low+1) == (base, 4096)
        assert aperture["MASTERBUSINTERFACE"] == "M_AXI_GP0"
        block = module.find(f'./ADDRESSBLOCKS/ADDRESSBLOCK[@NAME="{aperture["ADDRESSBLOCK"]}"]')
        port = module.find('./PORTS/PORT[@NAME="clk"]')
        reset = module.find('./PORTS/PORT[@NAME="aresetn"]')
        assert block is not None and int(block.attrib["RANGE"]) == 4096
        assert port is not None and port.attrib["CLKFREQUENCY"] == "25000000"
        assert port.attrib["SIGNAME"] == clk.attrib["SIGNAME"]
        assert reset is not None and reset.attrib["POLARITY"] == "ACTIVE_LOW"
        results.append({"uio_name": name, "map_name": block.attrib["NAME"], "base_address": base,
                        "bytes": 4096, "signature": signature, "abi": 0x10000,
                        "clock_hz": 25000000, "clock_signal": port.attrib["SIGNAME"],
                        "reset_signal": reset.attrib["SIGNAME"]})
    assert len({r["reset_signal"] for r in results}) == 1
    return {"devices": results, "hwh_sha256": legacy.sha(path), "clock_hz": 25000000,
            "ps_clock_hz": round(float(ps_params["PCW_CRYSTAL_PERIPHERAL_FREQMHZ"])*1000000),
            "gem0_mio": ps_params["PCW_ENET0_ENET0_IO"], "physical_hardware_tested": False}


def hardware(args: argparse.Namespace, out: Path) -> dict[str, object]:
    hashes = frozen(rtl_sources() + [Path(__file__).resolve(),
                                     *legacy.hardware_sources("build_zybo_test_shell.tcl")])
    vendor_reset_hashes = legacy.reset_vendor_hashes(args.vendor)
    frozen_rtl = out / "source"
    frozen_rtl.mkdir()
    for path in rtl_sources():
        shutil.copy2(path, frozen_rtl / path.name)
    media_hashes = legacy.tree_hashes(args.ip)
    shutil.copytree(args.ip, out / "media-ip")
    legacy.guard_tree(out / "media-ip", media_hashes)
    frozen_rtl_hashes = legacy.tree_hashes(frozen_rtl)
    for path in (out / "media-ip/src").glob("*.sv"):
        original = ROOT / ("fpga/board" if path.name == "tunnel_media_axi.sv" else "fpga/rtl") / path.name
        assert original.is_file() and legacy.sha(path) == legacy.sha(original)
        hashes[str(original.relative_to(ROOT))] = legacy.sha(original)
    legacy.write_json(out / "source-hashes.json", hashes)
    guard(hashes)
    legacy.guard(vendor_reset_hashes)
    legacy.guard_tree(args.ip, media_hashes)
    env = legacy.vendor_env(args.vendor)
    legacy.run([str(args.vendor / "Vivado/bin/vivado"), "-mode", "batch", "-nojournal", "-source",
                str(ROOT / "fpga/board/tcl/build_zybo_test_shell.tcl"), "-log", str(out / "logs/vivado.log"),
                "-tclargs", str(out / "media-ip"), str(frozen_rtl), str(out / "fpga"),
                "0" if args.without_media else "1"], out, "hardware", env)
    guard(hashes)
    legacy.guard(vendor_reset_hashes)
    legacy.guard_tree(out / "media-ip", media_hashes)
    legacy.guard_tree(args.ip, media_hashes)
    legacy.guard_tree(frozen_rtl, frozen_rtl_hashes)
    xsa = out / "fpga/tunnel_zybo_z7_10.xsa"
    bit = out / "fpga/tunnel_zybo_z7_10.bit"
    with ZipFile(xsa) as archive:
        system = ET.fromstring(archive.read("sysdef.xml"))
        assert system.find("SYSTEMINFO").attrib["PART"] == legacy.PART
        bits = [n for n in archive.namelist() if n.endswith(".bit")]
        hwhs = [n for n in archive.namelist() if n.endswith(".hwh")]
        assert len(bits) == len(hwhs) == 1 and archive.read(bits[0]) == bit.read_bytes()
        (out / "fpga/system.hwh").write_bytes(archive.read(hwhs[0]))
    identity = handoff(out / "fpga/system.hwh")
    legacy.run([sys.executable, str(ROOT / "fpga/board/reset-tests/run.py"),
                "--hardware", str(out / "fpga"), "--out", str(out / "reset-proof"),
                "--vendor", str(args.vendor)], out, "reset-proof", env)
    reset_proof = json.loads((out / "reset-proof/evidence.json").read_text())
    legacy.run([str(args.vendor / "Vitis/bin/xsct"), str(ROOT / "fpga/board/tcl/build_zybo_z7_10_fsbl.tcl"),
                str(xsa), str(out / "fsbl")], out, "fsbl", env)
    guard(hashes)
    legacy.guard(vendor_reset_hashes)
    legacy.guard_tree(out / "media-ip", media_hashes)
    legacy.guard_tree(args.ip, media_hashes)
    legacy.guard_tree(frozen_rtl, frozen_rtl_hashes)
    return {"kind": "clock-network-bench-hardware", "result": json.loads((out / "fpga/result.json").read_text()),
            "handoff": identity, "source_hashes": hashes, "media_ip_hashes": media_hashes,
            "ip_hashes": media_hashes, "ip_directory": "media-ip", "frozen_rtl_hashes": frozen_rtl_hashes,
            "artifact_hashes": legacy.hardware_artifacts(out), "reset_proof": reset_proof,
            "vendor_reset_hashes": vendor_reset_hashes,
            "loaded_helper_sha256": HELPER_SHA256,
            "xsa_sha256": legacy.sha(xsa), "bit_sha256": legacy.sha(bit),
            "fsbl": legacy.elf_check(out / "fsbl/tunnel_zybo_z7_10_fsbl.elf", True),
            "physical_hardware_tested": False, "scope": "AXI clock actuator, synthetic-FCS Ethernet TX/RX logic loopback"}


def image(args: argparse.Namespace, out: Path) -> dict[str, object]:
    if args.hardware is None:
        raise ValueError("image stage requires --hardware")
    hw, cache = args.hardware.resolve(), args.cache_image.resolve()
    manifest = json.loads((hw / "build-manifest.json").read_text())
    cached = json.loads((cache / "build-manifest.json").read_text())
    assert manifest["status"] == cached["status"] == "passed"
    guard(manifest["source_hashes"])
    legacy.guard_hardware(hw, manifest)
    hashes = frozen([Path(__file__).resolve(), *(SHELL / "client").glob("*"),
                     SHELL / "image/assemble.py", SHELL / "OPERATOR.md"])
    cache_paths = [cache / "rootfs.tar", cache / "boot/tunnel-zybo-z7-10.dtb", cache / "assemble.py", cache / "build-manifest.json"]
    cache_paths += [cache / "boot" / n for n in ("uImage", "u-boot.elf", "u-boot.dtb", "linux.config", "uboot.config", "kernel.release")]
    cache_hashes = {str(p.relative_to(cache)):legacy.sha(p) for p in cache_paths}
    hardware_manifest_sha256 = legacy.sha(hw / "build-manifest.json")
    for name, value in cache_hashes.items():
        if name == "build-manifest.json":
            continue
        if name == "assemble.py":
            assert cached["source_hashes"]["fpga/board/zybo-z7-10/image/assemble.py"] == value
        else:
            assert cached["artifact_hashes"][name] == value
    identity = handoff(hw / "fpga/system.hwh")
    (out / "boot").mkdir()
    (out / "hardware").mkdir()
    (out / "bin").mkdir()
    for name in ("tunnel_zybo_z7_10.bit", "tunnel_zybo_z7_10.xsa", "system.hwh", "timing.rpt", "utilization.rpt", "drc.rpt", "check-timing.rpt", "result.json"):
        shutil.copy2(hw / "fpga" / name, out / "hardware" / name)
    shutil.copy2(hw / "fsbl/tunnel_zybo_z7_10_fsbl.elf", out / "hardware")
    assert legacy.sha(out / "hardware/tunnel_zybo_z7_10.bit") == manifest["bit_sha256"]
    assert legacy.sha(out / "hardware/tunnel_zybo_z7_10.xsa") == manifest["xsa_sha256"]
    assert legacy.sha(out / "hardware/tunnel_zybo_z7_10_fsbl.elf") == manifest["fsbl"]["sha256"]
    shutil.copytree(hw / "reset-proof", out / "hardware/reset-proof",
                    ignore=shutil.ignore_patterns("xsim.dir", "*.wdb"))
    for name in ("uImage", "u-boot.elf", "u-boot.dtb", "linux.config", "uboot.config", "kernel.release"):
        shutil.copy2(cache / "boot" / name, out / "boot" / name)
    shutil.copytree(SHELL / "client", out / "client")
    devices = {d["uio_name"]:d for d in identity["devices"]}
    header = []
    for prefix, name in (("CLOCK", "clockbench"), ("NET", "netloop")):
        device=devices[name]
        header += [f'#define {prefix}_UIO_NAME "{device["uio_name"]}"',
                   f'#define {prefix}_MAP_NAME "{device["map_name"]}"',
                   f'#define {prefix}_BASE 0x{device["base_address"]:08x}u']
    (out / "client/handoff.h").write_text("\n".join(header)+"\n")
    legacy.write_json(out / "handoff.json", identity)
    shutil.copy2(SHELL / "OPERATOR.md", out / "OPERATOR.md")
    shutil.copy2(SHELL / "image/assemble.py", out / "assemble.py")
    bif=out / "tunnel.bif"
    bif.write_text('the_ROM_image:\n{\n    [bootloader] "hardware/tunnel_zybo_z7_10_fsbl.elf"\n    "hardware/tunnel_zybo_z7_10.bit"\n    "boot/u-boot.elf"\n}\n')
    legacy.run([str(args.vendor / "Vitis/bin/bootgen"),"-arch","zynq","-image",str(bif),"-o",str(out / "boot/BOOT.bin")],out,"bootgen",legacy.vendor_env(args.vendor))
    legacy.run([str(args.vendor / "Vitis/bin/bootgen"),"-arch","zynq","-read",str(out / "boot/BOOT.bin")],out,"bootgen-read",legacy.vendor_env(args.vendor))
    guard(hashes)
    guard(manifest["source_hashes"])
    legacy.guard_hardware(hw, manifest)
    legacy.run(["docker","run","--rm","--name",args.container_name,
                "--mount",f"type=bind,source={out},target=/out",
                "--mount",f"type=bind,source={cache},target=/cache-ro,readonly",
                "--mount",f"type=bind,source={args.vendor},target=/opt/Xilinx/2025.2,readonly",
                args.docker_image,"python3","/out/assemble.py"],out,"image-assemble")
    guard(hashes)
    guard(manifest["source_hashes"])
    legacy.guard_hardware(hw, manifest)
    assert legacy.sha(hw / "build-manifest.json") == hardware_manifest_sha256
    assert cache_hashes == {str(p.relative_to(cache)):legacy.sha(p) for p in cache_paths}
    checks=json.loads((out / "image-check.json").read_text())
    assert checks["passed"]
    artifact_hashes={str(p.relative_to(out)):legacy.sha(p) for folder in ("boot","bin","hardware","client")
                     for p in sorted((out / folder).rglob("*")) if p.is_file()}
    artifact_hashes.update({n:legacy.sha(out / n) for n in ("rootfs.ext4","rootfs.tar","boot.vfat","sdcard.img","sdcard.img.gz","OPERATOR.md","handoff.json","image-check.json","assemble.py")})
    (out / "SHA256SUMS").write_text("".join(f"{value}  {name}\n" for name,value in sorted(artifact_hashes.items())))
    return {"kind":"clock-network-bench-sd-image", "hardware_build":manifest,
            "source_hashes":hashes,"cache_path":str(cache),"cache_hashes":cache_hashes,
            "hardware_manifest_sha256":hardware_manifest_sha256,"loaded_helper_sha256":HELPER_SHA256,
            "docker_image":args.docker_image,"handoff":identity,"checks":checks,
            "client":legacy.elf_check(out / "bin/tunnel-bench",True),"artifact_hashes":artifact_hashes,
            "artifact_ready_to_test":True,"physical_hardware_tested":False,
            "scope":"live clock actuator and synthetic-FCS full Ethernet TX/RX loopback; unchanged media ABI 1.0"}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", choices=("hardware", "image"), required=True)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--ip", type=Path, default=ROOT / "target/zybo-test/hardware-20261008-v2/ip")
    parser.add_argument("--vendor", type=Path, default=Path("/opt/Xilinx/2025.2"))
    parser.add_argument("--without-media", action="store_true")
    parser.add_argument("--hardware", type=Path)
    parser.add_argument("--cache-image", type=Path, default=ROOT / "target/zybo-test/image-20261008-v4")
    parser.add_argument("--docker-image", default="sha256:d7fa83065c848ed377394250b406f4bb2574382c8c8933e72c8b6ebb6cc09de8")
    parser.add_argument("--container-name", default="tunnel-zybo-test-shell-image")
    args = parser.parse_args()
    out = args.out.resolve()
    allowed = (ROOT / "target/zybo-test-shell").resolve()
    if not out.is_relative_to(allowed) or out == allowed:
        parser.error("output must be a new child of target/zybo-test-shell")
    out.mkdir(parents=True, exist_ok=False)
    (out / "logs").mkdir()
    started = time.monotonic()
    try:
        result = hardware(args, out) if args.stage == "hardware" else image(args, out)
        result.update(status="passed", elapsed_seconds=round(time.monotonic()-started, 3))
        legacy.write_json(out / "build-manifest.json", result)
        print(f"PASS artifacts {out}", flush=True)
    except Exception as error:
        legacy.write_json(out / "FAILED.json", {"status": "failed", "error": str(error),
                          "physical_hardware_tested": False})
        raise


if __name__ == "__main__":
    main()
