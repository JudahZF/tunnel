#!/usr/bin/env python3
"""Exercise build dependency refusals only in an isolated copied repository fixture."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import shutil
from types import ModuleType

ROOT = Path(__file__).resolve().parents[3]


def load(path: Path, name: str) -> ModuleType:
    module = ModuleType(name)
    module.__file__ = str(path)
    exec(compile(path.read_bytes(), str(path), "exec"), module.__dict__)
    return module


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    fixture = out / "fixture"
    for name in ("fpga/tools", "fpga/board/tcl", "fpga/board/zybo-z7-10", "fpga/board/reset-tests",
                 "fpga/rtl", "fpga/board/test-shell", "fpga/clock/rtl", "fpga/net/rtl", "fpga/net_tx/rtl"):
        shutil.copytree(ROOT / name, fixture / name, ignore=shutil.ignore_patterns("__pycache__"))
    shutil.copy2(ROOT / "fpga/board/tunnel_media_axi.sv", fixture / "fpga/board/tunnel_media_axi.sv")
    manual = load(fixture / "fpga/tools/build_zybo.py", "manual")
    combined = load(fixture / "fpga/tools/build_zybo_test_shell.py", "combined")
    cases = []

    def refuses(name: str, action) -> None:
        try:
            action()
        except ValueError as error:
            cases.append({"case": name, "refused": True, "error": str(error)})
        else:
            raise AssertionError(f"guard accepted changed dependency: {name}")

    dependencies = ["fpga/tools/build_zybo.py", "fpga/board/tcl/build_zybo_z7_10_fsbl.tcl",
                    "fpga/board/zybo-z7-10/board.json", "fpga/board/zybo-z7-10/tunnel.xdc",
                    *[f"fpga/board/zybo-z7-10/board_files/zybo-z7-10/A.0/{n}"
                      for n in ("board.xml", "preset.xml", "part0_pins.xml")]]
    for builder, tcl in ((manual, "build_zybo_z7_10.tcl"), (combined, "build_zybo_test_shell.tcl")):
        paths = manual.hardware_sources(tcl)
        if builder is combined:
            paths += [fixture / "fpga/tools/build_zybo_test_shell.py", *combined.rtl_sources()]
        hashes = builder.frozen(paths)
        required = [*dependencies, f"fpga/board/tcl/{tcl}", "fpga/board/reset-tests/run.py", "fpga/board/reset-tests/reset_tb.sv"]
        if not set(required) <= hashes.keys():
            raise AssertionError("hardware dependency closure omits required inputs")
        for name in required:
            path = fixture / name
            original = path.read_bytes()
            path.write_bytes(original + b"\nchanged fixture input\n")
            refuses(f"{tcl}:{name}", lambda: builder.guard(hashes))
            path.write_bytes(original)
        builder.guard(hashes)

    helper = fixture / "fpga/tools/build_zybo.py"
    original = helper.read_bytes()
    helper.write_bytes(original + b"\n# changed after dynamic import\n")
    refuses("loaded helper hash must describe executed bytes", lambda: combined.frozen([]))
    helper.write_bytes(original)

    hw = out / "hardware-fixture"
    (hw / "ip").mkdir(parents=True)
    (hw / "ip/component.xml").write_text("fixture IP manifest")
    names = ["source-hashes.json", "reset-proof/evidence.json", "fpga/system.hwh",
             "fpga/tunnel_zybo_z7_10.bit", "fpga/tunnel_zybo_z7_10.xsa",
             "fsbl/tunnel_zybo_z7_10_fsbl.elf"]
    for name in names:
        path = hw / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(name)
    manifest = {"source_hashes": manual.frozen(manual.hardware_sources("build_zybo_z7_10.tcl")),
                "reset_proof": {"passed": True, "source_hashes": {}}, "vendor_reset_hashes": {},
                "artifact_hashes": {name: manual.sha(hw / name) for name in names},
                "ip_directory": "ip", "ip_hashes": manual.tree_hashes(hw / "ip")}
    manual.guard_hardware(hw, manifest)
    for name in names:
        path = hw / name
        original = path.read_bytes()
        path.write_bytes(original + b"changed")
        refuses(f"hardware-to-image chain:{name}", lambda: manual.guard_hardware(hw, manifest))
        path.write_bytes(original)
    (hw / "ip/new-consumed-input").write_text("changed package tree")
    refuses("packaged IP tree addition", lambda: manual.guard_hardware(hw, manifest))

    evidence = {"passed": True, "cases": cases, "case_count": len(cases),
                "source_hashes": {str(p.relative_to(ROOT)): manual.sha(p) for p in
                                  [Path(__file__).resolve(), ROOT / "fpga/tools/build_zybo.py",
                                   ROOT / "fpga/tools/build_zybo_test_shell.py"]},
                "fixture_only": True, "physical_hardware_tested": False}
    (out / "evidence.json").write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n")
    print(f"PASS {len(cases)} copied-fixture dependency guard refusals")


if __name__ == "__main__":
    main()
