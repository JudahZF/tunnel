#!/usr/bin/env python3
"""Qualify bounded post-MAC TX against independent Rust and frozen real RTL."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
TX = ROOT / "fpga/net_tx"
ORACLE = ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-net-tx-oracle.rs"
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(variable, None)
COMMANDS: list[dict] = []


def run(command: list[str], log: Path) -> str:
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=ENV, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log.write_text(result.stdout)
    COMMANDS.append({"argv": command, "log": str(log), "exit_code": result.returncode})
    if result.returncode:
        print(result.stdout, end="", flush=True)
        raise RuntimeError(f"command exit={result.returncode}; log={log}")
    if "PASS " in result.stdout:
        print(result.stdout, end="", flush=True)
    return result.stdout


def hashes(paths: list[Path]) -> dict[str, str]:
    return {str(path.relative_to(ROOT)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(set(paths)) if path.is_file()}


def frozen() -> dict[str, str]:
    expected = json.loads((TX / "evidence/frozen-inputs.json").read_text())
    actual = hashes([ROOT / path for path in expected])
    if actual != expected:
        changed = [path for path in expected if expected[path] != actual.get(path)]
        raise RuntimeError(f"frozen input changed: {changed}")
    return actual


def mutation_checks(binary: Path, trace: Path, output: Path) -> list[dict]:
    original = trace.read_text().splitlines()
    mutations = []
    for kind, failure in (("payload", "frame byte mismatch"), ("metadata", "output metadata mismatch"),
                          ("checksum", "frame byte mismatch")):
        lines = original.copy()
        fields = lines[-1].split()  # Real C2 media, untagged, computed UDP checksum.
        if kind == "metadata":
            fields.append(str(int(fields[16]) ^ 1))  # Independent expected epoch only.
        else:
            frame = bytearray.fromhex(fields[18])
            frame[42 if kind == "payload" else 40] ^= 1
            fields[18] = frame.hex()
        lines[-1] = " ".join(fields)
        mutant = output / f"mutated-{kind}.txt"
        mutant.write_text("\n".join(lines) + "\n")
        result = subprocess.run([str(binary), str(mutant), "0"], cwd=ROOT, env=ENV, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        log = output / f"mutated-{kind}.log"
        log.write_text(result.stdout)
        if result.returncode != 1 or "FAIL " + failure not in result.stdout:
            raise RuntimeError(f"mutation {kind} escaped detection: {result.stdout}")
        mutations.append({"kind": kind, "pass": True, "exit_code": result.returncode,
                          "expected_failure": failure, "log": str(log)})
    print("PASS mutations: payload, metadata and checksum mismatches fail")
    return mutations


def synthesis(output: Path) -> dict:
    yosys = shutil.which("yosys")
    if not yosys:
        raise RuntimeError("Yosys required; use the repository Nix shell")
    netlist = output / "synthesis.json"
    script = (f"read_verilog -sv {TX / 'rtl/tunnel_net_tx.sv'}; hierarchy -check -top tunnel_net_tx; "
              "proc; opt; memory_dff; opt_clean; memory_collect; check -assert; stat; "
              f"write_json {netlist}")
    run([yosys, "-Q", "-T", "-p", script], output / "synthesis.log")
    cells = json.loads(netlist.read_text())["modules"]["tunnel_net_tx"]["cells"]
    ram = cells["payload_ram"]["parameters"]
    observed = {key: int(ram[key], 2) for key in ("SIZE", "WIDTH", "RD_PORTS", "WR_PORTS", "RD_CLK_ENABLE", "WR_CLK_ENABLE")}
    if observed != {"SIZE": 5888, "WIDTH": 8, "RD_PORTS": 1, "WR_PORTS": 1, "RD_CLK_ENABLE": 1, "WR_CLK_ENABLE": 1}:
        raise RuntimeError(f"unexpected RAM inference {observed}")
    mapping = (f"read_verilog -sv {TX / 'rtl/tunnel_net_tx.sv'}; "
               "synth_xilinx -family xc7 -top tunnel_net_tx; check -assert; stat; "
               f"write_json {output / 'xc7-synthesis.json'}")
    log = run([yosys, "-Q", "-T", "-p", mapping], output / "xc7-synthesis.log")
    primitives: dict[str, int] = {}
    xc7 = json.loads((output / "xc7-synthesis.json").read_text())["modules"]["tunnel_net_tx"]["cells"]
    for cell in xc7.values():
        primitives[cell["type"]] = primitives.get(cell["type"], 0) + 1
    if not any(key.startswith("RAMB") for key in primitives) or "Found and reported 0 problems" not in log:
        raise RuntimeError("xc7 RAM mapping/check failed")
    print("PASS synthesis: 5888-byte clocked 1R/1W RAM; check -assert and generic xc7 mapping")
    return {"pass": True, "ram": observed, "xc7_primitives": primitives, "routed": False}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=TX / ".build")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--fixtures-only", action="store_true")
    parser.add_argument("--standalone-only", action="store_true")
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    fixtures = output / "fixtures"
    fixtures.mkdir(exist_ok=True)
    evidence = {"schema_version": 1, "pass": False, "status": "running", "started_utc": datetime.now(timezone.utc).isoformat(), "runs": [], "commands": COMMANDS}
    try:
        evidence["frozen_sources_sha256"] = frozen()
        evidence["sources_sha256"] = hashes([ORACLE, STRICT_CPP, TX / "README.md", *TX.glob("rtl/*.sv"), *TX.glob("tests/*.sv"), *TX.glob("tests/*.cpp"), *TX.glob("tests/*.py")])
        run(["cargo", "run", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-net-tx-oracle", "--", str(fixtures)], output / "oracle.log")
        run(["cargo", "clippy", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-net-tx-oracle", "--", "-D", "warnings"], output / "clippy.log")
        run(["rustfmt", "--edition", "2024", "--check", str(ORACLE)], output / "rustfmt.log")
        manifest = json.loads((fixtures / "manifest.json").read_text())
        evidence["oracle"] = manifest
        if args.fixtures_only:
            evidence.update({"pass": True, "status": "fixtures_only", "inputs_frozen": True})
        else:
            verilator = shutil.which("verilator")
            if not verilator:
                raise RuntimeError("Verilator required; use nix develop --command python3 fpga/net_tx/tests/run.py")
            evidence["tools"] = {name: run(command, output / f"{name}-version.log").strip()
                                 for name, command in (("verilator", [verilator, "--version"]), ("yosys", ["yosys", "-V"]), ("rustc", ["rustc", "--version"]), ("cxx", ["c++", "--version"]))}
            for slots in (2, 3, 4):
                label = f"standalone-s{slots}"
                build = output / label
                run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
                     "--top-module", "tunnel_net_tx", "--Mdir", str(build), f"-GPACKET_SLOTS={slots}", "-j", str(args.jobs),
                     "-CFLAGS", f"-std=c++20 -O2 -Wall -Wextra -Werror -DTEST_SLOTS={slots}",
                     str(TX / "rtl/tunnel_net_tx.sv"), str(TX / "tests/net_tx_tb.cpp")], output / f"{label}-build.log")
                run([sys.executable, str(STRICT_CPP), str(TX / "tests/net_tx_tb.cpp"),
                     "--build", str(build), "--define", f"TEST_SLOTS={slots}"],
                    output / f"{label}-strict-cpp.log")
                binary = build / "Vtunnel_net_tx"
                for stalled in (0, 1):
                    log = run([str(binary), str(fixtures / "trace.txt"), str(stalled)], output / f"{label}-stalls{stalled}.log")
                    counts = {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", log)}
                    if "PASS net_tx" not in log or counts.get("cases") != len(manifest["cases"]) or counts.get("scenarios") != len(manifest["cases"]) + 22:
                        raise RuntimeError("incomplete standalone comparison")
                    evidence["runs"].append({"kind": "standalone", "pass": True, **counts})
                if slots == 4:
                    evidence["mutations"] = mutation_checks(binary, fixtures / "trace.txt", fixtures)
            if not args.standalone_only:
                for channels in (2, 128):
                    label = f"composition-c{channels}"
                    build = output / label
                    sources = [TX / "rtl/tunnel_net_tx.sv", TX / "tests/tunnel_net_tx_media_test.sv", ROOT / "fpga/net/rtl/tunnel_net_rx.sv", *sorted((ROOT / "fpga/rtl").glob("*.sv"))]
                    run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
                         "--top-module", "tunnel_net_tx_media_test", "--Mdir", str(build), f"-GCHANNELS={channels}", "-j", str(args.jobs),
                         "-CFLAGS", f"-std=c++20 -O2 -Wall -Wextra -Werror -DTEST_CHANNELS={channels}",
                         *map(str, sources), str(TX / "tests/net_tx_media_tb.cpp")], output / f"{label}-build.log")
                    run([sys.executable, str(STRICT_CPP), str(TX / "tests/net_tx_media_tb.cpp"),
                         "--build", str(build), "--define", f"TEST_CHANNELS={channels}"],
                        output / f"{label}-strict-cpp.log")
                    for paced in ((0, 1) if channels == 128 else (0,)):
                        for stalled in (0, 1):
                            log = run([str(build / "Vtunnel_net_tx_media_test"), str(fixtures / "composition.txt"), str(stalled), str(paced)], output / f"{label}-stalls{stalled}-paced{paced}.log")
                            counts = {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", log)}
                            if "PASS composition" not in log or counts.get("frames") != 32:
                                raise RuntimeError("incomplete composition comparison")
                            evidence["runs"].append({"kind": "composition", "pass": True, **counts})
            evidence["synthesis"] = synthesis(output)
            frozen()
            evidence["fixtures_sha256"] = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in sorted(fixtures.glob("*")) if p.suffix in (".json", ".txt")}
            if evidence["sources_sha256"] != hashes([ROOT / path for path in evidence["sources_sha256"]]):
                raise RuntimeError("TX source changed during qualification")
            evidence["totals"] = {key: sum(item.get(key, 0) for item in evidence["runs"]) for key in ("scenarios", "frames", "bytes", "frame_bytes", "payload_bytes", "diagnostics", "config_errors", "samples")}
            evidence.update({"pass": True, "status": "passed", "inputs_frozen": True})
            print(f"PASS qualification runs={len(evidence['runs'])} status=passed", flush=True)
    except Exception as error:
        evidence.update({"status": "failed", "error": str(error)})
        raise
    finally:
        evidence["finished_utc"] = datetime.now(timezone.utc).isoformat()
        (output / "results.json").write_text(json.dumps(evidence, indent=2) + "\n")


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
