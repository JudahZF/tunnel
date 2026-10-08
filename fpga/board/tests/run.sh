#!/usr/bin/env bash
set -euo pipefail
# Standalone simulator builds must not inherit T3's extracted application SDK.
unset LD_LIBRARY_PATH NIX_LDFLAGS NIX_CFLAGS_COMPILE NIX_CFLAGS_LINK
board_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
mode="${1:-all}"
case "$mode" in protocol|integration|all) ;; *) echo 'usage: run.sh [protocol|integration|all]' >&2; exit 2 ;; esac
command -v verilator >/dev/null
build_dir="${BOARD_BUILD_DIR:-$(mktemp -d /tmp/tunnel-board-tests.XXXXXX)}"
mkdir -p "$build_dir"
common=(--cc --exe --build --assert -Wall --top-module tunnel_media_axi -j 2)
if [[ "$mode" == protocol || "$mode" == all ]]; then
  verilator "${common[@]}" --Mdir "$build_dir/protocol" -CFLAGS '-std=c++20 -DBOARD_PROTOCOL_STUB' \
    "$board_dir/tunnel_media_axi.sv" "$board_dir/tests/protocol_engine.sv" "$board_dir/tests/axi_test.cpp" \
    >"$build_dir/protocol-build.log" 2>&1 || { cat "$build_dir/protocol-build.log"; exit 1; }
  "$build_dir/protocol/Vtunnel_media_axi"
fi
if [[ "$mode" == integration || "$mode" == all ]]; then
  if [[ ! -f "$board_dir/../rtl/tunnel_media_engine.sv" ]]; then
    echo 'ERROR: real core fpga/rtl/tunnel_media_engine.sv is absent; integration NOT tested' >&2
    exit 1
  fi
  mapfile -t rtl < <(rg --files "$board_dir/../rtl" | rg '\.sv$' | sort)
  verilator "${common[@]}" --Mdir "$build_dir/integration" -CFLAGS '-std=c++20' \
    "$board_dir/tunnel_media_axi.sv" "${rtl[@]}" "$board_dir/tests/axi_test.cpp" \
    >"$build_dir/integration-build.log" 2>&1 || { cat "$build_dir/integration-build.log"; exit 1; }
  "$build_dir/integration/Vtunnel_media_axi"
fi
printf 'Build logs: %s\n' "$build_dir"
