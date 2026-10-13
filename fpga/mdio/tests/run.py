#!/usr/bin/env python3
"""Build and run the MDIO master bench against the DP83867 model, its self-checks and a Yosys check."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
MDIO = ROOT / "fpga/mdio"
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(variable, None)

RTL = MDIO / "rtl/tunnel_mdio.sv"
TESTS = [MDIO / "tests/mdio_tb.cpp", MDIO / "tests/dp83867_model.h"]
# A PASS must report exactly this coverage; change it only with the bench.
EXPECTED = {"scenarios": 7, "operations": 73, "phy_frames": 85, "no_responses": 5,
            "mdc_rises": 8060, "setup_checks": 6784}
# The bench's timing minimums at 125 MHz: setup and hold of station-driven
# bits at the fastest divider (3), and the fastest MDC period (20.8 MHz).
TIMING = {"min_setup_ps": 16000, "min_hold_ps": 32000, "min_period_ps": 48000}
MUTATIONS = {"phy-id": "PHYIDR1 of PHY 1", "late-release": "MDIO bus contention"}


def run(command: list[str], log: Path) -> str:
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=ENV, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log.write_text(result.stdout)
    if result.returncode:
        print(result.stdout, end="", flush=True)
        raise RuntimeError(f"command exit={result.returncode}; log={log}")
    return result.stdout


def counts(text: str) -> dict[str, int]:
    return {key: int(value) for key, value in re.findall(r"(\w+)=(-?\d+)", text)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=MDIO / ".build/sim")
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    verilator, yosys = shutil.which("verilator"), shutil.which("yosys")
    if not verilator or not yosys:
        raise RuntimeError("Verilator and Yosys required: nix develop --command python3 fpga/mdio/tests/run.py")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    sources = [Path(__file__).resolve(), STRICT_CPP, RTL, *TESTS]
    hashes = {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in sources}
    build = output / "obj"
    run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
         "--top-module", "tunnel_mdio", "--Mdir", str(build), "-j", str(args.jobs),
         "-CFLAGS", "-std=c++20 -O2 -Wall -Wextra -Werror", str(RTL), str(TESTS[0])],
        output / "build.log")
    run([sys.executable, str(STRICT_CPP), str(TESTS[0]), "--build", str(build)], output / "strict-cpp.log")
    binary = build / "Vtunnel_mdio"
    log = run([str(binary)], output / "run.log")
    observed = counts(log)
    if "PASS mdio " not in log:
        raise RuntimeError("driver exited zero without its PASS report")
    for key, value in {**EXPECTED, **TIMING}.items():
        if observed.get(key) != value:
            raise RuntimeError(f"incomplete run: {key} expected={value} actual={observed.get(key)}")
    print(log, end="", flush=True)
    for mutation, reason in MUTATIONS.items():
        result = subprocess.run([str(binary), mutation], cwd=ROOT, env=ENV, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        (output / f"mutation-{mutation}.log").write_text(result.stdout)
        if result.returncode != 1 or "FAIL " not in result.stdout or reason not in result.stdout:
            raise RuntimeError(f"driver accepted mutation {mutation}: {result.stdout}")
    print(f"PASS driver self-check: {len(MUTATIONS)} mutations rejected", flush=True)
    script = f"read_verilog -sv {RTL}; hierarchy -check -top tunnel_mdio; proc; opt; check -assert; stat"
    run([yosys, "-Q", "-T", "-p", script], output / "synthesis.log")
    print("PASS synthesis: tunnel_mdio check -assert", flush=True)
    for source, digest in hashes.items():
        if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"source changed during verification; rerun: {source}")
    tools = {"verilator": subprocess.run([verilator, "--version"], env=ENV, text=True,
                                         stdout=subprocess.PIPE).stdout.strip()}
    (output / "results.json").write_text(json.dumps({
        "pass": True, "status": "passed", "run": observed, "expected": EXPECTED, "timing": TIMING,
        "mutations_rejected": sorted(MUTATIONS),
        "synthesis": "yosys check -assert on tunnel_mdio",
        "compiler": "Verilator --assert -Wall; C++20 -O2 -Wall -Wextra -Werror, plus strict_cpp.py",
        "tools": tools, "sources_sha256": hashes,
        "limits": ["Zero-delay pads: board MDIO/MDC trace delay and the IOBUF are not modeled.",
                   "The DP83867 model covers the registers that the bring-up uses, not the whole device.",
                   "No PHY or board was accessed."]}, indent=2) + "\n")
    print(f"PASS MDIO simulation; evidence={output}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
