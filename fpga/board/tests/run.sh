#!/usr/bin/env bash
set -euo pipefail
# Standalone simulator builds must not inherit T3's extracted application SDK.
unset LD_LIBRARY_PATH NIX_LDFLAGS NIX_CFLAGS_COMPILE NIX_CFLAGS_LINK
board_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
root_dir="$(cd -- "$board_dir/../.." && pwd)"
strict_cpp="$root_dir/fpga/tools/strict_cpp.py"
mode="${1:-all}"
case "$mode" in protocol|integration|all) ;; *) echo 'usage: run.sh [protocol|integration|all]' >&2; exit 2 ;; esac
command -v verilator >/dev/null
build_dir="${BOARD_BUILD_DIR:-$(mktemp -d /tmp/tunnel-board-tests.XXXXXX)}"
mkdir -p "$build_dir"
build_dir="$(cd -- "$build_dir" && pwd)"
python3 - "$root_dir" "$build_dir" "$mode" <<'PY'
import hashlib
import json
from pathlib import Path
import sys

root, output, mode = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
sources = [root / "fpga/board/tests/run.sh", root / "fpga/tools/strict_cpp.py",
           root / "fpga/board/tests/axi_test.cpp", root / "fpga/board/tunnel_media_axi.sv"]
if mode in ("protocol", "all"):
    sources.append(root / "fpga/board/tests/protocol_engine.sv")
if mode in ("integration", "all"):
    sources.extend(sorted((root / "fpga/rtl").glob("*.sv")))
hashes = {str(source.relative_to(root)): hashlib.sha256(source.read_bytes()).hexdigest()
          for source in sources}
(output / "sources_sha256.json").write_text(json.dumps(hashes, indent=2) + "\n")
PY
common=(--cc --exe --build --assert -Wall -MAKEFLAGS -B --top-module tunnel_media_axi -j 2)
if [[ "$mode" == protocol || "$mode" == all ]]; then
  verilator "${common[@]}" --Mdir "$build_dir/protocol" -CFLAGS '-std=c++20 -Wall -Wextra -Werror -DBOARD_PROTOCOL_STUB=1' \
    "$board_dir/tunnel_media_axi.sv" "$board_dir/tests/protocol_engine.sv" "$board_dir/tests/axi_test.cpp" \
    >"$build_dir/protocol-build.log" 2>&1 || { cat "$build_dir/protocol-build.log"; exit 1; }
  python3 "$strict_cpp" "$board_dir/tests/axi_test.cpp" --build "$build_dir/protocol" --define BOARD_PROTOCOL_STUB=1 \
    >"$build_dir/protocol-strict-cpp.log" 2>&1 || { cat "$build_dir/protocol-strict-cpp.log"; exit 1; }
  cat "$build_dir/protocol-strict-cpp.log"
  "$build_dir/protocol/Vtunnel_media_axi" | tee "$build_dir/protocol-simulation.log"
fi
if [[ "$mode" == integration || "$mode" == all ]]; then
  if [[ ! -f "$board_dir/../rtl/tunnel_media_engine.sv" ]]; then
    echo 'ERROR: real core fpga/rtl/tunnel_media_engine.sv is absent; integration NOT tested' >&2
    exit 1
  fi
  mapfile -t rtl < <(rg --files "$board_dir/../rtl" | rg '\.sv$' | sort)
  verilator "${common[@]}" --Mdir "$build_dir/integration" -CFLAGS '-std=c++20 -Wall -Wextra -Werror' \
    "$board_dir/tunnel_media_axi.sv" "${rtl[@]}" "$board_dir/tests/axi_test.cpp" \
    >"$build_dir/integration-build.log" 2>&1 || { cat "$build_dir/integration-build.log"; exit 1; }
  python3 "$strict_cpp" "$board_dir/tests/axi_test.cpp" --build "$build_dir/integration" \
    >"$build_dir/integration-strict-cpp.log" 2>&1 || { cat "$build_dir/integration-strict-cpp.log"; exit 1; }
  cat "$build_dir/integration-strict-cpp.log"
  "$build_dir/integration/Vtunnel_media_axi" | tee "$build_dir/integration-simulation.log"
fi
python3 - "$root_dir" "$build_dir" "$mode" <<'PY'
import hashlib
import json
from pathlib import Path
import sys

root, output, mode = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
hashes = json.loads((output / "sources_sha256.json").read_text())
for source, expected in hashes.items():
    if hashlib.sha256((root / source).read_bytes()).hexdigest() != expected:
        raise RuntimeError(f"source changed during verification; rerun: {source}")
checks = []
logs = {}
for label in (("protocol", "integration") if mode == "all" else (mode,)):
    command = ["python3", str(root / "fpga/tools/strict_cpp.py"),
               str(root / "fpga/board/tests/axi_test.cpp"), "--build", str(output / label)]
    if label == "protocol":
        command.extend(("--define", "BOARD_PROTOCOL_STUB=1"))
    strict_log = output / f"{label}-strict-cpp.log"
    checks.append({"argv": command, "log": str(strict_log), "exit_code": 0,
                   "log_sha256": hashlib.sha256(strict_log.read_bytes()).hexdigest()})
    simulation_log = output / f"{label}-simulation.log"
    if "PASS total cycles " not in simulation_log.read_text():
        raise RuntimeError(f"incomplete simulation: {simulation_log}")
    logs[label] = {"path": str(simulation_log),
                   "sha256": hashlib.sha256(simulation_log.read_bytes()).hexdigest()}
(output / "results.json").write_text(json.dumps({"result": "pass", "mode": mode,
    "sources_sha256": hashes, "strict_cpp_checks": checks, "simulation_logs": logs}, indent=2) + "\n")
PY
printf 'Build logs: %s\n' "$build_dir"
