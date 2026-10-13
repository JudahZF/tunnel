#!/usr/bin/env python3
"""Check emitted reset connectivity and simulate the actual Vivado reset wrapper."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import xml.etree.ElementTree as ET

HERE = Path(__file__).resolve().parent


def sha(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def configuration(hardware: Path) -> tuple[dict[str, object], Path]:
    modules = {m.attrib["INSTANCE"]: m for m in ET.parse(hardware / "system.hwh").findall(".//MODULE")}
    reset, ps = modules["reset"], modules["ps7"]
    params = {p.attrib["NAME"]: p.attrib["VALUE"] for p in reset.findall("./PARAMETERS/PARAMETER")}
    wrappers = list(hardware.rglob("system_reset_0.vhd"))
    wrappers = [p for p in wrappers if p.parent.name == "synth"]
    if len(wrappers) != 1:
        raise ValueError("expected one generated synthesis reset wrapper")
    wrapper = wrappers[0]
    instances = list(hardware.rglob("system_reset_0.xci"))
    if len(instances) != 1:
        raise ValueError("expected one generated reset XCI")
    xci = json.loads(instances[0].read_text())["ip_inst"]["parameters"]
    text = wrapper.read_text()
    emitted = {}
    for name, value in params.items():
        if not name.startswith("C_"):
            continue
        match = re.search(rf"\b{re.escape(name)}\s*=>\s*[\"']?([\w]+)", text, re.IGNORECASE)
        if match is None or match.group(1) != value:
            raise ValueError(f"HWH and generated HDL reset configuration differ: {name}")
        emitted[name] = value
        for group in ("component_parameters", "model_parameters"):
            if name in xci[group] and xci[group][name][0]["value"] != value:
                raise ValueError(f"HWH and XCI reset configuration differ: {name}")

    def port(module: ET.Element, name: str) -> ET.Element:
        found = module.find(f'./PORTS/PORT[@NAME="{name}"]')
        if found is None:
            raise ValueError(f"missing port {module.attrib['INSTANCE']}/{name}")
        return found

    def connected(module: ET.Element, name: str, instance: str, pin: str) -> None:
        connections = port(module, name).findall("./CONNECTIONS/CONNECTION")
        if [(c.attrib["INSTANCE"], c.attrib["PORT"]) for c in connections] != [(instance, pin)]:
            raise ValueError(f"unexpected reset driver: {module.attrib['INSTANCE']}/{name}")
        if port(module, name).attrib["SIGNAME"] != port(modules[instance], pin).attrib["SIGNAME"]:
            raise ValueError("reset connection and signal name disagree")

    if params["C_EXT_RESET_HIGH"] != "0" or port(ps, "FCLK_RESET0_N").attrib["POLARITY"] != "ACTIVE_LOW":
        raise ValueError("PS FCLK_RESET0_N must drive an active-low reset input")
    connected(reset, "ext_reset_in", "ps7", "FCLK_RESET0_N")
    connected(reset, "slowest_sync_clk", "ps7", "FCLK_CLK0")
    if port(ps, "FCLK_CLK0").attrib["CLKFREQUENCY"] != "25000000":
        raise ValueError("reset synchronization clock must be FCLK0 at 25 MHz")
    ties = {}
    for name, driver, expected in (("aux_reset_in", "zero", 0), ("mb_debug_sys_rst", "zero", 0), ("dcm_locked", "one", 1)):
        connected(reset, name, driver, "dout")
        constants = {p.attrib["NAME"]: p.attrib["VALUE"] for p in modules[driver].findall("./PARAMETERS/PARAMETER")}
        if int(constants["CONST_VAL"], 0) != expected or int(constants["CONST_WIDTH"]) != 1:
            raise ValueError(f"unexpected reset tie: {name}")
        ties[name] = expected
    for name, flag in (("ext_reset_in", "C_EXT_RESET_HIGH"), ("aux_reset_in", "C_AUX_RESET_HIGH")):
        expected = "ACTIVE_HIGH" if params[flag] == "1" else "ACTIVE_LOW"
        if port(reset, name).attrib["POLARITY"] != expected:
            raise ValueError("HWH reset pin polarity and parameter disagree")
    slaves = sorted(n for n in ("media", "clockbench", "netloop") if n in modules)
    expected_sinks = {f"{s}/aresetn" for s in slaves}
    expected_sinks |= {"control_bus/ARESETN", "control_bus/S00_ARESETN"}
    expected_sinks |= {f"control_bus/M{i:02d}_ARESETN" for i in range(len(slaves))}
    # All AXI and slave resets intentionally share peripheral_aresetn.
    output = port(reset, "peripheral_aresetn")
    sinks = {f"{c.attrib['INSTANCE']}/{c.attrib['PORT']}" for c in output.findall("./CONNECTIONS/CONNECTION")}
    if sinks != expected_sinks:
        raise ValueError(f"common reset routing differs: {sinks ^ expected_sinks}")
    for sink in sorted(sinks):
        module, pin = sink.split("/")
        connected(modules[module], pin, "reset", "peripheral_aresetn")
    bus_reset_pins = {p.attrib["NAME"] for p in modules["control_bus"].findall("./PORTS/PORT") if p.attrib["NAME"].endswith("ARESETN")}
    if bus_reset_pins != {s.split("/")[1] for s in sinks if s.startswith("control_bus/")}:
        raise ValueError("an AXI interconnect reset is outside the common network")
    return {"parameters": emitted, "ties": ties, "ps_reset": "ps7/FCLK_RESET0_N",
            "clock": "ps7/FCLK_CLK0", "clock_hz": 25000000,
            "common_signal": output.attrib["SIGNAME"], "sinks": sorted(sinks)}, wrapper


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hardware", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--vendor", default=Path("/opt/Xilinx/2025.2"), type=Path)
    args = parser.parse_args()
    hardware, out = args.hardware.resolve(), args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    config, wrapper = configuration(hardware)
    vivado = args.vendor / "Vivado"
    vendor_model = vivado / "data/ip/xilinx/proc_sys_reset_v5_0/hdl/proc_sys_reset_v5_0_vh_rfs.vhd"
    glbl = vivado / "data/verilog/src/glbl.v"
    sources = [Path(__file__).resolve(), HERE / "reset_tb.sv", hardware / "system.hwh", wrapper, vendor_model, glbl,
               *hardware.rglob("system_reset_0.xci")]
    source_hashes = {str(p): sha(p) for p in sources}
    commands = []

    def run(name: str, command: list[str]) -> None:
        # NixOS has no /usr/bin/gcc. Give only this compiler process an FHS bin view.
        if name == "elaborate" and not Path("/usr/bin/gcc").is_file():
            bwrap = shutil.which("bwrap")
            gcc = shutil.which("gcc")
            if bwrap is None or gcc is None:
                raise ValueError("xelab needs /usr/bin/gcc or bwrap with an installed GCC")
            command = [bwrap, "--ro-bind", "/", "/", "--dev", "/dev", "--bind", str(out), str(out),
                       "--ro-bind", str(Path(gcc).parent), "/usr/bin", "--setenv", "TMPDIR", str(out),
                       "--setenv", "LD_LIBRARY_PATH", os.environ.get("LD_LIBRARY_PATH", ""), "--", *command]
        commands.append(command)
        with (out / f"{name}.log").open("x") as stream:
            completed = subprocess.run(command, cwd=out, stdout=stream, stderr=subprocess.STDOUT, check=False)
        if completed.returncode:
            raise RuntimeError(f"vendor reset {name} failed: {out / (name + '.log')}")

    shutil.copy2(wrapper, out / "system_reset_0.vhd")
    mutant = wrapper.read_text().replace("system_reset_0", "system_reset_old_aux")
    mutant, count = re.subn(r"(C_AUX_RESET_HIGH\s*=>\s*)'\d'", r"\g<1>'0'", mutant, flags=re.IGNORECASE)
    if count != 1:
        raise ValueError("expected one auxiliary polarity generic in generated wrapper")
    (out / "system_reset_old_aux.vhd").write_text(mutant)
    run("vendor-compile", [str(vivado / "bin/xvhdl"), "--work", "proc_sys_reset_v5_0_17", str(vendor_model)])
    run("wrapper-compile", [str(vivado / "bin/xvhdl"), "--work", "xil_defaultlib", "system_reset_0.vhd", "system_reset_old_aux.vhd"])
    run("test-compile", [str(vivado / "bin/xvlog"), "--sv", "--work", "xil_defaultlib",
                         "-d", f"AUX_IDLE=1'b{config['ties']['aux_reset_in']}",
                         "-d", f"RESET_SINKS={len(config['sinks'])}", str(HERE / "reset_tb.sv"), str(glbl)])
    run("elaborate", [str(vivado / "bin/xelab"), "--debug", "typical", "-L", "unisim", "-L", "xpm",
                      "-L", "proc_sys_reset_v5_0_17", "xil_defaultlib.reset_tb", "xil_defaultlib.glbl", "-s", "reset_network"])
    run("simulate", [str(vivado / "bin/xsim"), "reset_network", "--runall"])
    simulation = (out / "simulate.log").read_text()
    if "PASS vendor reset network:" not in simulation or "Fatal:" in simulation or "Error:" in simulation:
        raise ValueError("actual emitted reset configuration failed vendor release/assert/release proof")
    if source_hashes != {str(p): sha(p) for p in sources}:
        raise ValueError("reset proof inputs changed during simulation")
    evidence = {"passed": True, "configuration": config, "source_hashes": source_hashes,
                "commands": commands, "vendor_model": str(vendor_model),
                "release_bound_cycles": 128, "old_aux_zero_mutant_detected": True,
                "checks": ["power-on", "PS assertion/hold/release", "lock absent/loss/return",
                           "debug assertion/release", "synchronized bounded release", "common AXI/slave routing"],
                "log_hashes": {p.name: sha(p) for p in sorted(out.glob("*.log"))},
                "physical_hardware_tested": False}
    (out / "evidence.json").write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n")
    print("PASS actual emitted reset configuration and vendor model", flush=True)


if __name__ == "__main__":
    main()
