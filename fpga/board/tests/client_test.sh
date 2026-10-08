#!/usr/bin/env bash
set -euo pipefail
unset LD_LIBRARY_PATH NIX_LDFLAGS NIX_CFLAGS_COMPILE NIX_CFLAGS_LINK
board_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
output_dir="${CLIENT_BUILD_DIR:-$(mktemp -d /tmp/tunnel-uio-client-tests.XXXXXX)}"
mkdir -p "$output_dir"
cc="${CC:-cc}"
flags=(-O2 -std=c11 -Wall -Wextra -Werror -Wconversion -Wshadow -pedantic)
"$cc" "${flags[@]}" "$board_dir/client/tunnel_uio_test.c" -o "$output_dir/tunnel-uio-test"
"$cc" "${flags[@]}" "$board_dir/tests/client_validation.c" -o "$output_dir/client-validation"
if ! "$output_dir/client-validation" >"$output_dir/validation.log" 2>&1; then
  cat "$output_dir/validation.log"; exit 1
fi
sed -n '/^PASS /p' "$output_dir/validation.log"
if "$output_dir/tunnel-uio-test" /dev/mem --uio-name invalid --map-name invalid >"$output_dir/invalid-path.log" 2>&1; then
  echo 'FAIL client accepted /dev/mem' >&2; exit 1
fi
if "$output_dir/tunnel-uio-test" /dev/uio999 --uio-name invalid --map-name invalid --timeout-ms 0 >"$output_dir/invalid-timeout.log" 2>&1; then
  echo 'FAIL client accepted zero timeout' >&2; exit 1
fi
printf 'PASS explicit UIO path and bounded-timeout argument validation; logs: %s\n' "$output_dir"
