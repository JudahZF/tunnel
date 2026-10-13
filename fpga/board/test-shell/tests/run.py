#!/usr/bin/env python3
"""Strict AXI clock/network composition and production C client qualification."""
from __future__ import annotations
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[4]
SHELL = ROOT / "fpga/board/test-shell"
ENV = os.environ.copy()
for key in ("LD_LIBRARY_PATH", "NIX_LDFLAGS", "NIX_CFLAGS_COMPILE", "NIX_CFLAGS_LINK"):
    ENV.pop(key, None)
COMMANDS: list[dict[str, object]] = []
STRICT_C = ["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-Wconversion", "-Wshadow", "-pedantic"]


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(command: list[str], output: Path, name: str, expected: int = 0) -> str:
    result = subprocess.run(command, cwd=ROOT, env=ENV, capture_output=True, text=True)
    (output / f"{name}.log").write_text(result.stdout + result.stderr)
    COMMANDS.append({"argv": command, "exit_code": result.returncode, "log": f"{name}.log"})
    if result.returncode != expected:
        raise RuntimeError(f"{name}: exit {result.returncode}; see {output / (name+'.log')}")
    return result.stdout + result.stderr


def refusal_tests(binary: Path, output: Path) -> list[dict[str, object]]:
    root = output / "stub"
    root.mkdir()
    devices = []
    for index, (name, base, signature) in enumerate((("clockbench", 0x43c11000, 0x54434b31), ("netloop", 0x43c12000, 0x544e4c31))):
        directory = root / f"uio{index}"
        directory.mkdir()
        (directory / "name").write_text(name+"\n")
        mapdir = directory / "maps/map0"
        mapdir.mkdir(parents=True)
        for key, value in (("name", "reg0"), ("addr", hex(base)), ("size", "0x1000"), ("offset", "0")):
            (mapdir / key).write_text(value+"\n")
        data = bytearray(b"\x5a"*4096)
        import struct
        for offset, word in ((0, signature), (4, 0x10000), (12, 25000000)):
            struct.pack_into("<I", data, offset, word)
        device = output / f"uio{index}"
        device.write_bytes(data)
        devices.append(device)
    baseline = [p.read_bytes() for p in devices]
    command = [str(binary), "--clock", str(devices[0]), "--network", str(devices[1]), "--probe", "--stub-sysfs", str(root)]
    run(command, output, "stub-probe")
    results = []
    variants = [("name", root/"uio1/name", b"wrong\n"), ("map", root/"uio1/maps/map0/name", b"wrong\n"),
                ("address", root/"uio1/maps/map0/addr", b"0x43c10000\n"),
                ("size", root/"uio1/maps/map0/size", b"0x800\n"), ("offset", root/"uio1/maps/map0/offset", b"4\n"),
                ("signature", devices[1], b"\x00"*4096),
                ("abi", devices[1], baseline[1][:4]+b"\x01\x00\x01\x00"+baseline[1][8:]),
                ("reference", devices[1], baseline[1][:12]+b"\x00\x00\x00\x00"+baseline[1][16:])]
    for label, path, value in variants:
        original = path.read_bytes()
        path.write_bytes(value)
        expected_data = [p.read_bytes() for p in devices]
        write_attempt=command.copy()
        write_attempt[write_attempt.index("--probe")]="--run"
        text = run(write_attempt, output, f"refuse-{label}", 1)
        assert "FAIL " in text and [p.read_bytes() for p in devices] == expected_data
        path.write_bytes(original)
        results.append({"case": label, "passed": True, "ram_unchanged": True})
    assert [p.read_bytes() for p in devices] == baseline
    run([str(binary), "--clock", "/dev/mem", "--network", "/dev/uio0", "--run"], output, "refuse-devmem", 1)
    return results


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    assert 1 <= args.jobs <= 16
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    sources = sorted([*(SHELL/"rtl").glob("*.sv"),*(ROOT/"fpga/clock/rtl").glob("*.sv"),
                      *(ROOT/"fpga/net/rtl").glob("*.sv"),*(ROOT/"fpga/net_tx/rtl").glob("*.sv")])
    tests = [SHELL/"tests/tunnel_test_shell.sv", SHELL/"tests/bench_tb.cpp", SHELL/"client/tunnel_bench.c",
             SHELL/"client/tunnel_bench.h", SHELL/"client/fixtures.h", Path(__file__).resolve(), SHELL/"client/fixtures.json", ROOT/"fpga/tools/strict_cpp.py"]
    hashes = {str(p.relative_to(ROOT)):digest(p) for p in sources+tests}
    report: dict[str, object] = {"pass":False,"status":"running","source_sha256":hashes,"commands":COMMANDS,
                                "physical_hardware_tested":False,"verilator_flags":["--assert","-Wall"],
                                "cxx_flags":["-std=c++20","-Wall","-Wextra","-Werror"],"c_flags":STRICT_C}
    started = time.monotonic()
    try:
        verilator = shutil.which("verilator")
        gcc = shutil.which("gcc")
        assert verilator and gcc
        client_object = output/"client.o"
        run([gcc,*STRICT_C,"-DBENCH_NO_MAIN","-c",str(SHELL/"client/tunnel_bench.c"),"-o",str(client_object)], output,"client-library")
        obj = output/"obj"
        run([verilator,"--cc","--exe","--build","--assert","-Wall","--top-module","tunnel_test_shell",
             "--Mdir",str(obj),"-j",str(args.jobs),"-CFLAGS","-std=c++20 -O2 -Wall -Wextra -Werror",
             "-LDFLAGS",str(client_object),*map(str,sources),str(tests[0]),str(tests[1])], output,"verilator-build")
        run([sys.executable,str(ROOT/"fpga/tools/strict_cpp.py"),str(tests[1]),"--build",str(obj)],output,"strict-cpp")
        simulation = run([str(obj/"Vtunnel_test_shell")], output,"simulation")
        counts = json.loads(simulation.strip().splitlines()[-1])
        assert counts["passed"] and "PASS clock actuator" in simulation
        report["counts"] = counts
        mutations=[]
        for label, source_name, before, after, failure in (
            ("fcs-bypass", "tunnel_netloop.sv", ".mac_frame_ok(!capture_bad_fcs)", ".mac_frame_ok(1'b1)", "FCS injection rejected"),
            ("mutable-epoch", "tunnel_clockbench.sv", ".cmd_epoch(pending[10])", ".cmd_epoch(stage[10])", "immutable seed epoch")):
            mutant=output/label
            mutant.mkdir()
            replaced=[]
            for source in sources:
                target=mutant/source.name
                text=source.read_text()
                if source.name==source_name:
                    assert before in text
                    text=text.replace(before,after)
                    # Maintain strict lint by explicitly consuming bits omitted by the mutant.
                    if label=="fcs-bypass":
                        text=text.replace("wire unused_fields = &{1'b0,", "wire unused_fields = &{1'b0, capture_bad_fcs,")
                target.write_text(text)
                replaced.append(str(target))
            run([verilator,"--cc","--exe","--build","--assert","-Wall","--top-module","tunnel_test_shell",
                 "--Mdir",str(mutant/"obj"),"-j",str(args.jobs),"-CFLAGS","-std=c++20 -O2 -Wall -Wextra -Werror",
                 "-LDFLAGS",str(client_object),*replaced,str(tests[0]),str(tests[1])],output,label+"-build")
            run([sys.executable,str(ROOT/"fpga/tools/strict_cpp.py"),str(tests[1]),"--build",str(mutant/"obj")],output,label+"-strict-cpp")
            text=run([str(mutant/"obj/Vtunnel_test_shell")],output,label+"-simulation",1)
            assert "FAIL "+failure in text
            mutations.append({"case":label,"detected":True,"expected_failure":failure,
                              "mutant_source_sha256":{Path(p).name:digest(Path(p)) for p in replaced}})
        report["self_mutants"] = mutations
        (output/"handoff.h").write_text('#define CLOCK_UIO_NAME "clockbench"\n#define CLOCK_MAP_NAME "reg0"\n#define CLOCK_BASE 0x43c11000u\n#define NET_UIO_NAME "netloop"\n#define NET_MAP_NAME "reg0"\n#define NET_BASE 0x43c12000u\n')
        binary=output/"tunnel-bench-host"
        run([gcc,*STRICT_C,"-DBENCH_ALLOW_STUB","-I",str(output),str(tests[2]),"-o",str(binary)],output,"host-client")
        report["refusal_tests"] = refusal_tests(binary,output)
        assert hashes == {str(p.relative_to(ROOT)):digest(p) for p in sources+tests}
        report.update({"pass":True,"status":"passed","inputs_frozen":True,
                       "tool_versions":{"verilator":run([verilator,"--version"],output,"verilator-version").strip(),
                                        "gcc":run([gcc,"--version"],output,"gcc-version").splitlines()[0]}})
        print(json.dumps({"pass":True,"status":"passed","counts":counts,"refusal_tests":8}),flush=True)
    except Exception as error:
        report.update({"status":"failed","error":str(error)})
        raise
    finally:
        report["elapsed_seconds"] = round(time.monotonic()-started,3)
        (output/"results.json").write_text(json.dumps(report,indent=2)+"\n")

if __name__ == "__main__":
    main()
