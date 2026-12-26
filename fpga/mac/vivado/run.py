#!/usr/bin/env python3
"""Place and route the harness (two MACs + PTP clock) on the Qubit 1 CLG400 pins, per part and PHY mode.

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
# DP83867 RGMII delay configurations: (TX mode, final PHY RX delay in ns, required).
# Each run also sweeps PHY RX delays 0..2.5 ns, so "both PHY delays on" is in
# the recommended run's RX sweep. The TX-delay-off build is informational:
# it fails hold against the DP83867 TskewR window (see README).
CONFIGS = {"recommended": ("shifted", "0", True), "no-phy-delay": ("aligned", "0", False)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vivado", type=Path, default=Path("/opt/Xilinx/2025.2/Vivado/bin/vivado"))
    parser.add_argument("--output", type=Path, required=True, help="new directory for reports")
    parser.add_argument("--part", action="append", required=True, help="repeatable, e.g. xc7z020clg400-1")
    parser.add_argument("--config", action="append", choices=sorted(CONFIGS),
                        help="DP83867 delay configuration (repeatable; default: all)")
    args = parser.parse_args()
    output = args.output.resolve()
    if output.exists() and any(output.iterdir()):
        parser.error("output directory must be new or empty")
    output.mkdir(parents=True, exist_ok=True)
    configs = args.config or sorted(CONFIGS)
    library = os.environ.get("TUNNEL_VIVADO_LIBRARY_PATH")
    if not library:
        parser.error("TUNNEL_VIVADO_LIBRARY_PATH is unset; run inside nix develop")
    env = os.environ.copy()
    env["LD_LIBRARY_PATH"] = library
    for variable in ("NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
        env.pop(variable, None)
    sources = sorted((ROOT / "fpga/mac/rtl").glob("*.sv")) + sorted((ROOT / "fpga/clock/rtl").glob("*.sv")) + [
        HERE / "tunnel_mac_timing_top.sv",
        HERE / "implement.tcl", HERE / "qubit1_pins.xdc", HERE / "tunnel_rgmii.tcl"]
    summary = {"format_version": 1, "vivado": str(args.vivado), "lock": LOCK, "max_threads": 4,
               "configs": {name: {"tx_mode": CONFIGS[name][0], "phy_rx_delay_ns": float(CONFIGS[name][1]),
                                  "required": CONFIGS[name][2]}
                           for name in configs},
               "sources_sha256": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest()
                                  for p in sources},
               "scope": "Qubit 1 CLG400 pins: two MACs + tunnel_disciplined_clock (REF_HZ=125 MHz) from 25 MHz; "
                        "no PS, no bitstream, no board.",
               "runs": []}
    status = 0
    for part in args.part:
        for name in configs:
            tx_mode, rx_shift, required = CONFIGS[name]
            run_dir = output / part / name
            run_dir.parent.mkdir(parents=True, exist_ok=True)
            log = output / f"{part}-{name}.log"
            command = ["flock", LOCK, str(args.vivado), "-mode", "batch", "-nojournal", "-log", str(log),
                       "-source", str(HERE / "implement.tcl"), "-tclargs", part, str(run_dir), tx_mode, rx_shift]
            print("+ " + " ".join(command), flush=True)
            result = subprocess.run(command, cwd=output, env=env, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
            entry = {"part": part, "config": name, "required": required, "exit_code": result.returncode,
                     "log": log.name}
            result_json = run_dir / "result.json"
            if result_json.exists():
                entry["result"] = json.loads(result_json.read_text())
            summary["runs"].append(entry)
            slack = entry.get("result", {}).get("slack_ns", {})
            print(f"{part} {name}: exit={result.returncode} wns={slack.get('wns')} whs={slack.get('whs')}", flush=True)
            if required:
                status = status or result.returncode
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(("PASS" if status == 0 else "FAIL") + f" timing harness (required configurations); summary={output / 'summary.json'}")
    return status


if __name__ == "__main__":
    sys.exit(main())
