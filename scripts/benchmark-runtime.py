#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Reproducible runtime benchmark harness (stdlib only; zero fabricated metrics).

Measures process creation/launch latency (p50/p95/p99) and child peak RSS for a
given command on the current environment, tagging results explicitly with the
host architecture, kernel, and environment label (`conventional-linux`,
`android-device`, or `emulator`). Metrics without an active probe are emitted
explicitly as `null` ("unmeasured").
"""

import argparse
import json
import os
import platform
import resource
import subprocess
import sys
import time


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    idx = min(len(sorted_vals) - 1, int(round((pct / 100.0) * (len(sorted_vals) - 1))))
    return sorted_vals[idx]


def measure_launch(cmd: list[str], iterations: int) -> dict:
    samples_ms: list[float] = []
    # Warm-up run (excluded from stats)
    subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    rusage_before = resource.getrusage(resource.RUSAGE_CHILDREN)
    for _ in range(iterations):
        t0 = time.perf_counter_ns()
        proc = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        dt_ms = (time.perf_counter_ns() - t0) / 1_000_000.0
        assert proc.returncode == 0
        samples_ms.append(dt_ms)
    rusage_after = resource.getrusage(resource.RUSAGE_CHILDREN)
    samples_ms.sort()
    return {
        "command": cmd,
        "iterations": iterations,
        "launch_ms_min": round(samples_ms[0], 3),
        "launch_ms_p50": round(percentile(samples_ms, 50.0), 3),
        "launch_ms_p95": round(percentile(samples_ms, 95.0), 3),
        "launch_ms_p99": round(percentile(samples_ms, 99.0), 3),
        "launch_ms_max": round(samples_ms[-1], 3),
        "children_max_rss_kib": max(rusage_before.ru_maxrss, rusage_after.ru_maxrss),
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="DroidLinux reproducible benchmark harness")
    ap.add_argument(
        "--env",
        choices=["conventional-linux", "android-device", "emulator"],
        default="conventional-linux",
        help="Explicitly label the execution environment",
    )
    ap.add_argument("--iterations", type=int, default=20)
    ap.add_argument("--out", default="", help="Optional JSON output file path")
    ap.add_argument("--cmd", nargs=argparse.REMAINDER, default=["/bin/true"])
    args = ap.parse_args()

    cmd = args.cmd[1:] if args.cmd and args.cmd[0] == "--" else args.cmd
    if args.iterations < 1 or not cmd:
        print("ERROR: --iterations must be >= 1 and --cmd non-empty", file=sys.stderr)
        return 2

    report = {
        "schema_version": 1,
        "environment": args.env,
        "arch": platform.machine(),
        "kernel": platform.release(),
        "python": platform.python_version(),
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "metrics": {
            "application_launch": measure_launch(cmd, args.iterations),
            "process_creation": None,
            "memory_rss_multi_proc": None,
            "shared_memory_reuse": None,
            "gpu_throughput": None,
            "presentation_latency": None,
            "display_frame_pacing": None,
            "cpu_utilization": None,
            "audio_latency": None,
            "input_latency": None,
            "long_run_stability": None,
            "failure_recovery": None,
        },
        "note": "null metrics were not measured in this run; never fabricate values.",
    }
    text = json.dumps(report, indent=2)
    if args.out:
        os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
