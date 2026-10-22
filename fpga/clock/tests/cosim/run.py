#!/usr/bin/env python3
"""Co-simulate the Rust fabric clock driver with the Verilated PS clock bridge, clock and PPS RTL."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[4]
COSIM = ROOT / "fpga/clock/tests/cosim"
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(variable, None)

RTL = [*sorted((ROOT / "fpga/clock/rtl").glob("*.sv")), ROOT / "fpga/clock/ps/tunnel_clock_axi.sv",
       ROOT / "fpga/board/test-shell/rtl/tunnel_test_axil.sv"]
BENCH = COSIM / "cosim_tb.cpp"
RUST = [ROOT / "crates/tunnel-host/tests/clock_cosim.rs", ROOT / "crates/tunnel-host/src/ptp/fabric/mod.rs",
        ROOT / "crates/tunnel-host/src/ptp/hardware.rs"]
# A PASS must report exactly this coverage; change it only with the tests.
EXPECTED = {"pps_rises": 3, "commands_refused": 5}
MUTATIONS = {"pps-late": "after the second"}
TEST = ["cargo", "test", "--locked", "-p", "tunnel-host", "--test", "clock_cosim", "--",
        "--ignored", "--nocapture", "--test-threads=1"]


def run(command: list[str], log: Path, env: dict[str, str] = ENV, check: bool = True) -> subprocess.CompletedProcess:
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log.write_text(result.stdout)
    if check and result.returncode:
        print(result.stdout[-8000:], end="", flush=True)
        raise RuntimeError(f"command exit={result.returncode}; log={log}")
    return result


def counts(text: str, tag: str) -> dict[str, int]:
    total: dict[str, int] = {}
    for line in text.splitlines():
        if tag in line:
            for key, value in re.findall(r"(\w+)=(-?\d+)", line):
                total[key] = total.get(key, 0) + int(value)
    if not total:
        raise RuntimeError(f"no {tag} report")
    return total


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=COSIM / ".build")
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    verilator = shutil.which("verilator")
    if not verilator or not shutil.which("cargo"):
        raise RuntimeError("Verilator and cargo required: nix develop --command python3 fpga/clock/tests/cosim/run.py")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    sources = [Path(__file__).resolve(), STRICT_CPP, *RTL, BENCH, *RUST]
    hashes = {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in sources}
    build = output / "obj"
    run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
         "--top-module", "tunnel_clock_axi", "--Mdir", str(build), "-j", str(args.jobs),
         "-GREF_HZ=125000000", "-CFLAGS", "-std=c++20 -O2 -Wall -Wextra -Werror",
         *map(str, RTL), str(BENCH)], output / "build.log")
    run([sys.executable, str(STRICT_CPP), str(BENCH), "--build", str(build)], output / "strict-cpp.log")
    binary = build / "Vtunnel_clock_axi"
    env = dict(ENV, TUNNEL_CLOCK_COSIM=str(binary))
    env.pop("COSIM_MUTATION", None)
    log = run(TEST, output / "cargo-test.log", env).stdout
    if "test result: ok. 2 passed" not in log:
        raise RuntimeError("the two co-simulation tests did not both pass")
    observed = counts(log, "COSIM-CLOCK")
    for key, value in EXPECTED.items():
        if observed.get(key) != value:
            raise RuntimeError(f"incomplete run: {key} expected={value} actual={observed.get(key)}")
    print("\n".join(line for line in log.splitlines() if "COSIM-" in line or "test result" in line), flush=True)
    for mutation, reason in MUTATIONS.items():
        result = run(TEST + ["pps"], output / f"mutation-{mutation}.log",
                     dict(env, COSIM_MUTATION=mutation), check=False)
        if result.returncode == 0 or reason not in result.stdout or "panicked" not in result.stdout:
            raise RuntimeError(f"the Rust checks accepted mutation {mutation}")
    print(f"PASS self-check: {len(MUTATIONS)} PPS mutation rejected by the Rust checks", flush=True)
    for source, digest in hashes.items():
        if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"source changed during verification; rerun: {source}")
    tools = {"verilator": subprocess.run([verilator, "--version"], env=ENV, text=True,
                                         stdout=subprocess.PIPE).stdout.strip()}
    (output / "results.json").write_text(json.dumps({
        "pass": True, "status": "passed", "counts": observed, "expected": EXPECTED,
        "mutations_rejected": sorted(MUTATIONS),
        "compiler": "Verilator --assert -Wall; C++20 -O2 -Wall -Wextra -Werror, plus strict_cpp.py; cargo test --locked",
        "tools": tools, "sources_sha256": hashes,
        "limits": ["One 125 MHz clock with ideal AXI timing: no Zynq GP port, interconnect or UIO.",
                   "The PPS pin is the register output; the output buffer, pin and trace delays are not modelled."]},
        indent=2) + "\n")
    print(f"PASS clock bridge co-simulation; evidence={output}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, KeyError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
