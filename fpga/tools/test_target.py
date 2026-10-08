#!/usr/bin/env python3
"""Build and qualify the injected-time FPGA test target; never access hardware."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tarfile
import time

ROOT = Path(__file__).resolve().parents[2]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "target/fpga-test")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--vivado", type=Path, help="also package and route reference IP with this Vivado executable")
    parser.add_argument("--part", help="explicit reference part for --vivado; does not select a board")
    parser.add_argument("--period-ns", type=float, default=40.0)
    args = parser.parse_args()
    if args.jobs < 1 or args.period_ns <= 0:
        parser.error("jobs and period must be positive")
    if bool(args.vivado) != bool(args.part):
        parser.error("--vivado and --part are required together")
    required = ("cargo", "verilator", "yosys", "cc", "armv7l-unknown-linux-gnueabihf-gcc")
    for tool in required:
        if shutil.which(tool) is None:
            parser.error(f"missing {tool}; run inside nix develop")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    logs = output / "logs"
    logs.mkdir(exist_ok=True)
    evidence: dict[str, object] = {
        "format_version": 1,
        "started_utc": datetime.now(timezone.utc).isoformat(),
        "scope": "one-flow injected-time UDP payload logic and AXI4-Lite test IP",
        "physical_hardware_tested": False,
        "steps": [],
    }
    steps: list[dict[str, object]] = []
    evidence["steps"] = steps
    build_env = dict(os.environ)
    # T3's application libraries can override the Nix-linked simulator runtime.
    for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
        build_env.pop(variable, None)
    def source_hashes() -> dict[str, str]:
        sources = [ROOT / "flake.nix", ROOT / "flake.lock",
                   ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-oracle.rs"]
        sources += sorted(p for p in (ROOT / "fpga").rglob("*")
                          if p.is_file() and ".build" not in p.parts and "__pycache__" not in p.parts
                          and not p.is_relative_to(output))
        return {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in sources}

    evidence["source_sha256"] = source_hashes()
    evidence_path = output / "evidence.json"

    def save() -> None:
        evidence_path.write_text(json.dumps(evidence, indent=2) + "\n")

    def run(name: str, command: list[str], environment: dict[str, str] | None = None,
            working_directory: Path = ROOT) -> None:
        print(f"{name}: running", flush=True)
        log = logs / f"{name}.log"
        start = time.monotonic()
        with log.open("w") as stream:
            result = subprocess.run(command, cwd=working_directory, env=environment or build_env,
                                    stdout=stream, stderr=subprocess.STDOUT)
        steps.append({"name": name, "command": command, "exit_code": result.returncode,
                      "seconds": round(time.monotonic() - start, 3), "log": str(log)})
        save()
        if result.returncode:
            print(log.read_text()[-12000:], file=sys.stderr)
            raise RuntimeError(f"{name} failed; see {log}")
        print(f"{name}: PASS", flush=True)

    try:
        for tool in required:
            run("version-" + tool, [tool, "--version"])
        run("rust-rtl-differential", [sys.executable, "fpga/sim/run.py", "--output",
                                      str(output / "sim"), "--jobs", str(args.jobs)])
        env = dict(build_env, BOARD_BUILD_DIR=str(output / "axi"))
        run("axi-protocol-and-real-core", ["bash", "fpga/board/tests/run.sh", "all"], env)
        run("uio-client-refusals", ["bash", "fpga/board/tests/client_test.sh"])
        run("uio-host-build", ["make", "-C", "fpga/board/client", "CC=cc", f"OUTPUT={output / 'tunnel-uio-test-host'}"])
        static_libdir = build_env.get("TUNNEL_ARM_STATIC_LIBDIR")
        static_link = "-static" + (" -L" + static_libdir if static_libdir else "")
        run("uio-arm-build", ["make", "-C", "fpga/board/client", "CC=armv7l-unknown-linux-gnueabihf-gcc",
                              "LDFLAGS=" + static_link, f"OUTPUT={output / 'tunnel-uio-test-arm'}"])
        arm_env = dict(build_env,
                       CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER="armv7l-unknown-linux-gnueabihf-gcc",
                       CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS="-C target-feature=+crt-static" +
                       (" -L native=" + static_libdir if static_libdir else ""))
        run("arm-cli-build", ["cargo", "build", "--locked", "--release", "-p", "tunnel-cli", "--no-default-features",
                              "--target", "armv7-unknown-linux-gnueabihf"], arm_env)
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--format-version=1", "--no-deps"], cwd=ROOT, text=True))
        shutil.copy2(Path(metadata["target_directory"]) / "armv7-unknown-linux-gnueabihf/release/tunnel",
                     output / "tunnel-arm")
        binaries: dict[str, dict[str, object]] = {}
        for name in ("tunnel-arm", "tunnel-uio-test-arm"):
            binary = (output / name).read_bytes()
            if binary[:6] != b"\x7fELF\x01\x01":
                raise RuntimeError(f"{name} is not a little-endian ELF32 executable")
            header = struct.unpack_from("<HHIIIIIHHHHHH", binary, 16)
            if header[1] != 40 or header[0] not in (2, 3):
                raise RuntimeError(f"{name} is not an ARM executable")
            program_types = [struct.unpack_from("<I", binary, header[4] + i * header[8])[0]
                             for i in range(header[9])]
            if 2 in program_types or 3 in program_types:
                raise RuntimeError(f"{name} requires dynamic linking; static ARM build expected")
            binaries[name] = {"machine": "ARM", "elf_class": 32, "static": True,
                              "bytes": len(binary), "sha256": hashlib.sha256(binary).hexdigest()}
        evidence["arm_binaries"] = binaries
        rtl = " ".join(str(p.relative_to(ROOT)) for p in sorted((ROOT / "fpga/rtl").glob("*.sv")))
        for channels in (2, 128):
            stat = output / f"xc7-core-c{channels}.json"
            script = (f"read_verilog -sv {rtl}; hierarchy -top tunnel_media_engine -chparam CHANNELS {channels}; "
                      f"synth_xilinx -family xc7 -noiopad -top tunnel_media_engine; check -assert; "
                      f'tee -o "{stat}" stat -json')
            run(f"xc7-core-c{channels}", ["yosys", "-Q", "-p", script])
            json.loads(stat.read_text())
        stat = output / "xc7-axi.json"
        script = (f"read_verilog -sv fpga/board/tunnel_media_axi.sv {rtl}; "
                  "synth_xilinx -family xc7 -noiopad -top tunnel_media_axi; check -assert; "
                  f'tee -o "{stat}" stat -json')
        run("xc7-axi", ["yosys", "-Q", "-p", script])
        json.loads(stat.read_text())
        if args.vivado:
            vivado = str(args.vivado.resolve())
            vivado_work = output / "vivado-work"
            vivado_work.mkdir(exist_ok=True)
            vivado_env = dict(build_env)
            library_path = vivado_env.get("TUNNEL_VIVADO_LIBRARY_PATH")
            if library_path:
                vivado_env["LD_LIBRARY_PATH"] = library_path + (
                    ":" + vivado_env["LD_LIBRARY_PATH"] if vivado_env.get("LD_LIBRARY_PATH") else "")
            for name, script, parameters in (
                ("vivado-package", "fpga/board/tcl/package_ip.tcl", [args.part, str(output / "vivado-ip")]),
                ("vivado-bd", "fpga/board/tcl/validate_bd.tcl",
                 [args.part, str(output / "vivado-ip/ip"), str(round(1e9 / args.period_ns)),
                  str(output / "vivado-bd")]),
                ("vivado-reference-route", "fpga/tools/implement_ooc.tcl",
                 [args.part, str(args.period_ns), str(output / "vivado-route")]),
            ):
                run(name, [vivado, "-mode", "batch", "-nojournal", "-log", str(logs / f"{name}-vivado.log"),
                           "-source", str(ROOT / script), "-tclargs", *parameters], vivado_env, vivado_work)
            components = list((output / "vivado-ip").rglob("component.xml"))
            if len(components) != 1:
                raise RuntimeError("Vivado did not produce exactly one IP component.xml")
            if not (output / "vivado-bd/validation.txt").read_text().startswith("PASS "):
                raise RuntimeError("packaged IP failed block-design validation")
            timing = json.loads((output / "vivado-route/result.json").read_text())
            if timing["setup_slack_ns"] < 0 or timing["hold_slack_ns"] < 0:
                raise RuntimeError("reference IP failed timing")
            evidence["reference_timing"] = timing
        for channels in (2, 128):
            evidence[f"c{channels}_oracle"] = json.loads((output / f"sim/c{channels}/manifest.json").read_text())
        evidence["passed"] = True
        if evidence["source_sha256"] != source_hashes():
            raise RuntimeError("sources changed during qualification; run again after edits finish")
        evidence["finished_utc"] = datetime.now(timezone.utc).isoformat()
        save()
        bundle = output / "tunnel-fpga-test.tar.gz"
        with tarfile.open(bundle, "w:gz") as archive:
            for name in ("tunnel-arm", "tunnel-uio-test-arm", "evidence.json"):
                archive.add(output / name, arcname="tunnel-fpga-test/" + name)
            for directory in ("rtl", "board", "tools"):
                archive.add(ROOT / "fpga" / directory, arcname="tunnel-fpga-test/fpga/" + directory,
                            filter=lambda info: None if "__pycache__" in Path(info.name).parts else info)
            for name in ("README.md", "INTERFACE.md"):
                archive.add(ROOT / "fpga" / name, arcname="tunnel-fpga-test/fpga/" + name)
            if args.vivado:
                archive.add(output / "vivado-ip/ip", arcname="tunnel-fpga-test/ip")
                archive.add(output / "vivado-route", arcname="tunnel-fpga-test/reference-route")
        print(f"PASS test target; evidence: {evidence_path}")
        print(f"Test bundle: {bundle}")
        return 0
    except (OSError, ValueError, RuntimeError) as error:
        evidence["passed"] = False
        evidence["error"] = str(error)
        save()
        print(f"FAIL {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
