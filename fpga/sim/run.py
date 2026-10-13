#!/usr/bin/env python3
"""Compare full committed media vectors and exact time conversions with real RTL."""

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
STRICT_CPP = ROOT / "fpga/tools/strict_cpp.py"
SIM_ENV = os.environ.copy()
# Child-only cleanup: use the simulator's compiled Nix runtime search paths.
SIM_ENV.pop("LD_LIBRARY_PATH", None)
COMPILER_ENV = SIM_ENV.copy()
# T3's host search paths must not override Nix libc headers/libraries.
for variable in ("NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    COMPILER_ENV.pop(variable, None)


@dataclass(frozen=True)
class Profile:
    name: str
    channels: int
    packet_samples: int = 3
    latency_samples: int = 16
    rate_hz: int = 96000
    internal_delay_ns: int = 0
    host: bool = False
    ring_slots: int = 16


PROFILES = [Profile("c2", 2), Profile("c128", 128)]
for samples, channels in ((3, 1), (3, 3), (3, 161), (6, 1), (6, 3), (6, 4),
                          (6, 80), (12, 1), (12, 6), (12, 40), (24, 1), (24, 20)):
    PROFILES.append(Profile(f"n{samples}-c{channels}", channels, samples, max(16, 2 * samples)))
PROFILES.extend((Profile("host-48k", 4, 12, 72, 48000, 0, True),
                 Profile("d5000", 2, internal_delay_ns=5000),
                 Profile("d500000", 2, internal_delay_ns=500000),
                 Profile("host-cycle-48k", 4, 12, 73, 48000, 20834, True)))
SETS = {"media-header": 22, "payload-packing": 25, "media-time": 36, "ab-merge": 12}


def run(command: list[str], env: dict[str, str] | None = None) -> None:
    print("+ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=ROOT, check=True, env=env)


def strict_driver(source: Path, build: Path, defines: list[str], log: Path) -> dict:
    command = [sys.executable, str(STRICT_CPP), str(source), "--build", str(build),
               *[argument for define in defines for argument in ("--define", define)]]
    print("+ " + " ".join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=COMPILER_ENV, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log.write_text(result.stdout)
    print(result.stdout, end="", flush=True)
    if result.returncode:
        raise RuntimeError(f"strict driver compile failed (exit {result.returncode}); log: {log}")
    return {"argv": command, "log": str(log), "exit_code": result.returncode,
            "log_sha256": hashlib.sha256(log.read_bytes()).hexdigest()}


def observed_counts(log: str) -> dict[str, int]:
    return {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", log)}


def verify_counts(log: str, manifest: dict) -> dict[str, int]:
    """A PASS must cover the full trace, including metadata and flushes."""
    observed = observed_counts(log)
    expected = manifest["compared"]
    comparisons = {
        "scenarios": len(manifest["scenarios"]),
        "configs": expected["configs"] + expected.get("rejected_configs", 0),
        "rx_packets": expected["rx_packets"],
        "rx_bytes": expected["rx_bytes"] + expected.get("rx_prefix_bytes", 0),
        "rx_empty_packets": expected.get("rx_empty_packets", 0),
        "clock_steps": expected.get("clock_steps", 0),
        "paced_source_frames": expected.get("paced_source_frames", 0),
        "capture_samples": expected["capture_samples"] - observed.get("step_discarded_capture_samples", 0),
        "source_samples": expected["source_samples"],
        "status_snapshots": expected["status_snapshots"],
        "tx_bytes": expected["tx_bytes"] - observed.get("reset_discarded_tx_bytes", 0)
                    - observed.get("step_discarded_tx_bytes", 0),
        "tx_packets": expected["tx_packets"] - observed.get("reset_discarded_tx_packets", 0)
                      - observed.get("step_discarded_tx_packets", 0),
    }
    if "PASS C" not in log:
        raise RuntimeError("driver exited zero without its complete PASS report")
    for key, value in comparisons.items():
        if observed.get(key) != value:
            raise RuntimeError(f"incomplete comparison: {key} expected={value} actual={observed.get(key)}")
    return observed


def check_driver(binary: Path, fixtures: Path) -> None:
    """Sample, byte and counter mutations must each fail the comparison."""
    trace = (fixtures / "trace.txt").read_text().splitlines()
    cases = (("SAMPLE", "capture expected"), ("DATAGRAM", "TX expected"),
             ("STATUS", "counter mismatch"))
    for command, reason in cases:
        mutant = trace.copy()
        for index, line in enumerate(mutant):
            fields = line.split()
            if fields and fields[0] == command:
                if command == "DATAGRAM":
                    fields[1] = ("01" if fields[1][:2] != "01" else "02") + fields[1][2:]
                else:
                    fields[1] = str(int(fields[1]) + 1)
                mutant[index] = " ".join(fields)
                break
        else:
            raise RuntimeError(f"no {command} fixture for driver self-check")
        path = fixtures / f"mutated-{command.lower()}.txt"
        path.write_text("\n".join(mutant) + "\n")
        result = subprocess.run([str(binary), str(path), "0"], cwd=ROOT,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                env=SIM_ENV)
        (fixtures / f"mutated-{command.lower()}.log").write_text(result.stdout)
        if result.returncode != 1 or "FAIL " not in result.stdout or reason not in result.stdout:
            raise RuntimeError(f"driver failed to reject mutated {command}: {result.stdout}")
    print("PASS driver self-check: 3 intentional sample/byte/counter mismatches rejected", flush=True)


def official_coverage(manifests: list[dict], completed: dict, full_suite: bool) -> dict:
    sets = {}
    for name, count in SETS.items():
        path = ROOT / "spec/vectors" / f"{name}.json"
        vectors = json.loads(path.read_text())["vectors"]
        expected = sorted(v["name"] for v in vectors)
        if len(expected) != count or len(set(expected)) != count:
            raise RuntimeError(f"unexpected committed {name} vector set")
        verified = sorted({name_id for manifest in manifests
                           for name_id in manifest["verified_vector_ids"].get(name, [])})
        planned = sorted({name_id for manifest in manifests
                          for name_id in manifest["replayed_vector_ids"].get(name, [])})
        passed = {mode: sorted({name_id for profile, modes in completed.items() if mode in modes
                               for manifest in manifests if manifest["profile"] == profile
                               for name_id in manifest["replayed_vector_ids"].get(name, [])})
                  for mode in ("continuous", "stalled")}
        if verified != expected or (full_suite and planned != expected):
            raise RuntimeError(f"incomplete Rust verification / planned RTL coverage for {name}")
        sets[name] = {"sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                      "expected_count": count, "vector_ids": expected,
                      "vector_sha256": {v["name"]: hashlib.sha256(json.dumps(v, sort_keys=True, separators=(",", ":")).encode()).hexdigest() for v in vectors},
                      "rust_verified_count": len(verified), "rust_verified_ids": verified,
                      "rtl_planned_count": len(planned), "rtl_planned_ids": planned,
                      "rtl_passed": {mode: {"count": len(ids), "vector_ids": ids}
                                     for mode, ids in passed.items()}}
    return sets


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--channels", type=int, choices=(2, 128), action="append",
                           help="legacy N3/96k/L16 channel profile (repeatable)")
    selection.add_argument("--profile", choices=[p.name for p in PROFILES], action="append",
                           help="specific profile (repeatable; default: full 18-profile suite)")
    parser.add_argument("--output", type=Path, default=ROOT / "fpga/sim/.build")
    parser.add_argument("--fixtures-only", action="store_true", help="verify vectors/generate traces without RTL")
    parser.add_argument("--jobs", type=int, default=min(os.cpu_count() or 1, 4))
    parser.add_argument("--waves", action="store_true", help="write bounded VCD files for clock-step and exact-time cases")
    parser.add_argument("--wave-cycles", type=int, default=20000, help="maximum recorded cycles per VCD (1..1000000)")
    args = parser.parse_args()
    if args.jobs < 1 or not 1 <= args.wave_cycles <= 1000000:
        parser.error("--jobs must be positive; --wave-cycles must be 1..1000000")
    names = args.profile or ([f"c{c}" for c in args.channels] if args.channels else [p.name for p in PROFILES])
    if len(set(names)) != len(names):
        parser.error("duplicate profile selection")
    profiles = [p for p in PROFILES if p.name in names]
    full_suite = set(names) == {p.name for p in PROFILES}
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    run(["cargo", "build", "--locked", "-p", "tunnel-conformance", "--bin", "tunnel-fpga-oracle", "--bin", "tunnel-fpga-time-oracle"])
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version=1", "--no-deps"], cwd=ROOT, text=True))
    bins = Path(metadata["target_directory"]) / "debug"
    manifests = []
    for p in profiles:
        fixtures = output / p.name
        run([str(bins / "tunnel-fpga-oracle"), str(fixtures), str(p.channels), str(p.packet_samples),
             str(p.latency_samples), str(p.rate_hz), str(p.internal_delay_ns), str(int(p.host))])
        manifest = json.loads((fixtures / "manifest.json").read_text())
        manifest["profile"] = p.name
        manifest["trace_sha256"] = hashlib.sha256((fixtures / "trace.txt").read_bytes()).hexdigest()
        manifests.append(manifest)
    run([str(bins / "tunnel-fpga-time-oracle"), str(output / "time")])
    time_manifest = json.loads((output / "time/manifest.json").read_text())
    time_manifest["profile"] = "time"
    time_manifest["trace_sha256"] = hashlib.sha256((output / "time/trace.txt").read_bytes()).hexdigest()
    manifests.append(time_manifest)
    coverage = {"format_version": 1, "full_suite": full_suite, "status": "fixtures-only",
                "profiles": manifests, "completed_runs": {}, "waveforms": [], "strict_cpp_checks": [],
                "sources_sha256": {str(path.relative_to(ROOT)): hashlib.sha256(path.read_bytes()).hexdigest()
                                   for path in [Path(__file__).resolve(), STRICT_CPP, ROOT / "fpga/sim/media_engine_tb.cpp",
                                                ROOT / "fpga/time/time_convert_tb.cpp", ROOT / "fpga/time/rtl/tunnel_time_convert.sv",
                                                ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-oracle.rs",
                                                ROOT / "crates/tunnel-conformance/src/bin/tunnel-fpga-time-oracle.rs",
                                                *sorted((ROOT / "fpga/rtl").rglob("*.sv")),
                                                *(ROOT / "spec/vectors" / f"{name}.json" for name in SETS)]},
                "limits": ["Port-level deterministic replay; sustained wire-rate throughput not measured.",
                           "N/C/L/rate/internal delay are build parameters; runtime maps and multiple-flow routing are outside this test.",
                           "No board, MAC, PS, or PTP servo qualification is claimed."]}

    def save() -> None:
        coverage["official_sets"] = official_coverage(manifests, coverage["completed_runs"], full_suite)
        (output / "coverage.json").write_text(json.dumps(coverage, indent=2) + "\n")

    save()
    if args.fixtures_only:
        print("PASS Rust vector verification and fixture generation; RTL was not run.")
        return
    if not shutil.which("verilator"):
        raise RuntimeError("Verilator is required; run in the parent's FPGA Nix shell")
    rtl = sorted((ROOT / "fpga/rtl").rglob("*.sv"))
    coverage["status"] = "running"
    save()
    trace_flags = ["--trace", "--trace-depth", "3"] if args.waves else []
    try:
        for p in profiles:
            fixtures = output / p.name
            build = fixtures / "obj"
            defines = {"CHANNELS": p.channels, "PACKET_SAMPLES": p.packet_samples,
                       "LATENCY_SAMPLES": p.latency_samples, "RATE_HZ": p.rate_hz,
                       "RING_SLOTS": p.ring_slots, "INTERNAL_DELAY_NS": p.internal_delay_ns}
            flags = "-std=c++20 -O2 -Wall -Wextra -Werror " + " ".join(f"-DTEST_{k}={v}ULL" for k, v in defines.items())
            run(["verilator", "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
                 "--top-module", "tunnel_media_engine", "--Mdir", str(build), "-j", str(args.jobs),
                 *trace_flags, *(f"-G{k}=64'd{v}" if k == "INTERNAL_DELAY_NS" else f"-G{k}={v}" for k, v in defines.items()),
                 "-I" + str(ROOT / "fpga/rtl"), "-CFLAGS", flags,
                 *map(str, rtl), str(ROOT / "fpga/sim/media_engine_tb.cpp")], env=COMPILER_ENV)
            driver_defines = [f"TEST_{key}={value}ULL" for key, value in defines.items()]
            if args.waves:
                driver_defines.append("VM_TRACE=1")
            coverage["strict_cpp_checks"].append(strict_driver(
                ROOT / "fpga/sim/media_engine_tb.cpp", build, driver_defines, fixtures / "strict-cpp.log"))
            save()
            for mode, stalls in (("continuous", 0), ("stalled", 1)):
                command = [str(build / "Vtunnel_media_engine"), str(fixtures / "trace.txt"), str(stalls)]
                wave = fixtures / f"{mode}.vcd"
                if args.waves:
                    command.extend([str(wave), "clock-step-keeps-config-and-cumulative-counters", str(args.wave_cycles)])
                print("+ " + " ".join(command), flush=True)
                result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=SIM_ENV)
                log = fixtures / f"{mode}.log"
                log.write_text(result.stdout)
                print(result.stdout, end="", flush=True)
                if result.returncode:
                    raise RuntimeError(f"differential comparison failed (exit {result.returncode}); log: {log}")
                observed = verify_counts(result.stdout, next(m for m in manifests if m["profile"] == p.name))
                coverage["completed_runs"].setdefault(p.name, {})[mode] = observed
                if args.waves:
                    coverage["waveforms"].append({"path": str(wave), "bytes": wave.stat().st_size,
                                                  "max_cycles": args.wave_cycles, "cycles": observed["wave_cycles"],
                                                  "sha256": hashlib.sha256(wave.read_bytes()).hexdigest()})
                save()
            if p == profiles[0]:
                check_driver(build / "Vtunnel_media_engine", fixtures)
                coverage["driver_mutations_rejected"] = 3
        fixtures = output / "time"
        build = fixtures / "obj"
        run(["verilator", "--cc", "--exe", "--build", "--assert", "-Wall", "-MAKEFLAGS", "-B",
             "--top-module", "tunnel_time_convert", "--Mdir", str(build), "-j", str(args.jobs),
             *trace_flags, "-CFLAGS", "-std=c++20 -O2 -Wall -Wextra -Werror",
             str(ROOT / "fpga/time/rtl/tunnel_time_convert.sv"), str(ROOT / "fpga/time/time_convert_tb.cpp")], env=COMPILER_ENV)
        coverage["strict_cpp_checks"].append(strict_driver(
            ROOT / "fpga/time/time_convert_tb.cpp", build,
            ["VM_TRACE=1"] if args.waves else [], fixtures / "strict-cpp.log"))
        save()
        for mode, stalls in (("continuous", 0), ("stalled", 1)):
            command = [str(build / "Vtunnel_time_convert"), str(fixtures / "trace.txt"), str(stalls)]
            wave = fixtures / f"{mode}.vcd"
            if args.waves:
                command.extend([str(wave), str(args.wave_cycles)])
            print("+ " + " ".join(command), flush=True)
            result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=SIM_ENV)
            (fixtures / f"{mode}.log").write_text(result.stdout)
            print(result.stdout, end="", flush=True)
            observed = observed_counts(result.stdout)
            if result.returncode or "PASS TIME " not in result.stdout or observed.get("conversions") != time_manifest["compared"]["conversions"]:
                raise RuntimeError(f"time comparison incomplete/failed; log: {fixtures / (mode + '.log')}")
            coverage["completed_runs"].setdefault("time", {})[mode] = observed
            if args.waves:
                coverage["waveforms"].append({"path": str(wave), "bytes": wave.stat().st_size,
                                              "max_cycles": args.wave_cycles,
                                              "sha256": hashlib.sha256(wave.read_bytes()).hexdigest()})
            save()
        # A conversion expectation mutation must also fail deterministically.
        lines = (fixtures / "trace.txt").read_text().splitlines()
        fields = lines[1].split()
        fields[10] = str(int(fields[10]) + 1)
        lines[1] = " ".join(fields)
        mutant = fixtures / "mutated-conversion.txt"
        mutant.write_text("\n".join(lines) + "\n")
        result = subprocess.run([str(build / "Vtunnel_time_convert"), str(mutant), "0"], cwd=ROOT,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=SIM_ENV)
        (fixtures / "mutated-conversion.log").write_text(result.stdout)
        if result.returncode != 1 or "conversion mismatch" not in result.stdout:
            raise RuntimeError("time driver did not reject changed expectation")
        coverage["driver_mutations_rejected"] += 1
        for source, expected_sha in coverage["sources_sha256"].items():
            if hashlib.sha256((ROOT / source).read_bytes()).hexdigest() != expected_sha:
                raise RuntimeError(f"source changed during verification; rerun: {source}")
        coverage["status"] = "passed"
        save()
        if full_suite:
            for name, count in SETS.items():
                for mode in ("continuous", "stalled"):
                    if coverage["official_sets"][name]["rtl_passed"][mode]["count"] != count:
                        raise RuntimeError(f"incomplete final {mode} {name} coverage")
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        coverage["status"] = "failed"
        coverage["error"] = str(error)
        save()
        raise
    print(f"PASS {len(profiles)} media profiles + exact time conversion in continuous and bounded-stall modes; coverage: {output / 'coverage.json'}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        sys.exit(1)
