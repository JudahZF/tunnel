#!/usr/bin/env python3
"""Co-simulate the Rust MAC driver, bridge and PHY bring-up with the Verilated MAC, frame port and MDIO RTL."""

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
COSIM = ROOT / "fpga/mac/tests/cosim"
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(variable, None)

RTL = [ROOT / "fpga/mac/tests/xilinx_models.sv", *sorted((ROOT / "fpga/mac/rtl").glob("*.sv")),
       ROOT / "fpga/clock/rtl/tunnel_timestamp_queue.sv", ROOT / "fpga/mdio/rtl/tunnel_mdio.sv",
       COSIM / "tunnel_mac_ps_test.sv"]
BENCH = COSIM / "cosim_tb.cpp"
MODEL = ROOT / "fpga/mdio/tests/dp83867_model.h"
RUST = [ROOT / "crates/tunnel-host/tests/mac_cosim.rs", ROOT / "crates/tunnel-host/tests/dp83867/mod.rs",
        *sorted((ROOT / "crates/tunnel-host/src/mac").glob("*.rs"))]
# A PASS must report exactly this coverage; change it only with the tests.
EXPECTED_MAC = {"rx_frames": 18, "rx_timestamps": 9, "tx_frames": 4, "tx_timestamps": 2,
                "rx_lost": 6, "rx_missing": 6, "tx_error_max_ps": 0}
EXPECTED_PHY = {"phys": 2, "reapplied": 1}
MUTATIONS = {"rx-pin": "RX", "tx-pin": "TX error"}
TEST = ["cargo", "test", "--locked", "-p", "tunnel-host", "--test", "mac_cosim", "--",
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
    line = next((line for line in text.splitlines() if tag in line), None)
    if line is None:
        raise RuntimeError(f"no {tag} report")
    return {key: int(value) for key, value in re.findall(r"(\w+)=(-?\d+)", line)}


def frame_port_synthesis(output: Path) -> dict:
    yosys = shutil.which("yosys")
    if not yosys:
        raise RuntimeError("Yosys required; use the repository Nix shell")
    netlist = output / "frame-port.json"
    port = ROOT / "fpga/mac/rtl/tunnel_mac_frame_port.sv"
    script = (f"read_verilog -sv {port}; hierarchy -check -top tunnel_mac_frame_port; proc; opt; "
              f"memory_dff; opt_clean; memory_collect; check -assert; stat; write_json {netlist}")
    run([yosys, "-Q", "-T", "-p", script], output / "synthesis.log")
    memories = {name: {key: int(cell["parameters"][key], 2) for key in ("SIZE", "WIDTH", "RD_PORTS", "WR_PORTS")}
                for module in json.loads(netlist.read_text())["modules"].values()
                for name, cell in module["cells"].items() if cell["type"] == "$mem_v2"}
    window = {"SIZE": 384, "WIDTH": 32, "RD_PORTS": 1, "WR_PORTS": 1}
    if len(memories) != 2 or any(memory != window for memory in memories.values()):
        raise RuntimeError(f"unexpected frame port memories: {memories}")
    print("PASS synthesis: tunnel_mac_frame_port check -assert; two 384 x 32 one-read/one-write RAMs", flush=True)
    return memories


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=COSIM / ".build")
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    verilator = shutil.which("verilator")
    if not verilator or not shutil.which("cargo"):
        raise RuntimeError("Verilator and cargo required: nix develop --command python3 fpga/mac/tests/cosim/run.py")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    sources = [Path(__file__).resolve(), STRICT_CPP, *RTL, BENCH, MODEL, *RUST]
    hashes = {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in sources}
    build = output / "obj"
    run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
         "--top-module", "tunnel_mac_ps_test", "--Mdir", str(build), "-j", str(args.jobs),
         "-CFLAGS", "-std=c++20 -O2 -Wall -Wextra -Werror", *map(str, RTL), str(BENCH)],
        output / "build.log")
    run([sys.executable, str(STRICT_CPP), str(BENCH), "--build", str(build)], output / "strict-cpp.log")
    binary = build / "Vtunnel_mac_ps_test"
    env = dict(ENV, TUNNEL_MAC_COSIM=str(binary))
    env.pop("COSIM_MUTATION", None)
    log = run(TEST, output / "cargo-test.log", env).stdout
    if "test result: ok. 2 passed" not in log:
        raise RuntimeError("the two co-simulation tests did not both pass")
    mac, phy = counts(log, "COSIM-MAC"), counts(log, "COSIM-PHY")
    for observed, expected in ((mac, EXPECTED_MAC), (phy, EXPECTED_PHY)):
        for key, value in expected.items():
            if observed.get(key) != value:
                raise RuntimeError(f"incomplete run: {key} expected={value} actual={observed.get(key)}")
    if not (-5000 <= mac["rx_error_min_ps"] and mac["rx_error_max_ps"] <= 4000):
        raise RuntimeError("RX timestamp error outside (-4, +4] ns plus the ns truncation")
    print("\n".join(line for line in log.splitlines() if "COSIM-" in line or "test result" in line), flush=True)
    for mutation, reason in MUTATIONS.items():
        result = run(TEST + ["timestamps_and_frames"], output / f"mutation-{mutation}.log",
                     dict(env, COSIM_MUTATION=mutation), check=False)
        if result.returncode == 0 or f"{reason}" not in result.stdout or "panicked" not in result.stdout:
            raise RuntimeError(f"the Rust checks accepted mutation {mutation}")
    print(f"PASS self-check: {len(MUTATIONS)} pin-time mutations rejected by the Rust checks", flush=True)
    memories = frame_port_synthesis(output)
    for source, digest in hashes.items():
        if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"source changed during verification; rerun: {source}")
    tools = {"verilator": subprocess.run([verilator, "--version"], env=ENV, text=True,
                                         stdout=subprocess.PIPE).stdout.strip()}
    (output / "results.json").write_text(json.dumps({
        "pass": True, "status": "passed", "mac": mac, "phy": phy,
        "expected": {"mac": EXPECTED_MAC, "phy": EXPECTED_PHY},
        "mutations_rejected": sorted(MUTATIONS), "frame_port_memories": memories,
        "compiler": "Verilator --assert -Wall; C++20 -O2 -Wall -Wextra -Werror, plus strict_cpp.py; cargo test --locked",
        "tools": tools, "sources_sha256": hashes,
        "limits": ["Zero-delay primitive models and an ideal PHY: no board, PHY silicon or PS timing.",
                   "Register accesses go through a pipe, not the Zynq GP port or UIO.",
                   "The TAP side is a fake; the Linux kernel path is not run."]}, indent=2) + "\n")
    print(f"PASS MAC/PS co-simulation; evidence={output}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, KeyError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
