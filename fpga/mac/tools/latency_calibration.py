#!/usr/bin/env python3
"""Compute the MAC RX/TX latency registers from a reference measurement (fpga/mac/CALIBRATION.md).

Input (JSON): the registers used during the measurement, the cable delay,
and per link-up the SFD variation that the PHY bring-up reported and the
samples: offset_ns = DUT PTP time - reference PTP time (from the two PPS
outputs: reference PPS time - DUT PPS time), mean_path_delay_ns = the DUT
follower's meanPathDelay. Output (JSON): new register values and the
per-link results. It reads no device.
"""

import argparse
import json
from pathlib import Path
import statistics
import sys

REGISTER_MAX = 65535
# The DP83867 SFD variation is in 8 ns steps; after its compensation the
# link-ups must agree better than one step.
LINK_SPREAD_MAX_NS = 8.0
SAMPLES_MIN = 16


def link_result(link: dict, rx_ns: float, tx_ns: float, cable_ns: float) -> dict:
    samples = link["samples"]
    if len(samples) < SAMPLES_MIN:
        raise ValueError(f"a link-up needs at least {SAMPLES_MIN} samples, has {len(samples)}")
    theta = statistics.fmean(s["offset_ns"] for s in samples)
    delay = statistics.fmean(s["mean_path_delay_ns"] for s in samples)
    # offset = theta + (e_rx + e_tx)/2 is servoed to 0; delay = d + (e_rx - e_tx)/2.
    e_rx = -theta + (delay - cable_ns)
    e_tx = -theta - (delay - cable_ns)
    return {"sfd_variation_ns": link["sfd_variation_ns"], "samples": len(samples),
            "offset_ns": theta, "offset_stdev_ns": statistics.pstdev(s["offset_ns"] for s in samples),
            "mean_path_delay_ns": delay, "rx_error_ns": e_rx, "tx_error_ns": e_tx,
            # The RX register held baseline + this link's variation; the
            # baseline is the register without it.
            "rx_baseline_ns": rx_ns + e_rx, "tx_latency_ns": tx_ns - e_tx}


def compute(measurement: dict) -> dict:
    rx_ns = float(measurement["rx_latency_ns"])
    tx_ns = float(measurement["tx_latency_ns"])
    cable_ns = float(measurement["cable_delay_ns"])
    links = [link_result(link, rx_ns, tx_ns, cable_ns) for link in measurement["link_ups"]]
    if len(links) < 2:
        raise ValueError("measure at least two link-ups: the SFD compensation must be checked")
    rx_values = [link["rx_baseline_ns"] for link in links]
    tx_values = [link["tx_latency_ns"] for link in links]
    spread = max(max(rx_values) - min(rx_values), max(tx_values) - min(tx_values))
    rx_new, tx_new = round(statistics.fmean(rx_values)), round(statistics.fmean(tx_values))
    if not (0 <= rx_new <= REGISTER_MAX and 0 <= tx_new <= REGISTER_MAX):
        raise ValueError(f"result outside the 16-bit registers: RX {rx_new}, TX {tx_new}")
    return {"rx_latency_ns": rx_new, "tx_latency_ns": tx_new, "link_spread_ns": spread,
            "link_spread_ok": spread <= LINK_SPREAD_MAX_NS, "links": links,
            "inputs": {"rx_latency_ns": rx_ns, "tx_latency_ns": tx_ns, "cable_delay_ns": cable_ns}}


def synthetic(true_rx: float, true_tx: float, rx_ns: float, tx_ns: float, cable_ns: float,
              variations: list[int]) -> dict:
    """The measurement that a DUT with these true latencies would give."""
    links = []
    for variation in variations:
        e_rx = (true_rx + variation) - (rx_ns + variation)
        e_tx = tx_ns - true_tx
        theta = -(e_rx + e_tx) / 2
        delay = cable_ns + (e_rx - e_tx) / 2
        samples = [{"offset_ns": theta + (0.5 if n % 2 else -0.5), "mean_path_delay_ns": delay}
                   for n in range(SAMPLES_MIN)]
        links.append({"sfd_variation_ns": variation, "samples": samples})
    return {"rx_latency_ns": rx_ns, "tx_latency_ns": tx_ns, "cable_delay_ns": cable_ns, "link_ups": links}


def self_test() -> None:
    result = compute(synthetic(300.0, 95.0, 288.0, 88.0, 5.0, [16, 8, 24]))
    if (result["rx_latency_ns"], result["tx_latency_ns"]) != (300, 95) or not result["link_spread_ok"]:
        raise ValueError(f"self-test did not recover RX 300 / TX 95 ns: {result}")
    # A DUT whose SFD variation was not compensated: the link-ups disagree.
    bad = synthetic(300.0, 95.0, 288.0, 88.0, 5.0, [0, 16])
    bad["link_ups"][1]["sfd_variation_ns"] = 0
    for sample in bad["link_ups"][1]["samples"]:
        sample["offset_ns"] -= 8.0
        sample["mean_path_delay_ns"] += 8.0
    if compute(bad)["link_spread_ok"]:
        raise ValueError("self-test did not flag a 16 ns link-up spread")
    for refused in ({**synthetic(300.0, 95.0, 288.0, 88.0, 5.0, [16]), "note": "one link-up"},
                    synthetic(300.0, 95.0, 288.0, 88.0, 5.0, [16, 8]) | {"cable_delay_ns": 400.0}):
        try:
            compute(refused)
        except ValueError:
            continue
        raise ValueError("self-test accepted a refused measurement")
    print("PASS latency calibration self-test: RX 300 ns, TX 95 ns recovered; spread and refusals checked")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("measurement", type=Path, nargs="?")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    try:
        if args.self_test:
            self_test()
            return 0
        if args.measurement is None:
            parser.error("a measurement file is required")
        result = compute(json.loads(args.measurement.read_text()))
        print(json.dumps(result, indent=2))
        if not result["link_spread_ok"]:
            print(f"FAIL link-ups disagree by {result['link_spread_ns']:.1f} ns", file=sys.stderr)
            return 1
        return 0
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
