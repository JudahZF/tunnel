#!/usr/bin/env python3
"""Run Tunnel's release integration checks in isolated Docker containers.

Run with `nix develop -c python3 tools/test_linux_sandbox.py`.
No host networking, audio devices, session bus, or writable source mounts.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

IMAGE = "debian@sha256:88200866dfff7ea7f5cbcb6ec7c8a701889efe6fe859fe64d6990e4b07ea4171"
AUDIO = [
    ("stereo-96k", 2, 96000, False),
    ("64ch-48k", 64, 48000, False),
    ("64ch-96k", 64, 96000, False),
    ("128ch-96k", 128, 96000, False),
    ("wireplumber-stereo-96k", 2, 96000, True),
    ("wireplumber-64ch-96k", 64, 96000, True),
    ("wireplumber-128ch-96k", 128, 96000, True),
    ("wireplumber-128ch-48k", 128, 48000, True),
]
BUS_CONFIG = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>
<auth>EXTERNAL</auth><policy context="default"><allow own="*"/>
<allow send_destination="*"/><allow receive_sender="*"/></policy></busconfig>
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", choices=["all", "private", "policy", "latency", "soak"], default="all")
    parser.add_argument("--soak-seconds", type=int, default=300)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if sys.platform != "linux" or not Path("/nix/store").is_dir():
        parser.error("this runner requires Linux and the repository's Nix development shell")
    if args.soak_seconds < 1:
        parser.error("--soak-seconds must be positive")
    names = ["docker", "cargo", "bash", "ip", "chrt", "true", "kill", "pipewire", "pw-play", "pw-record", "pw-link", "pw-dump", "wireplumber", "dbus-run-session", "python3"]
    paths = {}
    for name in names:
        found = shutil.which(name)
        if not found:
            parser.error(f"missing {name}; run inside nix develop with Docker available")
        # Keep argv[0] for multicall tools such as coreutils true/kill.
        paths[name] = str(Path(found).parent.resolve() / Path(found).name)
    repo = Path(__file__).resolve().parent.parent
    output = args.output.resolve() if args.output else Path(tempfile.mkdtemp(prefix="tunnel-linux-tests-"))
    output.mkdir(parents=True, exist_ok=True)
    bus = output / "session-bus.conf"
    bus.write_text(BUS_CONFIG)
    print(f"Evidence: {output}", flush=True)
    source_files = ["crates/tunnel-cli/tests/sound_card.rs", "crates/tunnel-cli/tests/production.rs",
                    "tools/pipewire_soak.py", "tools/test_linux_sandbox.py",
                    "crates/tunnel-host/src/audio/bridge.rs", "crates/tunnel-pipewire/src/graph.rs",
                    "crates/tunnel-pipewire/src/pacing.rs", "crates/tunnel-pipewire/src/lib.rs",
                    "Cargo.lock", "flake.nix", "flake.lock"]
    info = {"image": IMAGE, "source_sha256": {
        name: hashlib.sha256((repo / name).read_bytes()).hexdigest() for name in source_files
    }, "tools": {}}
    for name in ("pipewire", "wireplumber"):
        version = subprocess.run([paths[name], "--version"], capture_output=True, text=True, check=True)
        info["tools"][name] = version.stdout.strip()
    (output / "run-info.json").write_text(json.dumps(info, indent=2) + "\n")
    build = subprocess.run([
        paths["cargo"], "test", "--release", "-p", "tunnel-cli", "--test", "sound_card",
        "--test", "production", "--no-run", "--message-format=json",
    ], cwd=repo, stdout=subprocess.PIPE, text=True, check=True)
    binaries = {}
    for line in build.stdout.splitlines():
        record = json.loads(line)
        if record.get("reason") == "compiler-artifact" and record.get("executable"):
            binaries[record["target"]["name"]] = record["executable"]
    if not {"sound_card", "production"} <= binaries.keys():
        parser.error("both release test binaries must be built")
    targets = {str(Path(binary).parents[2]) for binary in binaries.values()}
    tool_dirs = list(dict.fromkeys(str(Path(path).parent) for name, path in paths.items() if name != "docker"))
    base = [paths["docker"], "run", "--rm", "--network", "none", "--read-only",
            "--cap-drop", "ALL", "--cap-add", "NET_ADMIN", "--ulimit", "rtprio=95",
            "--security-opt", "no-new-privileges", "--tmpfs", "/tmp:rw,nosuid,nodev",
            "--mount", "type=bind,src=/nix/store,dst=/nix/store,readonly",
            "--mount", f"type=bind,src={repo},dst={repo},readonly",
            "--env", "PATH=" + ":".join(tool_dirs)]
    for target in targets:
        if not Path(target).is_relative_to(repo):
            base += ["--mount", f"type=bind,src={target},dst={target},readonly"]
    # Check the actual container's real-time permission before timing tests.
    subprocess.run(base + ["--entrypoint", paths["chrt"], IMAGE, "-f", "1", paths["true"]], check=True)
    subprocess.run([paths["docker"], "image", "inspect", IMAGE, "--format", "{{.Id}}"], check=True)
    cases = []
    if args.case in {"all", "private", "policy"}:
        cases += [(name, channels, rate, policy, "audio") for name, channels, rate, policy in AUDIO
                  if args.case == "all" or policy == (args.case == "policy")]
    if args.case in {"all", "latency"}:
        cases += [(f"latency-{channels}ch-96k", channels, 96000, False, "latency") for channels in (8, 128)]
    if args.case == "soak":
        cases = [("soak-wireplumber-128ch-96k", 128, 96000, True, "soak")]
    results = []
    token = uuid.uuid4().hex[:10]
    for name, channels, rate, policy, kind in cases:
        evidence = output / name
        evidence.mkdir(exist_ok=True)
        # Rootless Docker maps container root to a different host UID.
        evidence.chmod(0o777)
        container = f"tunnel-test-{token}-{name}"
        command = base + ["--name", container, "--env", f"TUNNEL_TEST_CHANNELS={channels}",
                          "--env", f"TUNNEL_TEST_RATE={rate}", "--env", "TUNNEL_TEST_KEEP_ARTIFACTS=1",
                          "--env", "TMPDIR=/artifacts", "--env", "XDG_STATE_HOME=/artifacts/state",
                          "--mount", f"type=bind,src={evidence},dst=/artifacts"]
        if kind == "latency":
            setup = 'ip link set lo up && ip addr add 198.18.0.1/24 dev lo && ip addr add 198.18.0.2/24 dev lo && exec "$@"'
            command += ["--env", "TUNNEL_E2E_ADDRESSES=198.18.0.1/24,198.18.0.2/24",
                        "--entrypoint", paths["bash"], IMAGE, "-c", setup, "bash",
                        binaries["production"], "every_sample_arrives_within_the_declared_latency"]
        else:
            test = [binaries["sound_card"], "a_signal_loops_through_pipewire_bit_exact"]
            command += ["--env", "TUNNEL_SOUND_CARD_NAMESPACE=1"]
            if kind == "soak":
                command += ["--env", f"TUNNEL_TEST_SOAK_SECONDS={args.soak_seconds}"]
            if policy:
                command += ["--env", "TUNNEL_TEST_WIREPLUMBER=1", "--mount", f"type=bind,src={bus},dst=/session-bus.conf,readonly",
                            "--entrypoint", paths["dbus-run-session"], IMAGE, "--config-file=/session-bus.conf", "--", *test]
            else:
                command += ["--entrypoint", test[0], IMAGE, *test[1:]]
        command += ["--exact", "--include-ignored", "--nocapture"]
        print(f"Starting {name}", flush=True)
        started = time.monotonic()
        timeout = 120 + (args.soak_seconds if kind == "soak" else 0)
        try:
            with (evidence / "test.log").open("w") as log:
                run = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=timeout)
            code = run.returncode
        except subprocess.TimeoutExpired:
            code = 124
        finally:
            # Stop only this runner's own container, including on interruption.
            subprocess.run([paths["docker"], "stop", "--time", "3", container], capture_output=True)
        result = {"case": name, "channels": channels, "rate": rate, "wireplumber": policy,
                  "exit": code, "seconds": round(time.monotonic() - started, 2)}
        results.append(result)
        (output / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(result), flush=True)
        if code:
            print((evidence / "test.log").read_text()[-6000:], file=sys.stderr)
    return int(any(result["exit"] for result in results))


if __name__ == "__main__":
    raise SystemExit(main())
