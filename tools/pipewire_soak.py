#!/usr/bin/env python3
"""Check continuous raw PipeWire audio using bounded buffers in a private fixture."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import selectors
import struct
import subprocess
import sys
import time


def stop(process):
    process.terminate()
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def run(channels, rate, seconds):
    if not 1 <= channels <= 128 or rate not in (48000, 96000) or seconds < 1:
        raise ValueError("expected 1..128 channels, 48000/96000 Hz, and positive seconds")
    root = Path(os.environ["XDG_RUNTIME_DIR"]).parent
    positions = ["MONO"] if channels == 1 else ["FL", "FR"] if channels == 2 else [f"AUX{i}" for i in range(channels)]
    common = ["--raw", "--rate", str(rate), "--channels", str(channels),
              "--channel-map", ",".join(positions), "--format", "s32", "--latency", "128"]
    # A prime period detects skipped 128-frame PipeWire cycles. Keep the
    # signal and comparison buffers bounded, independent of soak length.
    pattern = bytearray(4099 * channels * 4)
    state = 12345
    for offset in range(0, len(pattern), 4):
        state = (state * 1103515245 + 12345) & 0x7FFFFFFF
        struct.pack_into("<i", pattern, offset, ((state >> 7) - (1 << 23)) << 8)
    pattern = bytes(pattern)
    doubled = pattern * 2
    stride = channels * 4
    # Keep the stdio feeder below PipeWire and Tunnel real-time threads.
    # Normal scheduling can starve a 49-MB/s duplex stream under host load.
    os.sched_setscheduler(0, os.SCHED_FIFO, os.sched_param(40))
    started = time.monotonic()
    locked = None
    phase = checked = written = 0
    buffer = b""
    next_report = 0
    with ExitStack() as stack:
        rec_log = stack.enter_context((root / "soak-record.log").open("wb"))
        play_log = stack.enter_context((root / "soak-play.log").open("wb"))
        record = subprocess.Popen(["pw-record", *common, "--target", "tunnel.b.capture", "-"],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=rec_log)
        stack.callback(stop, record)
        play = subprocess.Popen(["pw-play", *common, "--target", "tunnel.b.playback", "-"],
                                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=play_log)
        stack.callback(stop, play)
        selector = stack.enter_context(selectors.DefaultSelector())
        os.set_blocking(record.stdout.fileno(), False)
        os.set_blocking(play.stdin.fileno(), False)
        selector.register(record.stdout, selectors.EVENT_READ, "read")
        selector.register(play.stdin, selectors.EVENT_WRITE, "write")
        progress = stack.enter_context((root / "soak-progress.jsonl").open("w"))
        while locked is None or time.monotonic() - locked < seconds:
            now = time.monotonic()
            if locked is None and now - started > 30:
                raise RuntimeError("No pattern returned within 30 seconds")
            if record.poll() is not None or play.poll() is not None:
                raise RuntimeError("An audio client exited during the soak")
            for key, _ in selector.select(0.2):
                if key.data == "write":
                    try:
                        count = os.write(play.stdin.fileno(), pattern[written:written + 65536])
                    except BlockingIOError:
                        continue
                    written = (written + count) % len(pattern)
                    continue
                try:
                    data = os.read(record.stdout.fileno(), min(65536, len(pattern)))
                except BlockingIOError:
                    continue
                if not data:
                    raise RuntimeError("Recording stream ended")
                if locked is None:
                    buffer += data
                    match = buffer.find(pattern[:stride * 2])
                    if match < 0:
                        buffer = buffer[-len(pattern) * 2:]
                        continue
                    locked = time.monotonic()
                    data = buffer[match:]
                    buffer = b""
                # Initial retained data can exceed one signal period.
                while data:
                    part, data = data[:len(pattern)], data[len(pattern):]
                    expected = doubled[phase:phase + len(part)]
                    if part != expected:
                        at = next(i for i, (actual, wanted) in enumerate(zip(part, expected)) if actual != wanted)
                        failure = {"byte": checked + at, "frame": (checked + at) // stride,
                                   "elapsed_seconds": round(time.monotonic() - locked, 2),
                                   "actual": part[at:at + 64].hex(), "expected": expected[at:at + 64].hex()}
                        (root / "soak-failure.json").write_text(json.dumps(failure, indent=2) + "\n")
                        raise RuntimeError(f"Audio mismatch at byte {checked + at}, frame {(checked + at) // stride}")
                    phase = (phase + len(part)) % len(pattern)
                    checked += len(part)
            if locked is not None and now >= next_report:
                entry = {"elapsed_seconds": round(now - locked, 2), "frames_checked": checked // stride,
                         "sample_words_checked": checked // 4, "mismatches": 0, "rate": rate, "channels": channels}
                progress.write(json.dumps(entry) + "\n")
                progress.flush()
                next_report = now + 1
        result = {"elapsed_seconds": round(time.monotonic() - locked, 2), "frames_checked": checked // stride,
                  "sample_words_checked": checked // 4, "bytes_checked": checked, "mismatches": 0,
                  "rate": rate, "channels": channels}
        (root / "soak-result.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    run(*map(int, sys.argv[1:]))
