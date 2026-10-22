#!/usr/bin/env python3
"""Strict clock checks. Run inside the project FPGA Nix development shell."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
# T3 injects a loader path and host /usr search flags. Keep all children on
# their own Nix runtime/compiler paths, including Cargo and generated binaries.
for name in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(name, None)


def run(command: list[str], log: Path | None = None) -> str:
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=ENV, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if log:
        log.write_text(result.stdout)
    if result.returncode:
        print(result.stdout, end="", flush=True)
        raise RuntimeError(f"command failed ({result.returncode}); log={log}")
    return result.stdout


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "fpga/clock/.build")
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    verilator = shutil.which("verilator")
    if verilator is None:
        raise RuntimeError("Verilator is required; use nix develop -c python3 fpga/clock/tests/run.py")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    sources = [Path(__file__).resolve(), STRICT_CPP, ROOT / "fpga/clock/tests/clock_tb.cpp",
               ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-clock-oracle.rs",
               *sorted((ROOT / "fpga/clock/rtl").glob("*.sv"))]
    source_hashes = {str(path.relative_to(ROOT)): hashlib.sha256(path.read_bytes()).hexdigest()
                     for path in sources}
    run(["cargo", "build", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-clock-oracle"], output / "cargo.log")
    metadata = json.loads(run(["cargo", "metadata", "--format-version=1", "--no-deps"]))
    oracle = Path(metadata["target_directory"]) / "debug/tunnel-fpga-clock-oracle"
    reports = []
    strict_checks = []
    fixture_hashes = {}
    # Non-power-of-two queue and non-integral nominal reference clock are
    # deliberate: they detect pointer wrap and fixed-point rounding assumptions.
    for reference, depth in ((125_000_000, 3), (100_000_000, 1), (122_880_000, 4), (25_000_000, 2)):
        case = output / f"r{reference}-d{depth}"
        case.mkdir(parents=True, exist_ok=True)
        (case / "obj").mkdir(exist_ok=True)
        run([str(oracle), str(case), str(reference)], case / "oracle.log")
        manifest = json.loads((case / "rust-manifest.json").read_text())
        for fixture in (case / "fixtures.txt", case / "rust-manifest.json"):
            fixture_hashes[str(fixture.relative_to(output))] = hashlib.sha256(fixture.read_bytes()).hexdigest()
        run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
             "--top-module", "tunnel_disciplined_clock", "--Mdir", str(case / "obj"), "-j", str(args.jobs),
             f"-GREF_HZ={reference}", f"-GEVENT_DEPTH={depth}", "-CFLAGS",
             f"-std=c++20 -O2 -Wall -Wextra -Werror -DTEST_REF_HZ={reference} -DTEST_DEPTH={depth}",
             str(ROOT / "fpga/clock/rtl/tunnel_disciplined_clock.sv"),
             str(ROOT / "fpga/clock/rtl/tunnel_clock_frequency.sv"),
             str(ROOT / "fpga/clock/rtl/tunnel_clock_initialize.sv"),
             str(ROOT / "fpga/clock/rtl/tunnel_timestamp_queue.sv"),
             str(ROOT / "fpga/clock/tests/clock_tb.cpp")], case / "build.log")
        command = [sys.executable, str(STRICT_CPP), str(ROOT / "fpga/clock/tests/clock_tb.cpp"),
                   "--build", str(case / "obj"), "--define", f"TEST_REF_HZ={reference}",
                   "--define", f"TEST_DEPTH={depth}"]
        strict_log = case / "strict-cpp.log"
        print(run(command, strict_log), end="", flush=True)
        strict_checks.append({"argv": command, "log": str(strict_log), "exit_code": 0,
                              "log_sha256": hashlib.sha256(strict_log.read_bytes()).hexdigest()})
        text = run([str(case / "obj/Vtunnel_disciplined_clock"), str(case / "fixtures.txt")], case / "simulation.log")
        result = json.loads(text.strip().splitlines()[-1])
        if result["result"] != "pass":
            raise RuntimeError("testbench did not report pass")
        for key in ("rust_seed_vectors", "rust_step_actions", "rust_frequency_actions", "rust_state_actions"):
            if result[key] != manifest[key]:
                raise RuntimeError(f"incomplete comparison {key}: {result[key]} != {manifest[key]}")
        reports.append(result)
        print(json.dumps(result, sort_keys=True), flush=True)
    # The PS bridge and PPS (../ps, ../rtl/tunnel_clock_pps.sv) with the Rust
    # board driver; that runner freezes its own sources.
    run([sys.executable, str(ROOT / "fpga/clock/tests/cosim/run.py"), "--output", str(output / "cosim"),
         "--jobs", str(args.jobs)], output / "cosim.log")
    bridge = json.loads((output / "cosim/results.json").read_text())
    if not bridge["pass"]:
        raise RuntimeError("clock bridge co-simulation did not pass")
    for source, expected_sha in source_hashes.items():
        if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != expected_sha:
            raise RuntimeError(f"source changed during verification; rerun: {source}")
    evidence = {
        "result": "pass",
        "verilator_flags": ["--assert", "-Wall"],
        "cxx_flags": ["-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror"],
        "strict_cpp_checks": strict_checks,
        "source_sha256": source_hashes,
        "fixtures_sha256": fixture_hashes,
        "simulations": reports,
        "bridge_cosim": bridge,
        "phy_accuracy_qualified": False,
        "target_timing_qualified": False,
    }
    (output / "evidence.json").write_text(json.dumps(evidence, indent=2) + "\n")


if __name__ == "__main__":
    main()
