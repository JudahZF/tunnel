#!/usr/bin/env python3
"""Generate real Rust media fixtures; compare the post-MAC RTL and composition."""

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
NET = ROOT / "fpga/net"
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
ENV = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(variable, None)


def run(command: list[str], log: Path | None = None) -> str:
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=ENV, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if log:
        log.write_text(result.stdout)
    if result.returncode:
        print(result.stdout, end="", flush=True)
        raise RuntimeError(f"command exit={result.returncode}; log={log}")
    if not log or "PASS " in result.stdout:
        print(result.stdout, end="", flush=True)
    return result.stdout


def self_check(binary: Path, fixtures: Path, trace: Path) -> None:
    original = trace.read_text().splitlines()
    for kind in ("payload", "metadata", "reject"):
        lines = original.copy()
        for index, line in enumerate(lines):
            fields = line.split()
            if kind == "reject" and fields[9] == "0":
                continue
            if kind != "reject" and fields[2] != "1":
                continue
            if kind == "payload":
                fields[14] = "ff" + fields[14][2:]
            elif kind == "metadata":
                fields[12] = "35"
            else:
                fields[9] = str(int(fields[9]) % 11 + 1)
            lines[index] = " ".join(fields)
            break
        else:
            raise RuntimeError("no self-check fixture")
        mutant = fixtures / f"mutated-{kind}.txt"
        mutant.write_text("\n".join(lines) + "\n")
        result = subprocess.run([str(binary), str(mutant), "0"], cwd=ROOT, env=ENV,
                                text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        (fixtures / f"mutated-{kind}.log").write_text(result.stdout)
        expected_failure = {"payload": "payload byte mismatch", "metadata": "output metadata mismatch",
                            "reject": "reject identity/reason mismatch"}[kind]
        if result.returncode != 1 or "FAIL " not in result.stdout or expected_failure not in result.stdout:
            raise RuntimeError(f"driver missed mutated {kind}: {result.stdout}")
    print("PASS driver self-check: 3 intentional payload/metadata/reject mismatches rejected")


def synthesis(output: Path) -> None:
    yosys = shutil.which("yosys")
    if not yosys:
        raise RuntimeError("Yosys required for synthesis checks; use the repository Nix shell")
    netlist = output / "net-synthesis.json"
    script = (f"read_verilog -sv {NET / 'rtl/tunnel_net_rx.sv'}; hierarchy -check -top tunnel_net_rx; "
              "proc; opt; memory_dff; opt_clean; memory_collect; check -assert; stat; "
              f"write_json {netlist}")
    run([yosys, "-Q", "-T", "-p", script], output / "synthesis.log")
    cells = json.loads(netlist.read_text())["modules"]["tunnel_net_rx"]["cells"]
    ram = cells["payload_ram"]["parameters"]
    observed = {key: int(ram[key], 2) for key in ("SIZE", "WIDTH", "RD_PORTS", "WR_PORTS", "RD_CLK_ENABLE", "WR_CLK_ENABLE")}
    if observed != {"SIZE": 5888, "WIDTH": 8, "RD_PORTS": 1, "WR_PORTS": 1, "RD_CLK_ENABLE": 1, "WR_CLK_ENABLE": 1}:
        raise RuntimeError(f"unexpected payload memory inference: {observed}")
    print("PASS synthesis: clocked 5888-byte payload RAM, one read/one write, check -assert")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=NET / ".build")
    parser.add_argument("--fixtures-only", action="store_true")
    parser.add_argument("--standalone-only", action="store_true")
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    fixtures = output / "fixtures"
    fixtures.mkdir(exist_ok=True)
    sources = [Path(__file__).resolve(), STRICT_CPP, NET / "tests/net_rx_tb.cpp",
               NET / "rtl/tunnel_net_rx.sv", ROOT / "spec/vectors/media-header.json",
               ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-net-oracle.rs"]
    if not args.standalone_only:
        sources += [NET / "tests/tunnel_net_media_test.sv", *sorted((ROOT / "fpga/rtl").glob("*.sv"))]
    source_hashes = {str(path.relative_to(ROOT)): hashlib.sha256(path.read_bytes()).hexdigest()
                     for path in sources}
    run(["cargo", "run", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-net-oracle", "--", str(fixtures)], output / "oracle.log")
    manifest = json.loads((fixtures / "manifest.json").read_text())
    if args.fixtures_only:
        return
    verilator = shutil.which("verilator")
    if not verilator:
        raise RuntimeError("Verilator required: use nix develop --command python3 fpga/net/tests/run.py")
    configurations = [(False, 2), (False, 3), (False, 4)]
    if not args.standalone_only:
        configurations += [(True, 4)]
    results = []
    strict_checks = []
    for integration, slots in configurations:
        label = ("integration" if integration else "standalone") + f"-s{slots}"
        top = "tunnel_net_media_test" if integration else "tunnel_net_rx"
        build = output / label
        sources = [NET / "rtl/tunnel_net_rx.sv"]
        if integration:
            sources += [NET / "tests/tunnel_net_media_test.sv", *sorted((ROOT / "fpga/rtl").glob("*.sv"))]
        run([verilator, "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
             "--top-module", top, "--Mdir", str(build), f"-GPACKET_SLOTS={slots}",
             "-j", str(args.jobs), "-CFLAGS", f"-std=c++20 -O2 -Wall -Wextra -Werror -DTEST_SLOTS={slots}" +
             (" -DNET_INTEGRATION=1" if integration else ""), *map(str, sources),
             str(NET / "tests/net_rx_tb.cpp")], output / f"{label}-build.log")
        command = [sys.executable, str(STRICT_CPP), str(NET / "tests/net_rx_tb.cpp"),
                   "--build", str(build), "--define", f"TEST_SLOTS={slots}"]
        if integration:
            command.extend(("--define", "NET_INTEGRATION=1"))
        strict_log = output / f"{label}-strict-cpp.log"
        run(command, strict_log)
        strict_checks.append({"argv": command, "log": str(strict_log), "exit_code": 0,
                              "log_sha256": hashlib.sha256(strict_log.read_bytes()).hexdigest()})
        binary = build / f"V{top}"
        for stalled in (0, 1):
            log = run([str(binary), str(fixtures / "trace.txt"), str(stalled)], output / f"{label}-stalls{stalled}.log")
            counts = {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", log)}
            if "PASS net " not in log or counts.get("cases") != len(manifest["cases"]) or counts.get("scenarios") != len(manifest["cases"]) + 13:
                raise RuntimeError("incomplete RTL comparison")
            if counts.get("integration") != int(integration) or counts.get("slots") != slots:
                raise RuntimeError("incorrect RTL configuration")
            for key, expected in {"fixture_bytes": manifest["payload_bytes"], "fixture_packets": manifest["accepted"],
                                  "fixture_rejects": manifest["rejected"], "fixture_empty": manifest["empty_packets"]}.items():
                if counts.get(key) != expected:
                    raise RuntimeError(f"incomplete {key} comparison")
            results.append({"configuration": label, "stalls": stalled, **counts})
        if not integration and slots == 2:
            self_check(binary, fixtures, fixtures / "trace.txt")
    synthesis(output)
    for source, expected_sha in source_hashes.items():
        if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != expected_sha:
            raise RuntimeError(f"source changed during verification; rerun: {source}")
    (output / "results.json").write_text(json.dumps({"runs": results, "driver_self_checks": 3,
        "sources_sha256": source_hashes, "strict_cpp_checks": strict_checks,
        "synthesis": "Yosys check -assert; clocked 5888-byte payload RAM, one read/one write",
        "compiler": "Verilator -Wall; independent C++20 -O2 -Wall -Wextra -Werror compile without waivers"}, indent=2) + "\n")
    print(f"PASS requested network RTL runs={len(results)}; evidence={output}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
