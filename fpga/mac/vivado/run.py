#!/usr/bin/env python3
"""Place and route the RGMII MAC + PTP clock timing harness on each part.

Every Vivado call takes /tmp/quanta-vivado.lock (shared with other agents)
and implement.tcl sets general.maxThreads 4. Run inside `nix develop`, which
provides TUNNEL_VIVADO_LIBRARY_PATH. No bitstream; no hardware access.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
LOCK = "/tmp/quanta-vivado.lock"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vivado", type=Path, default=Path("/opt/Xilinx/2025.2/Vivado/bin/vivado"))
    parser.add_argument("--output", type=Path, required=True, help="new directory for reports")
    parser.add_argument("--part", action="append", required=True, help="repeatable, e.g. xc7z020clg400-1")
    parser.add_argument("--rxc-taps", type=int, default=6)
    parser.add_argument("--rxd-taps", type=int, default=0)
    args = parser.parse_args()
    output = args.output.resolve()
    if output.exists() and any(output.iterdir()):
        parser.error("output directory must be new or empty")
    output.mkdir(parents=True, exist_ok=True)
    library = os.environ.get("TUNNEL_VIVADO_LIBRARY_PATH")
    if not library:
        parser.error("TUNNEL_VIVADO_LIBRARY_PATH is unset; run inside nix develop")
    env = os.environ.copy()
    env["LD_LIBRARY_PATH"] = library
    for variable in ("NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
        env.pop(variable, None)
    sources = sorted((ROOT / "fpga/mac/rtl").glob("*.sv")) + sorted((ROOT / "fpga/clock/rtl").glob("*.sv")) + [
        HERE / "tunnel_mac_timing_top.sv",
        HERE / "implement.tcl", HERE / "timing_pins.xdc", HERE / "tunnel_rgmii.xdc"]
    summary = {"format_version": 1, "vivado": str(args.vivado), "lock": LOCK, "max_threads": 4,
               "rxc_delay_taps": args.rxc_taps, "rxd_delay_taps": args.rxd_taps,
               "sources_sha256": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest()
                                  for p in sources},
               "scope": "MAC + tunnel_disciplined_clock (REF_HZ=125 MHz) harness with real RGMII pins; "
                        "no PS, no bitstream, no board.",
               "parts": {}}
    status = 0
    for part in args.part:
        run_dir = output / part
        log = output / f"{part}.log"
        command = ["flock", LOCK, str(args.vivado), "-mode", "batch", "-nojournal", "-log", str(log),
                   "-source", str(HERE / "implement.tcl"), "-tclargs", part, str(run_dir),
                   str(args.rxc_taps), str(args.rxd_taps)]
        print("+ " + " ".join(command), flush=True)
        result = subprocess.run(command, cwd=output, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
        entry = {"exit_code": result.returncode, "log": str(log)}
        result_json = run_dir / "result.json"
        if result_json.exists():
            entry["result"] = json.loads(result_json.read_text())
        summary["parts"][part] = entry
        slack = entry.get("result", {}).get("slack_ns", {})
        print(f"{part}: exit={result.returncode} wns={slack.get('wns')} whs={slack.get('whs')}", flush=True)
        status = status or result.returncode
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(("PASS" if status == 0 else "FAIL") + f" timing harness; summary={output / 'summary.json'}")
    return status


if __name__ == "__main__":
    sys.exit(main())
