#!/usr/bin/env python3
"""Build real Rust oracle fixtures, then compare the FPGA engine with Verilator."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
SIM_ENV = os.environ.copy()
# T3's application library path can load a different glibc/libstdc++ into a
# Nix-built simulator before main. Use the executable's compiled runtime paths.
SIM_ENV.pop("LD_LIBRARY_PATH", None)
COMPILER_ENV = SIM_ENV.copy()
# This executable has no external C++ dependencies. Host /usr search paths
# injected by T3 must not select host libc headers/libraries over the Nix tools.
for variable in ("NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    COMPILER_ENV.pop(variable, None)


def run(command: list[str], env: dict[str, str] | None = None) -> None:
    print("+ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=ROOT, check=True, env=env)


def verify_counts(log: str, manifest: dict) -> None:
    """A PASS must cover the entire generated trace, including output metadata."""
    observed = {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", log)}
    expected = manifest["compared"]
    comparisons = {
        "scenarios": len(manifest["scenarios"]),
        "configs": expected["configs"] + expected["rejected_configs"],
        "rx_packets": expected["rx_packets"],
        "rx_bytes": expected["rx_bytes"] + expected["rx_prefix_bytes"],
        "capture_samples": expected["capture_samples"],
        "source_samples": expected["source_samples"],
        "status_snapshots": expected["status_snapshots"],
        "tx_bytes": expected["tx_bytes"] - observed.get("reset_discarded_tx_bytes", 0),
        "tx_packets": expected["tx_packets"] - observed.get("reset_discarded_tx_packets", 0),
    }
    if "PASS C" not in log:
        raise RuntimeError("driver exited zero without its complete PASS report")
    for key, value in comparisons.items():
        if observed.get(key) != value:
            raise RuntimeError(f"incomplete comparison: {key} expected={value} actual={observed.get(key)}")


def check_driver(binary: Path, fixtures: Path) -> None:
    """Ensure sample, byte and counter mismatches each produce the promised failure."""
    trace = (fixtures / "trace.txt").read_text().splitlines()
    cases = (("SAMPLE", "capture expected"), ("DATAGRAM", "TX expected"),
             ("STATUS", "counter mismatch"))
    for command, reason in cases:
        mutant = trace.copy()
        for index, line in enumerate(mutant):
            fields = line.split()
            if fields and fields[0] == command:
                if command == "DATAGRAM":
                    fields[1] = ("01" if fields[1][:2] != "01" else "02") + fields[1][2:]
                else:
                    fields[1] = str(int(fields[1]) + 1)
                mutant[index] = " ".join(fields)
                break
        else:
            raise RuntimeError(f"no {command} fixture for driver self-check")
        path = fixtures / f"mutated-{command.lower()}.txt"
        path.write_text("\n".join(mutant) + "\n")
        result = subprocess.run([str(binary), str(path), "0"], cwd=ROOT,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                env=SIM_ENV)
        (fixtures / f"mutated-{command.lower()}.log").write_text(result.stdout)
        if result.returncode != 1 or "FAIL " not in result.stdout or reason not in result.stdout:
            raise RuntimeError(f"driver failed to reject mutated {command}: {result.stdout}")
    print("PASS driver self-check: 3 intentional sample/byte/counter mismatches rejected", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--channels", type=int, choices=(2, 128), action="append",
                        help="build channel count (repeatable; defaults to both)")
    parser.add_argument("--output", type=Path, default=ROOT / "fpga/sim/.build",
                        help="generated fixtures, Verilator builds, and run logs")
    parser.add_argument("--fixtures-only", action="store_true",
                        help="check official vectors and generate traces without RTL/tools")
    parser.add_argument("--jobs", type=int, default=min(os.cpu_count() or 1, 4))
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    channels = args.channels or [2, 128]
    if len(set(channels)) != len(channels):
        parser.error("duplicate --channels values")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    run(["cargo", "build", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-oracle"])
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--no-deps"], cwd=ROOT, text=True))
    oracle = Path(metadata["target_directory"]) / "debug/tunnel-fpga-oracle"
    for count in channels:
        run([str(oracle), str(output / f"c{count}"), str(count)])
    if args.fixtures_only:
        print("PASS Rust vector verification and fixture generation; RTL was not run.")
        return
    if not shutil.which("verilator"):
        raise RuntimeError("Verilator is required; run this command in the parent's FPGA Nix shell")
    rtl = sorted((ROOT / "fpga/rtl").rglob("*.sv"))
    if not (ROOT / "fpga/rtl/tunnel_media_engine.sv").is_file():
        raise RuntimeError("missing RTL: fpga/rtl/tunnel_media_engine.sv; fixtures are ready")
    for count in channels:
        fixtures = output / f"c{count}"
        build = fixtures / "obj"
        run(["verilator", "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
             "--top-module", "tunnel_media_engine", "--Mdir", str(build),
             "-j", str(args.jobs), "-GCHANNELS=" + str(count), "-GPACKET_SAMPLES=3",
             "-GLATENCY_SAMPLES=16", "-GRATE_HZ=96000", "-GRING_SLOTS=16",
             "-I" + str(ROOT / "fpga/rtl"), "-CFLAGS",
             f"-std=c++20 -O2 -Wall -Wextra -Werror -DTEST_CHANNELS={count}",
             *map(str, rtl), str(ROOT / "fpga/sim/media_engine_tb.cpp")], env=COMPILER_ENV)
        for stalls in (0, 1):
            command = [str(build / "Vtunnel_media_engine"), str(fixtures / "trace.txt"), str(stalls)]
            print("+ " + " ".join(command), flush=True)
            result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, text=True, env=SIM_ENV)
            log = fixtures / ("stalled.log" if stalls else "continuous.log")
            log.write_text(result.stdout)
            print(result.stdout, end="", flush=True)
            if result.returncode:
                raise RuntimeError(f"differential comparison failed (exit {result.returncode}); log: {log}")
            verify_counts(result.stdout, json.loads((fixtures / "manifest.json").read_text()))
        if count == channels[0]:
            check_driver(build / "Vtunnel_media_engine", fixtures)
    print("PASS all requested RTL configurations in continuous and bounded-stall modes")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
