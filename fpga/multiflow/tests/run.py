#!/usr/bin/env python3
"""Freeze and qualify the fixed four-flow N12 accepted-UDP fabric."""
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
HERE = ROOT / "fpga/multiflow"
ORACLE = ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-multiflow-oracle.rs"
RTL = [ROOT / "fpga/rtl/tunnel_media_engine.sv", ROOT / "fpga/rtl/tunnel_media_modulo.sv", ROOT / "fpga/rtl/tunnel_media_tx.sv"]
TOP = HERE / "rtl/tunnel_multiflow.sv"
DRIVER = HERE / "tests/multiflow_tb.cpp"
WAIVER = HERE / "tests/immutable-core.vlt"
STRICT = ROOT / "fpga/tools/strict_cpp.py"
ENV = dict(os.environ)
for key in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(key, None)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def require_hash(path, expected):
    if sha(path) != expected:
        raise RuntimeError(f"input mutated after freeze: {path}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    output = args.output.resolve()
    if output.exists() and any(output.iterdir()):
        parser.error("--output must be NEW_EMPTY")
    output.mkdir(parents=True, exist_ok=True)
    logs = output / "logs"
    logs.mkdir()
    sources = [Path(__file__).resolve(), HERE / "README.md", TOP, DRIVER, WAIVER, ORACLE, STRICT, *RTL, ROOT / "Cargo.toml", ROOT / "Cargo.lock", *sorted((ROOT / "crates").glob("*/Cargo.toml")), ROOT / "flake.nix", ROOT / "flake.lock", *sorted(p for p in (ROOT / "crates").rglob("*.rs") if "src" in p.relative_to(ROOT / "crates").parts and "bin" not in p.relative_to(ROOT / "crates").parts), *sorted((ROOT / "spec").rglob("*.md")), *sorted((ROOT / "spec/vectors").glob("*.json"))]
    frozen = {str(p.relative_to(ROOT)): sha(p) for p in sources}
    results = {"format_version": 1, "invocation": [sys.executable, *sys.argv], "cwd": str(ROOT), "sanitized_child_environment_keys": ["LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"], "status": "running", "pass": False, "inputs_frozen": False, "sources_sha256": frozen, "commands": [], "runs": {}, "mutants": [], "tools": {}, "limits": ["Fixed CHANNELS=40/40/40/8 N12 L144 96k host profile; no runtime layouts", "Accepted UDP payload fabric; upstream must retain stalled packets and hold metadata", "Finite 64-burst (8 ms) 50 MHz simulation, not sustained physical wire-rate", "No MAC/PHY, DMA, board fit, or physical hardware proof"], "rtl_warning_exception": {"rule": "VARHIDDEN", "file": "fpga/rtl/tunnel_media_tx.sv", "line": 43, "reason": "Immutable module-local media_scaled function name shadows parent only with repeated media core instances", "source_sha256": sha(RTL[2]), "scope": "Only exact immutable TX declaration line; all new-source warnings fatal"}}
    def save():
        (output / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    def guard():
        for p in sources:
            require_hash(p, frozen[str(p.relative_to(ROOT))])
    def command(argv, name, expect=0):
        guard()
        print("+ " + " ".join(map(str, argv)), flush=True)
        completed = subprocess.run(list(map(str, argv)), cwd=ROOT, env=ENV, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        path = logs / (name + ".log")
        path.write_text(completed.stdout)
        results["commands"].append({"argv": list(map(str, argv)), "log": str(path), "log_sha256": sha(path), "exit_code": completed.returncode})
        save()
        print(completed.stdout[-10000:], end="", flush=True)
        if completed.returncode != expect:
            raise RuntimeError(f"{name}: expected exit {expect}, actual {completed.returncode}")
        return completed.stdout
    save()
    (output / "frozen-inputs.json").write_text(json.dumps({"sources_sha256": frozen}, indent=2) + "\n")
    try:
        for tool, argv in (("verilator", ["verilator", "--version"]), ("cxx", ["c++", "--version"]), ("rust", ["rustc", "--version"]), ("cargo", ["cargo", "--version"]), ("python", [sys.executable, "--version"])):
            results["tools"][tool] = {"path": shutil.which(argv[0]), "version": command(argv, tool + "-version").strip()}
            tool_path = shutil.which(argv[0])
            if tool_path:
                results["tools"][tool]["sha256"] = sha(Path(tool_path).resolve())
        # Preserve the raw, otherwise fatal repeated-core warning.
        plain = ["verilator", "--cc", "-Wall", "--top-module", "tunnel_multiflow", "--Mdir", output / "raw-warning", *RTL, TOP]
        diagnostic = command(plain, "raw-varhidden", 1)
        if diagnostic.count("%Warning-") != 1 or "%Warning-VARHIDDEN" not in diagnostic or "media_scaled" not in diagnostic:
            raise RuntimeError("unexpected unwaived RTL diagnostics")
        for channels in (40, 8):
            command(["verilator", "--cc", "-Wall", "--top-module", "tunnel_media_engine", f"-GCHANNELS={channels}", "-GPACKET_SAMPLES=12", "-GLATENCY_SAMPLES=144", "-GRING_SLOTS=32", "--Mdir", output / f"standalone-c{channels}", *RTL], f"standalone-c{channels}")
        mutant_dir = output / "warning-mutant"
        mutant_dir.mkdir()
        warning_mutant = mutant_dir / "tunnel_multiflow.sv"
        warning_mutant.write_text(TOP.read_text().replace("    localparam [1:0] HEADER", "    wire warning_probe;\n    localparam [1:0] HEADER", 1))
        rejected = command(["verilator", "--cc", "-Wall", "--top-module", "tunnel_multiflow", "--Mdir", mutant_dir / "obj", WAIVER, *RTL, warning_mutant], "new-warning-mutant", 1)
        if "warning_probe" not in rejected:
            raise RuntimeError("immutable waiver hid new warning")
        results["mutants"].append({"type": "new RTL warning", "rejected": True})
        command(["cargo", "build", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-multiflow-oracle"], "oracle-build")
        command(["cargo", "clippy", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-multiflow-oracle", "--", "-D", "warnings"], "oracle-clippy")
        metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT, env=ENV, text=True))
        oracle = Path(metadata["target_directory"]) / "debug/tunnel-fpga-multiflow-oracle"
        command([oracle, output / "fixtures"], "oracle")
        results["oracle_sha256"] = sha(oracle)
        manifest_path = output / "fixtures/manifest.json"
        results["manifest"] = json.loads(manifest_path.read_text())
        results["manifest_sha256"] = sha(manifest_path)
        build = output / "obj"
        command(["verilator", "--cc", "--exe", "--build", "--assert", "-Wall", "--trace", "--trace-depth", "2", "-MAKEFLAGS", "-B", "--top-module", "tunnel_multiflow", "--Mdir", build, "-j", str(args.jobs), "-CFLAGS", "-std=c++20 -O2 -Wall -Wextra -Werror", WAIVER, *RTL, TOP, DRIVER], "build")
        command([sys.executable, STRICT, DRIVER, "--build", build, "--define", "VM_TRACE=1"], "strict-cpp")
        binary = build / "Vtunnel_multiflow"
        results["driver_sha256"] = sha(binary)
        for case in results["manifest"]["cases"]:
            name = case["name"]
            trace = output / "fixtures" / name / "trace.txt"
            case["trace_sha256"] = sha(trace)
            results["runs"][name] = {}
            for mode, stalls in (("continuous", 0), ("stalled", 1)):
                wave = output / f"{name}-{mode}.vcd"
                log = command([binary, trace, str(stalls), wave], name + "-" + mode)
                counts = {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", log.split("PASS MULTIFLOW")[-1])}
                if "PASS MULTIFLOW" not in log:
                    raise RuntimeError("incomplete driver report")
                for key in ("rx_packets", "rx_bytes", "source_samples", "capture_samples", "tx_packets", "tx_bytes"):
                    if counts.get(key) != case[key]:
                        raise RuntimeError(f"{name} {mode} incomplete {key}")
                results["runs"][name][mode] = {"counts": counts, "wave": str(wave), "wave_sha256": sha(wave), "wave_bytes": wave.stat().st_size, "wave_max_cycles": 12000}
        trace = output / "fixtures/paced-burst/trace.txt"
        lines = trace.read_text().splitlines()
        for token, reason in (("SAMPLE", "capture expected"), ("TX", "TX expected"), ("STATUS", "counter mismatch"), ("RX", "router")):
            mutant = lines.copy()
            index = next(i for i, line in enumerate(mutant) if line.startswith(token + " "))
            fields = mutant[index].split()
            if token == "TX":
                fields[2] = "01" + fields[2][2:]
            elif token == "RX":
                fields[7] = fields[7][:14] + "63" + fields[7][16:]
            else:
                position = 2 if token == "STATUS" else 1
                fields[position] = str(int(fields[position]) + 1)
            mutant[index] = " ".join(fields)
            mutant_path = output / f"mutated-{token.lower()}.txt"
            mutant_path.write_text("\n".join(mutant) + "\n")
            log = command([binary, mutant_path, "0", output / f"mutated-{token.lower()}.vcd"], "mutated-" + token.lower(), 1)
            if "FAIL " not in log or (reason not in log and token != "RX"):
                raise RuntimeError(f"mutant failed for unexpected reason: {token}")
            results["mutants"].append({"type": token, "rejected": True, "reason": log.strip()})
        source_mutant = output / "source-mutant.sv"
        source_mutant.write_bytes(TOP.read_bytes() + b"\n// mutation guard probe\n")
        try:
            require_hash(source_mutant, sha(TOP))
        except RuntimeError:
            results["mutants"].append({"type": "source hash guard", "rejected": True})
        else:
            raise RuntimeError("source hash guard accepted mutation")
        guard()
        results.update(status="passed", **{"pass": True, "inputs_frozen": True})
        save()
    except Exception as error:
        results.update(status="failed", error=str(error))
        save()
        raise
    print(f"PASS fixed four-flow host N12 burst qualification: {output / 'results.json'}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
