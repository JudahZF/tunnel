#!/usr/bin/env python3
"""Qualify FPGA media, time, network and AXI test logic; never access hardware."""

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
from types import ModuleType

ROOT = Path(__file__).resolve().parents[2]
# Shared by every agent that runs Vivado on this machine.
VIVADO_LOCK = "/tmp/quanta-vivado.lock"
MAC_PARTS = ("xc7z020clg400-2",)  # Qubit 2 plan: speed grade -2 or faster


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "target/fpga-test")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--vivado", type=Path, help="also package and route reference IP with this Vivado executable")
    parser.add_argument("--part", help="explicit reference part for --vivado; does not select a board")
    parser.add_argument("--period-ns", type=float, default=40.0)
    parser.add_argument("--mac-part", action="append",
                        help=f"Qubit 2 pin-plan part for the RGMII MAC harness with --vivado "
                             f"(default: {', '.join(MAC_PARTS)})")
    parser.add_argument("--board-build", type=Path, nargs=2, action="append", default=[],
                        metavar=("HARDWARE", "IMAGE"),
                        help="also verify a matching Zybo hardware/image pair; repeat for both targets")
    parser.add_argument("--board-vendor", type=Path, default=Path("/opt/Xilinx/2025.2"),
                        help="vendor installation for emitted board reset-model verification")
    args = parser.parse_args()
    if args.jobs < 1 or args.period_ns <= 0:
        parser.error("jobs and period must be positive")
    if bool(args.vivado) != bool(args.part):
        parser.error("--vivado and --part are required together")
    required = ("cargo", "verilator", "yosys", "cc", "c++", "armv7l-unknown-linux-gnueabihf-gcc")
    if args.vivado:
        required += ("flock",)
    for tool in required:
        if shutil.which(tool) is None:
            parser.error(f"missing {tool}; run inside nix develop")
    output = args.output.resolve()
    if output.exists() and any(output.iterdir()):
        parser.error("output directory must be empty; preserve earlier evidence with a new --output")
    output.mkdir(parents=True, exist_ok=True)
    logs = output / "logs"
    logs.mkdir(exist_ok=True)
    evidence: dict[str, object] = {
        "format_version": 3,
        "started_utc": datetime.now(timezone.utc).isoformat(),
        "scope": "media profiles, bounded runtime layout/four-flow host tests, exact time, clock, network, "
                 "RGMII Ethernet MAC with PTP timestamps, its PS driver co-simulation, MDIO master and AXI bench IP",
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
        sources = [ROOT / name for name in ("flake.nix", "flake.lock", "Cargo.toml", "Cargo.lock")]
        sources += sorted(p for p in (ROOT / "crates").rglob("*")
                          if p.is_file() and (p.suffix == ".rs" or p.name == "Cargo.toml"))
        sources += sorted(p for p in (ROOT / "spec").rglob("*") if p.is_file())
        sources += sorted(p for p in (ROOT / "fpga").rglob("*")
                          if p.is_file() and ".build" not in p.parts and "__pycache__" not in p.parts
                          and not p.is_relative_to(output))
        return {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in sources}

    evidence["source_sha256"] = source_hashes()
    evidence_path = output / "evidence.json"
    board_inputs: list[tuple[Path, Path, dict[str, object], dict[str, object], str, str]] = []

    def sha(path: Path) -> str:
        with path.open("rb") as stream:
            return hashlib.file_digest(stream, "sha256").hexdigest()

    board_helper: ModuleType | None = None

    def guard_board_inputs() -> None:
        if board_helper is None:
            return
        for hardware, image, hw_manifest, image_manifest, hw_sha, image_sha in board_inputs:
            if sha(hardware / "build-manifest.json") != hw_sha or sha(image / "build-manifest.json") != image_sha:
                raise ValueError("board build manifest changed during qualification")
            board_helper.guard_hardware(hardware, hw_manifest)
            board_helper.guard(image_manifest["source_hashes"])
            for name, expected in image_manifest["artifact_hashes"].items():
                if sha(image / name) != expected:
                    raise ValueError(f"board image artifact changed: {image / name}")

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
        if args.board_build:
            helper_path = ROOT / "fpga/tools/build_zybo.py"
            helper_bytes = helper_path.read_bytes()
            if hashlib.sha256(helper_bytes).hexdigest() != evidence["source_sha256"][str(helper_path.relative_to(ROOT))]:
                raise RuntimeError("board helper changed after the source snapshot")
            board_helper = ModuleType("qualification_board_builder")
            board_helper.__file__ = str(helper_path)
            exec(compile(helper_bytes, str(helper_path), "exec"), board_helper.__dict__)
        for tool in required:
            run("version-" + tool, [tool, "--version"])
        board_results = []
        for index, (hardware_path, image_path) in enumerate(args.board_build):
            hardware, image = hardware_path.resolve(), image_path.resolve()
            hw_sha, image_sha = sha(hardware / "build-manifest.json"), sha(image / "build-manifest.json")
            hw_manifest = json.loads((hardware / "build-manifest.json").read_text())
            image_manifest = json.loads((image / "build-manifest.json").read_text())
            if hw_manifest["status"] != "passed" or image_manifest["status"] != "passed":
                raise ValueError("selected board build did not pass")
            board_helper.guard_hardware(hardware, hw_manifest)
            if (image_manifest.get("hardware_manifest_sha256") != hw_sha or
                    image_manifest["hardware_build"] != hw_manifest):
                raise ValueError("selected image does not match its hardware manifest")
            if not image_manifest["artifact_ready_to_test"] or not image_manifest["checks"]["passed"]:
                raise ValueError("selected board image lacks passing assembly checks")
            board_inputs.append((hardware, image, hw_manifest, image_manifest, hw_sha, image_sha))
            guard_board_inputs()
            board_out = output / "board-builds" / str(index)
            board_out.mkdir(parents=True)
            reset_env = board_helper.vendor_env(args.board_vendor.resolve())
            reset_compiler_bin = None
            # The reset harness mounts GCC's bin directory at /usr/bin on NixOS.
            # A development-shell GCC wrapper directory lacks Bash and coreutils.
            system_bin = Path("/run/current-system/sw/bin")
            if not Path("/usr/bin/gcc").is_file() and all(
                    (system_bin / tool).is_file() for tool in ("gcc", "bash", "env")):
                reset_env["PATH"] = str(system_bin) + os.pathsep + reset_env["PATH"]
                reset_compiler_bin = str(system_bin)
            run(f"board-reset-{index}", [sys.executable, "fpga/board/reset-tests/run.py",
                                        "--hardware", str(hardware / "fpga"),
                                        "--out", str(board_out / "reset-proof"),
                                        "--vendor", str(args.board_vendor.resolve())],
                reset_env)
            reset_proof = json.loads((board_out / "reset-proof/evidence.json").read_text())
            if not reset_proof["passed"] or not reset_proof["old_aux_zero_mutant_detected"]:
                raise ValueError("selected board reset model did not pass")
            if sha(image / "hardware/reset-proof/evidence.json") != sha(hardware / "reset-proof/evidence.json"):
                raise ValueError("image contains a different reset proof")
            shutil.copy2(hardware / "build-manifest.json", board_out / "hardware-manifest.json")
            shutil.copy2(image / "build-manifest.json", board_out / "image-manifest.json")
            shutil.copy2(image / "image-check.json", board_out / "image-check.json")
            board_results.append({"hardware": str(hardware), "image": str(image),
                                  "hardware_manifest_sha256": hw_sha, "image_manifest_sha256": image_sha,
                                  "reset_compiler_bin": reset_compiler_bin,
                                  "reset_proof": reset_proof, "artifact_hashes": image_manifest["artifact_hashes"],
                                  "scope": image_manifest["scope"], "physical_hardware_tested": False})
        if board_results:
            evidence["board_builds"] = board_results
            evidence["board_artifacts_verified"] = True
        run("vector-drift", ["cargo", "run", "--locked", "-p", "tunnel-conformance",
                              "--bin", "tunnel-vectors", "--", "--check"])
        run("rust-rtl-differential", [sys.executable, "fpga/sim/run.py", "--output",
                                      str(output / "sim"), "--jobs", str(args.jobs), "--waves"])
        coverage = json.loads((output / "sim/coverage.json").read_text())
        if coverage["status"] != "passed" or not coverage["full_suite"]:
            raise RuntimeError("full media/time profile suite did not pass")
        for name, vector_set in coverage["official_sets"].items():
            if vector_set["rust_verified_count"] != vector_set["expected_count"] or any(
                    vector_set["rtl_passed"][mode]["count"] != vector_set["expected_count"]
                    for mode in ("continuous", "stalled")):
                raise RuntimeError(f"incomplete official vector comparison: {name}")
        evidence["media_time_coverage"] = coverage
        for name, directory in (("runtime-layout-transition", "runtime-layout"),
                                ("four-flow-host-burst", "multiflow")):
            run(name, [sys.executable, f"fpga/{directory}/tests/run.py", "--output",
                       str(output / directory), "--jobs", str(args.jobs)])
            result = json.loads((output / directory / "results.json").read_text())
            if not result["pass"] or result["status"] != "passed" or not result["inputs_frozen"]:
                raise RuntimeError(f"{name} qualification did not pass")
            evidence[directory.replace("-", "_")] = result
        run("network-rx-and-media", [sys.executable, "fpga/net/tests/run.py", "--output",
                                     str(output / "net-rx"), "--jobs", str(args.jobs)])
        evidence["network_rx"] = json.loads((output / "net-rx/results.json").read_text())
        run("clock-actions-and-timestamps", [sys.executable, "fpga/clock/tests/run.py", "--output",
                                             str(output / "clock"), "--jobs", str(args.jobs)])
        clock = json.loads((output / "clock/evidence.json").read_text())
        if clock["result"] != "pass":
            raise RuntimeError("clock action suite did not pass")
        evidence["clock"] = clock
        run("network-tx-and-media", [sys.executable, "fpga/net_tx/tests/run.py", "--output",
                                     str(output / "net-tx"), "--jobs", str(args.jobs)])
        network_tx = json.loads((output / "net-tx/results.json").read_text())
        if not network_tx["pass"] or network_tx["status"] != "passed" or not network_tx["inputs_frozen"]:
            raise RuntimeError("full network transmit/composition suite did not pass")
        evidence["network_tx"] = network_tx
        run("ethernet-mac-and-ptp-timestamps", [sys.executable, "fpga/mac/tests/run.py", "--output",
                                                str(output / "mac"), "--jobs", str(args.jobs)])
        mac = json.loads((output / "mac/results.json").read_text())
        if not mac["pass"] or mac["status"] != "passed" or not mac["inputs_frozen"]:
            raise RuntimeError("Ethernet MAC qualification did not pass")
        evidence["ethernet_mac"] = mac
        run("mac-ps-driver-cosim", [sys.executable, "fpga/mac/tests/cosim/run.py", "--output",
                                    str(output / "mac-cosim"), "--jobs", str(args.jobs)])
        mac_cosim = json.loads((output / "mac-cosim/results.json").read_text())
        if not mac_cosim["pass"] or mac_cosim["status"] != "passed":
            raise RuntimeError("MAC PS driver co-simulation did not pass")
        evidence["mac_ps_cosim"] = mac_cosim
        run("mac-latency-calibration-tool", [sys.executable, "fpga/mac/tools/latency_calibration.py", "--self-test"])
        run("mdio-master-and-phy-model", [sys.executable, "fpga/mdio/tests/run.py", "--output",
                                          str(output / "mdio"), "--jobs", str(args.jobs)])
        mdio = json.loads((output / "mdio/results.json").read_text())
        if not mdio["pass"] or mdio["status"] != "passed":
            raise RuntimeError("MDIO master qualification did not pass")
        evidence["mdio"] = mdio
        run("board-clock-network-bench", [sys.executable, "fpga/board/test-shell/tests/run.py", "--output",
                                          str(output / "test-shell"), "--jobs", str(args.jobs)])
        bench = json.loads((output / "test-shell/results.json").read_text())
        if not bench["pass"] or bench["status"] != "passed" or not bench["inputs_frozen"]:
            raise RuntimeError("board clock/network bench qualification did not pass")
        evidence["board_bench"] = bench
        run("rust-oracle-clippy", ["cargo", "clippy", "--locked", "-p", "tunnel-conformance",
                                   "--all-targets", "--", "-D", "warnings"])
        env = dict(build_env, BOARD_BUILD_DIR=str(output / "axi"))
        run("axi-protocol-and-real-core", ["bash", "fpga/board/tests/run.sh", "all"], env)
        run("uio-client-refusals", ["bash", "fpga/board/tests/client_test.sh"])
        run("uio-host-build", ["make", "-C", "fpga/board/client", "CC=cc", f"OUTPUT={output / 'tunnel-uio-test-host'}"])
        static_libdir = build_env.get("TUNNEL_ARM_STATIC_LIBDIR")
        static_link = "-static" + (" -L" + static_libdir if static_libdir else "")
        run("uio-arm-build", ["make", "-C", "fpga/board/client", "CC=armv7l-unknown-linux-gnueabihf-gcc",
                              "CPPFLAGS=-march=armv7-a+simd -mtune=cortex-a9 -mfpu=neon -mfloat-abi=hard",
                              "LDFLAGS=" + static_link, f"OUTPUT={output / 'tunnel-uio-test-arm'}"])
        run("bench-arm-build", ["armv7l-unknown-linux-gnueabihf-gcc", "-O2", "-march=armv7-a+simd",
                                "-mtune=cortex-a9",
                                "-mfpu=neon", "-mfloat-abi=hard", "-std=c11", "-Wall", "-Wextra",
                                "-Werror", "-Wconversion", "-Wshadow", "-pedantic", "-static",
                                *(["-L" + static_libdir] if static_libdir else []),
                                "-I", str(output / "test-shell"),
                                str(ROOT / "fpga/board/test-shell/client/tunnel_bench.c"),
                                "-o", str(output / "tunnel-bench-arm")])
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
        for name in ("tunnel-arm", "tunnel-uio-test-arm", "tunnel-bench-arm"):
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
                run(name, ["flock", VIVADO_LOCK, vivado, "-mode", "batch", "-nojournal",
                           "-log", str(logs / f"{name}-vivado.log"),
                           "-source", str(ROOT / script), "-tclargs", *parameters], vivado_env, vivado_work)
            # The MAC runner takes the same lock per run and limits Vivado to 4 threads.
            # It routes the Qubit 2 pin plan; only its recommended PHY mode must pass.
            mac_parts = args.mac_part or list(MAC_PARTS)
            run("vivado-mac-timing", [sys.executable, "fpga/mac/vivado/run.py", "--vivado", vivado,
                                      "--output", str(output / "mac-timing"),
                                      *[argument for part in mac_parts for argument in ("--part", part)]],
                vivado_env)
            mac_timing = json.loads((output / "mac-timing/summary.json").read_text())
            required_runs = [run_ for run_ in mac_timing["runs"] if run_["required"]]
            if sorted(run_["part"] for run_ in required_runs) != sorted(mac_parts):
                raise RuntimeError("RGMII MAC harness did not route every requested part")
            for run_ in required_runs:
                slack = run_["result"]["slack_ns"]
                if run_["exit_code"] or slack["wns"] < 0 or slack["whs"] < 0:
                    raise RuntimeError(f"RGMII MAC harness failed timing on {run_['part']}")
            evidence["mac_timing"] = mac_timing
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
        guard_board_inputs()
        if evidence["source_sha256"] != source_hashes():
            raise RuntimeError("sources changed during qualification; run again after edits finish")
        evidence["finished_utc"] = datetime.now(timezone.utc).isoformat()
        save()
        bundle = output / "tunnel-fpga-test.tar.gz"
        with tarfile.open(bundle, "w:gz") as archive:
            for name in ("tunnel-arm", "tunnel-uio-test-arm", "tunnel-bench-arm", "evidence.json"):
                archive.add(output / name, arcname="tunnel-fpga-test/" + name)
            for directory in ("rtl", "board", "tools", "sim", "time", "clock", "net", "net_tx",
                              "runtime-layout", "multiflow", "mac", "mdio"):
                archive.add(ROOT / "fpga" / directory, arcname="tunnel-fpga-test/fpga/" + directory,
                            filter=lambda info: None if {"__pycache__", ".build"}.intersection(Path(info.name).parts) else info)
            for directory in ("sim", "net-rx", "net-tx", "clock", "test-shell", "logs", "board-builds",
                              "runtime-layout", "multiflow", "mac", "mdio", "mac-cosim"):
                for path in sorted((output / directory).rglob("*")):
                    if path.is_file() and path.suffix in (".json", ".log", ".txt", ".vcd"):
                        archive.add(path, arcname="tunnel-fpga-test/evidence/" + str(path.relative_to(output)))
            for name in ("README.md", "INTERFACE.md"):
                archive.add(ROOT / "fpga" / name, arcname="tunnel-fpga-test/fpga/" + name)
            if args.vivado:
                archive.add(output / "vivado-ip/ip", arcname="tunnel-fpga-test/ip")
                archive.add(output / "vivado-route", arcname="tunnel-fpga-test/reference-route")
                for path in sorted((output / "mac-timing").rglob("*")):
                    if path.is_file() and path.suffix in (".rpt", ".json"):
                        archive.add(path, arcname="tunnel-fpga-test/mac-timing/" +
                                    str(path.relative_to(output / "mac-timing")))
        print(f"PASS test target; evidence: {evidence_path}")
        print(f"Test bundle: {bundle}")
        return 0
    except (OSError, ValueError, RuntimeError, KeyError, TypeError) as error:
        evidence["passed"] = False
        evidence["error"] = str(error)
        save()
        print(f"FAIL {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
