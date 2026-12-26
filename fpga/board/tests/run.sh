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
common=(--cc --exe --build --assert -Wall -MAKEFLAGS -B --top-module tunnel_media_axi -j 2)
if [[ "$mode" == protocol || "$mode" == all ]]; then
  verilator "${common[@]}" --Mdir "$build_dir/protocol" -CFLAGS '-std=c++20 -Wall -Wextra -Werror -DBOARD_PROTOCOL_STUB=1' \
    "$board_dir/tunnel_media_axi.sv" "$board_dir/tests/protocol_engine.sv" "$board_dir/tests/axi_test.cpp" \
    >"$build_dir/protocol-build.log" 2>&1 || { cat "$build_dir/protocol-build.log"; exit 1; }
  python3 "$strict_cpp" "$board_dir/tests/axi_test.cpp" --build "$build_dir/protocol" --define BOARD_PROTOCOL_STUB=1 \
    >"$build_dir/protocol-strict-cpp.log" 2>&1 || { cat "$build_dir/protocol-strict-cpp.log"; exit 1; }
  cat "$build_dir/protocol-strict-cpp.log"
  "$build_dir/protocol/Vtunnel_media_axi" | tee "$build_dir/protocol-simulation.log"
  grep -q 'PASS total cycles ' "$build_dir/protocol-simulation.log" || { echo 'FAIL incomplete protocol simulation' >&2; exit 1; }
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
  grep -q 'PASS total cycles ' "$build_dir/integration-simulation.log" || { echo 'FAIL incomplete integration simulation' >&2; exit 1; }
fi
printf 'Build logs: %s\n' "$build_dir"
