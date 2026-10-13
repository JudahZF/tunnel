#!/usr/bin/env python3
"""Qualify bounded C2/N3 runtime layout changes without touching board inputs."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
TREE = ROOT / "fpga/runtime-layout"
ORACLE = ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-layout-oracle.rs"
STRICT = ROOT / "fpga/tools/strict_cpp.py"
SIM_ENV = os.environ.copy()
SIM_ENV.pop("LD_LIBRARY_PATH", None)
COMPILER_ENV = SIM_ENV.copy()
for variable in ("NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    COMPILER_ENV.pop(variable, None)


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sources() -> list[Path]:
    files = list(TREE.rglob("*"))
    files += [ORACLE, STRICT, ROOT / "Cargo.toml", ROOT / "Cargo.lock",
              ROOT / "fpga/rtl/tunnel_media_engine.sv", ROOT / "fpga/rtl/tunnel_media_tx.sv",
              ROOT / "fpga/rtl/tunnel_media_modulo.sv"]
    for name in ("tunnel-core", "tunnel-types", "tunnel-media", "tunnel-ptp", "tunnel-control",
                 "tunnel-routing", "tunnel-product", "tunnel-conformance"):
        crate = ROOT / "crates" / name
        files.append(crate / "Cargo.toml")
        if name != "tunnel-conformance":
            files += list((crate / "src").rglob("*.rs"))
        elif (crate / "src/lib.rs").exists():
            files += [p for p in (crate / "src").rglob("*.rs") if "bin" not in p.relative_to(crate / "src").parts]
    files += list((ROOT / "crates").glob("*/Cargo.toml"))
    files += list((ROOT / ".cargo").glob("*.toml"))
    files += [ROOT / "spec" / name for name in ("01-wire-format.md", "02-timing.md",
        "03-redundancy.md", "05-authority-and-routing.md", "09-device-profiles.md", "10-conformance.md")]
    files += list((ROOT / "spec/vectors").glob("*.json"))
    return sorted({file for file in files if file.is_file() and "__pycache__" not in file.parts})


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    output = args.output.resolve()
    if output.exists() and (not output.is_dir() or any(output.iterdir())):
        parser.error("--output must be new or empty")
    if output == TREE or TREE in output.parents:
        parser.error("evidence must be outside the owned source tree")
    output.mkdir(parents=True, exist_ok=True)
    (output / "logs").mkdir()
    hashes = {str(path.relative_to(ROOT)): sha(path) for path in sources()}
    result = {"schema_version": 1, "status": "running", "pass": False, "inputs_frozen": False,
              "started_utc": datetime.now(timezone.utc).isoformat(), "physical_hardware_tested": False,
              "board_integrated": False, "scope": "one flow; two C2/N3/96k layouts L16->L8; channel permutations; injected time",
              "source_guard_probes": [],
              "source_sha256": hashes, "commands": [], "runs": {}, "mutants": [],
              "no_actions": ["no existing source edits", "no board access", "no network or device actions", "no commit/push"]}

    def save() -> None:
        (output / "results.json").write_text(json.dumps(result, indent=2) + "\n")

    def verify_inputs(expected: dict[str, str], current: dict[str, str]) -> None:
        if current != expected:
            changed = sorted(name for name in current.keys() | expected.keys() if current.get(name) != expected.get(name))
            raise RuntimeError(f"qualification source/spec/vector mutation: {changed}")

    def guard() -> None:
        current = {str(path.relative_to(ROOT)): sha(path) for path in sources()}
        verify_inputs(hashes, current)

    def command(name: str, argv: list[str], env: dict | None = None, expected: int = 0) -> str:
        guard()
        print("+ " + " ".join(argv), flush=True)
        completed = subprocess.run(argv, cwd=ROOT, env=env, text=True,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        log = output / "logs" / f"{name}.log"
        log.write_text(completed.stdout)
        result["commands"].append({"name": name, "argv": argv, "exit_code": completed.returncode,
                                    "log": str(log), "log_sha256": sha(log)})
        save()
        guard()
        if completed.returncode != expected:
            print(completed.stdout[-12000:], flush=True)
            raise RuntimeError(f"{name}: expected exit {expected}, got {completed.returncode}; {log}")
        return completed.stdout

    def build(name: str, rtl: list[Path]) -> Path:
        obj = output / name / "obj"
        obj.parent.mkdir(parents=True, exist_ok=True)
        command(f"{name}-verilator", ["verilator", "--cc", "--exe", "--build", "--assert", "-Wall",
            "--trace", "--trace-depth", "3", "--top-module", "tunnel_runtime_layout", "--Mdir", str(obj),
            "-j", str(args.jobs), "-CFLAGS", "-std=c++20 -O2 -Wall -Wextra -Werror",
            *map(str, rtl), str(TREE / "tests/layout_tb.cpp")], COMPILER_ENV)
        command(f"{name}-strict-cpp", [sys.executable, str(STRICT), str(TREE / "tests/layout_tb.cpp"),
            "--build", str(obj), "--define", "VM_TRACE=1"], COMPILER_ENV)
        return obj / "Vtunnel_runtime_layout"

    save()
    try:
        for tool in ("cargo", "rustc", "verilator", "c++"):
            command(f"version-{tool.replace('+', 'p')}", [tool, "--version"])
        command("rustfmt", ["rustfmt", "--edition", "2024", "--check", str(ORACLE)])
        command("oracle-clippy", ["cargo", "clippy", "--locked", "-p", "tunnel-conformance", "--bin",
                "tunnel-fpga-layout-oracle", "--", "-D", "warnings"])
        command("oracle-build", ["cargo", "build", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-layout-oracle"])
        metadata = json.loads(command("cargo-metadata", ["cargo", "metadata", "--format-version=1", "--no-deps"]))
        oracle = Path(metadata["target_directory"]) / "debug/tunnel-fpga-layout-oracle"
        fixtures = output / "fixtures"
        command("oracle", [str(oracle), str(fixtures)], SIM_ENV)
        manifest = json.loads((fixtures / "manifest.json").read_text())
        result["oracle"] = manifest
        result["oracle_binary_sha256"] = sha(oracle)
        result["fixture_sha256"] = {path.name: sha(path) for path in fixtures.iterdir()}
        rtl = [TREE / "rtl/tunnel_runtime_layout.sv", TREE / "rtl/tunnel_layout_rx_segment.sv",
               ROOT / "fpga/rtl/tunnel_media_modulo.sv", ROOT / "fpga/rtl/tunnel_media_tx.sv"]
        binary = build("baseline", rtl)
        expected = manifest["counts"]
        for mode, stall in (("continuous", "0"), ("stalled", "1")):
            wave = output / f"{mode}.vcd"
            log = command(mode, [str(binary), str(fixtures / "trace.txt"), stall, str(wave)], SIM_ENV)
            counts = {name: int(value) for name, value in re.findall(r"(\w+)=(\d+)", log)}
            required = {key: expected[key] for key in ("scenarios", "rx_packets", "capture_frames", "held_frames",
                "source_frames", "status_snapshots", "old_segment_snapshots", "clock_steps", "tx_packets", "tx_bytes")}
            required.update(configs=expected["configs"] + expected["refused_configs"],
                rx_bytes=expected["rx_bytes"] + expected.get("rx_prefix_bytes", 0),
                source_samples=2 * expected["source_frames"] + expected.get("partial_source_samples", 0),
                capture_samples=2 * expected["capture_frames"])
            if not log.startswith("PASS bounded runtime layouts") or any(counts.get(k) != v for k, v in required.items()):
                raise RuntimeError(f"incomplete {mode} coverage; expected={required}, actual={counts}")
            if not 1 <= counts["wave_cycles"] <= 16000 or counts["held_checks"] == 0 or wave.stat().st_size < 1000:
                raise RuntimeError(f"missing bounded waveform/backpressure checks for {mode}")
            wave_text = wave.read_text()
            stamps = [int(value) for value in re.findall(r"^#(\d+)$", wave_text, re.MULTILINE)]
            if (not re.search(r"\$timescale\s+1ps\s+\$end", wave_text)
                    or len(stamps) != 2 * counts["wave_cycles"]
                    or any(b - a != 10000 for a, b in zip(stamps, stamps[1:]))):
                raise RuntimeError(f"incorrect 50 MHz waveform timestamps for {mode}")
            result["runs"][mode] = {"counts": counts, "wave": str(wave), "wave_sha256": sha(wave),
                "wave_axis": {"time_unit_ps": 1, "half_cycle_ps": 10000, "fabric_hz": 50000000,
                    "first_timestamp_ps": stamps[0], "last_timestamp_ps": stamps[-1],
                    "timestamps": len(stamps), "scope": "functional fabric tick; separate injected PTP timeline"},
                "binary_sha256": sha(binary)}
            print(log, end="", flush=True)

        lines = (fixtures / "trace.txt").read_text().splitlines()
        for name, prefix, index, reason in (("sample", "PRESENT", 2, "capture expected sample"),
                ("counter", "STATUS", 1, "counter mismatch"), ("byte", "DATAGRAM", 1, "TX expected datagram")):
            mutated = lines.copy()
            for i, line in enumerate(mutated):
                fields = line.split()
                if fields[0] == prefix:
                    fields[index] = ("01" + fields[index][2:]) if name == "byte" else str(int(fields[index]) + 1)
                    mutated[i] = " ".join(fields)
                    break
            path = output / f"mutant-fixture-{name}.txt"
            path.write_text("\n".join(mutated) + "\n")
            log = command(f"mutant-fixture-{name}", [str(binary), str(path), "0", str(output / f"mutant-fixture-{name}.vcd")], SIM_ENV, 1)
            if "FAIL " not in log or reason not in log:
                raise RuntimeError(f"{name} fixture mutant did not fail its intended check")
            result["mutants"].append({"name": f"fixture-{name}", "rejected": True, "sha256": sha(path), "reason": reason})

        mutations = [
            ("route-by-arrival", rtl[0], "wire route_bank = next_set && packet_timestamp >= next_activation;",
             "wire route_bank = next_set && packet_timestamp >= next_activation && ({2'b0, packet_arrival} * 82'd3 >= {18'd0, next_activation} * 82'd31250);", "counter mismatch"),
            ("old-phantom-slot", rtl[1], "(!segment_end_valid || loss_cursor < segment_end)",
             "(!segment_end_valid || loss_cursor < segment_end + 64'd3)", "old segment phantom loss"),
            ("capture-map", rtl[0], "capture_swap <= request_bank ? next_swap : old_swap;",
             "capture_swap <= request_bank ? old_swap : old_swap;", "capture expected sample"),
            ("source-map", rtl[0], "source_data[source_position ^ source_swap]",
             "source_data[source_position ^ (source_swap && !next_set)]", "TX expected datagram"),
            ("invalid-time-retirement", rtl[0], "!clock_step && time_valid && next_set && old_counted",
             "!clock_step && next_set && old_counted", "old map retirement"),
            ("tx-map-before-packet-boundary", rtl[0], "source_time >= tx_next_activation ? next_swap : old_swap",
             "source_time >= next_activation ? next_swap : old_swap", "TX expected datagram"),
            ("tx-generation-after-packet-boundary", rtl[0], ".next_generation(next_generation), .next_activation(tx_next_activation)",
             ".next_generation(next_generation), .next_activation(tx_next_activation + 64'd3)", "TX expected datagram"),
            ("tx-forget-completed-cursor", rtl[0], "commit_tx_activation = tx_cursor_valid && tx_cursor > cfg_activate",
             "commit_tx_activation = tx_cursor_valid && tx_frames != 0 && tx_cursor > cfg_activate", "TX expected datagram"),
        ]
        for name, target, before, after, reason in mutations:
            directory = output / f"mutant-rtl-{name}" / "source"
            directory.mkdir(parents=True)
            text = target.read_text()
            if text.count(before) != 1:
                raise RuntimeError(f"{name} source mutation anchor drift")
            copy = directory / target.name
            copy.write_text(text.replace(before, after))
            model = build(f"mutant-rtl-{name}", [copy if p == target else p for p in rtl])
            log = command(f"mutant-rtl-{name}-simulation", [str(model), str(fixtures / "trace.txt"), "1",
                        str(output / f"mutant-rtl-{name}.vcd")], SIM_ENV, 1)
            if "FAIL " not in log or reason not in log:
                raise RuntimeError(f"{name} RTL mutant did not fail its intended check: {log}")
            result["mutants"].append({"name": f"rtl-{name}", "rejected": True, "sha256": sha(copy), "reason": reason})
        for index, source in enumerate((rtl[0], rtl[3], ORACLE, ROOT / "crates/tunnel-media/src/tx.rs")):
            probe = output / f"guard-probe-{index}-{source.name}"
            probe.write_bytes(source.read_bytes())
            expected_probe = {str(probe): sha(probe)}
            probe.write_bytes(probe.read_bytes() + b"\n// intentional copied-input mutation\n")
            try:
                verify_inputs(expected_probe, {str(probe): sha(probe)})
            except RuntimeError:
                result["source_guard_probes"].append({"source": str(source.relative_to(ROOT)),
                    "copied_input": str(probe), "rejected": True, "mutant_sha256": sha(probe)})
            else:
                raise RuntimeError("copied-input guard failed to refuse mutation")
        guard()
        result.update(status="passed", **{"pass": True}, inputs_frozen=True,
                      finished_utc=datetime.now(timezone.utc).isoformat())
        save()
        print(f"PASS frozen runtime-layout qualification: {output / 'results.json'}", flush=True)
        return 0
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        result.update(status="failed", error=str(error), finished_utc=datetime.now(timezone.utc).isoformat())
        save()
        print(f"FAIL runtime-layout qualification: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
