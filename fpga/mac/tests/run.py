#!/usr/bin/env python3
"""Build and run the RGMII MAC simulation, its self-checks and a Yosys check."""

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
MAC = ROOT / "fpga/mac"
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(variable, None)

RTL = sorted((MAC / "rtl").glob("*.sv"))
QUEUE = ROOT / "fpga/clock/rtl/tunnel_timestamp_queue.sv"
ADAPTERS = [ROOT / "fpga/net/rtl/tunnel_net_rx.sv", ROOT / "fpga/net_tx/rtl/tunnel_net_tx.sv"]
TESTS = [MAC / "tests/xilinx_models.sv", MAC / "tests/tunnel_mac_test.sv", MAC / "tests/mac_tb.cpp"]
# A PASS must report exactly this coverage; change it only with the bench.
EXPECTED = {"scenarios": 17, "rx_frames": 535, "ps_frames": 449, "ps_bytes": 177758, "tx_frames": 144,
            "tx_bytes": 74433, "rx_timestamps": 112, "tx_timestamps": 18, "media_payloads": 68,
            "ts_drops": 5, "counter_checks": 41}
MUTATIONS = {"rx-timestamp": "media arrival_ns mismatch", "tx-timestamp": "TX timestamp expected",
             "frame-byte": "TX frame 0 mismatch"}


def run(command: list[str], log: Path) -> str:
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=ENV, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log.write_text(result.stdout)
    if result.returncode:
        print(result.stdout, end="", flush=True)
        raise RuntimeError(f"command exit={result.returncode}; log={log}")
    return result.stdout


def frozen() -> dict[str, str]:
    """Inputs this MAC was verified against; a change needs a new MAC review."""
    expected = json.loads((MAC / "evidence/frozen-inputs.json").read_text())
    changed = [path for path, digest in expected.items()
               if hashlib.sha256((ROOT / path).read_bytes()).hexdigest() != digest]
    if changed:
        raise RuntimeError(f"frozen input changed: {changed}")
    return expected


def counts(text: str) -> dict[str, int]:
    return {key: int(value) for key, value in re.findall(r"(\w+)=(-?\d+)", text)}


def synthesis(output: Path) -> dict:
    yosys = shutil.which("yosys")
    if not yosys:
        raise RuntimeError("Yosys required; use the repository Nix shell")
    core = [p for p in RTL if not p.name.startswith("tunnel_rgmii")]
    netlist = output / "mac-synthesis.json"
    script = (f"read_verilog -sv {' '.join(map(str, core + [QUEUE]))}; hierarchy -check -top tunnel_mac; "
              "proc; opt; memory_dff; opt_clean; memory_collect; check -assert; stat; "
              f"write_json {netlist}")
    run([yosys, "-Q", "-T", "-p", script], output / "synthesis.log")
    memories = {}
    for module_name, module in json.loads(netlist.read_text())["modules"].items():
        for name, cell in module["cells"].items():
            if cell["type"] == "$mem_v2":
                p = cell["parameters"]
                base = re.search(r"tunnel_\w+", module_name)
                memories[f"{base.group(0) if base else module_name}.{name}"] = {
                    key: int(p[key], 2) for key in ("SIZE", "WIDTH", "RD_PORTS", "WR_PORTS")}
    buffer = {"SIZE": 4096, "WIDTH": 9, "RD_PORTS": 1, "WR_PORTS": 1}
    found = [m for key, m in memories.items() if key.endswith(".ps_ram")]
    if len(found) != 2 or any(m != buffer for m in found):
        raise RuntimeError(f"unexpected PS buffer inference: {memories}")
    print("PASS synthesis: tunnel_mac check -assert; two 4096 x 9 PS buffers, one read/one write", flush=True)
    return memories


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=MAC / ".build/sim")
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    verilator = shutil.which("verilator")
    if not verilator:
        raise RuntimeError("Verilator required: nix develop --command python3 fpga/mac/tests/run.py")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    frozen_inputs = frozen()
    sources = [Path(__file__).resolve(), STRICT_CPP, *RTL, QUEUE, *ADAPTERS, *TESTS]
    hashes = {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in sources}
    runs = {}
    for shift in (2, 0):  # 2: PHY without TX delay; 0: PHY TX delay on (Qubit 2 DP83867)
        build = output / f"obj-txc{shift}"
        run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
             "--top-module", "tunnel_mac_test", "--Mdir", str(build), "-j", str(args.jobs), "-GTS_DEPTH=4",
             f"-GTXC_SHIFT_NS={shift}",
             "-CFLAGS", f"-std=c++20 -O2 -Wall -Wextra -Werror -DTEST_TXC_SHIFT_NS={shift}",
             str(TESTS[0]), *map(str, RTL), str(QUEUE), *map(str, ADAPTERS), str(TESTS[1]), str(TESTS[2])],
            output / f"build-txc{shift}.log")
        strict = [sys.executable, str(STRICT_CPP), str(TESTS[2]), "--build", str(build),
                  "--define", f"TEST_TXC_SHIFT_NS={shift}"]
        run(strict, output / f"strict-cpp-txc{shift}.log")
        binary = build / "Vtunnel_mac_test"
        log = run([str(binary)], output / f"run-txc{shift}.log")
        observed = counts(log)
        if "PASS mac " not in log:
            raise RuntimeError("driver exited zero without its PASS report")
        for key, value in EXPECTED.items():
            if observed.get(key) != value:
                raise RuntimeError(f"incomplete run (TXC {shift} ns): {key} expected={value} actual={observed.get(key)}")
        if not (-4_050_000 < observed["rx_min_fs"] and observed["rx_max_fs"] <= 4_050_000 and
                -50_000 < observed["tx_min_fs"] and observed["tx_max_fs"] < 50_000):
            raise RuntimeError("timestamp error outside the documented bounds")
        if observed["rx_second_borrows"] == 0 or observed["tx_second_carries"] == 0:
            raise RuntimeError("second-boundary compensation not exercised")
        print(log, end="", flush=True)
        for mutation, reason in MUTATIONS.items():
            result = subprocess.run([str(binary), mutation], cwd=ROOT, env=ENV, text=True,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            (output / f"mutation-txc{shift}-{mutation}.log").write_text(result.stdout)
            if result.returncode != 1 or "FAIL " not in result.stdout or reason not in result.stdout:
                raise RuntimeError(f"driver accepted mutation {mutation} (TXC {shift} ns): {result.stdout}")
        print(f"PASS driver self-check (TXC {shift} ns): {len(MUTATIONS)} expectation mutations rejected", flush=True)
        runs[f"txc_shift_{shift}ns"] = observed
    memories = synthesis(output)
    for source, digest in hashes.items():
        if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"source changed during verification; rerun: {source}")
    frozen()
    tools = {"verilator": subprocess.run([verilator, "--version"], env=ENV, text=True,
                                         stdout=subprocess.PIPE).stdout.strip()}
    (output / "results.json").write_text(json.dumps({
        "pass": True, "status": "passed", "inputs_frozen": True, "frozen_sources_sha256": frozen_inputs,
        "runs": runs, "expected": EXPECTED, "mutations_rejected": sorted(MUTATIONS),
        "synthesis": {"check": "yosys check -assert on tunnel_mac", "memories": memories},
        "compiler": "Verilator --assert -Wall; C++20 -O2 -Wall -Wextra -Werror, plus strict_cpp.py",
        "tools": tools, "sources_sha256": hashes,
        "limits": ["Zero-delay primitive models: I/O timing is covered by vivado/, not here.",
                   "No PHY, board, PS driver or physical latency is exercised."]}, indent=2) + "\n")
    print(f"PASS RGMII MAC simulation; evidence={output}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
