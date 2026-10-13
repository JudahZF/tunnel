#!/usr/bin/env python3
"""Compile a project driver without Verilator makefile warning suppressions."""

import argparse
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--define", action="append", default=[])
    parser.add_argument("--include", action="append", type=Path, default=[])
    args = parser.parse_args()
    source = args.source.resolve(strict=True)
    build = args.build.resolve(strict=True)
    if not build.is_dir():
        parser.error("--build must be a generated model directory")
    if any(not re.fullmatch(r"[A-Za-z_]\w*(?:=[^\s]+)?", value) for value in args.define):
        parser.error("--define requires NAME or NAME=VALUE without whitespace")
    compiler = shutil.which("c++")
    verilator = shutil.which("verilator")
    if compiler is None or verilator is None:
        parser.error("c++ and Verilator are required; use the repository Nix shell")
    environment = dict(os.environ)
    for variable in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
        environment.pop(variable, None)
    version = subprocess.run([verilator, "-V"], env=environment, text=True,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=True)
    roots = re.findall(r"^\s*VERILATOR_ROOT\s*=\s*(\S+)", version.stdout, re.MULTILINE)
    include = next((Path(root) / "include" for root in reversed(roots)
                    if (Path(root) / "include/verilated.h").is_file()), None)
    if include is None:
        raise RuntimeError("verilator -V did not identify its installed headers")
    command = [compiler, "-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror", "-c",
               *[f"-D{value}" for value in args.define]]
    for directory in (build, *args.include):
        command.extend(("-I", str(directory.resolve(strict=True))))
    # Vendor headers are dependencies; project sources retain every warning.
    for directory in (include, include / "vltstd"):
        command.extend(("-isystem", str(directory.resolve(strict=True))))
    command.extend((str(source), "-o", str(build / f"strict-{source.stem}.o")))
    print("+ " + shlex.join(command), flush=True)
    result = subprocess.run(command, env=environment)
    if result.returncode == 0:
        print(f"PASS strict C++ driver: {source.name}", flush=True)
    return result.returncode


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"FAIL strict C++ driver: {error}", file=sys.stderr)
        raise SystemExit(1)
