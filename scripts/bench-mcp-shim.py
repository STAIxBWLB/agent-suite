#!/usr/bin/env python3
"""Measure initialize latency and peak RSS for an installed asuite MCP shim."""

import argparse
import json
import os
import platform
import resource
import selectors
import statistics
import subprocess
import sys
import time
from pathlib import Path


def linux_peak_rss_bytes(pid: int) -> int:
    # The per-process high-water mark starts at exec. Child rusage can retain
    # the Python parent's pre-exec RSS and overstate the shim's peak.
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmHWM:"):
            return int(line.split()[1]) * 1024
    raise RuntimeError(f"kernel did not report peak RSS for process {pid}")


def measure(binary: Path, tool: str, timeout: float) -> tuple[float, int]:
    request = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "asuite-shim-benchmark", "version": "1"},
        },
    }
    started = time.perf_counter_ns()
    process = subprocess.Popen(
        [str(binary), "mcp-shim", tool],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=os.environ.copy(),
    )
    assert process.stdin is not None and process.stdout is not None
    selector = selectors.DefaultSelector()
    try:
        selector.register(process.stdout, selectors.EVENT_READ)
        process.stdin.write((json.dumps(request, separators=(",", ":")) + "\n").encode())
        process.stdin.flush()
        if not selector.select(timeout):
            raise TimeoutError(f"{tool} did not answer initialize within {timeout:g}s")
        response = process.stdout.readline()
        elapsed_ms = (time.perf_counter_ns() - started) / 1_000_000
        if not response:
            stderr = process.stderr.read().decode(errors="replace") if process.stderr else ""
            raise RuntimeError(f"{tool} exited before answering initialize: {stderr.strip()}")
        try:
            message = json.loads(response)
        except json.JSONDecodeError as error:
            raise RuntimeError(f"{tool} returned invalid JSON: {response!r}") from error
        if message.get("id") != 1 or "result" not in message:
            raise RuntimeError(f"{tool} returned an unexpected initialize response: {message!r}")
        rss = linux_peak_rss_bytes(process.pid) if platform.system() == "Linux" else None
        process.stdin.close()
        if process.wait(timeout=timeout) != 0:
            raise RuntimeError(f"{tool} shim exited with status {process.returncode}")
        if rss is None:
            rss = int(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)
        return elapsed_ms, rss
    finally:
        selector.close()
        if process.poll() is None:
            process.kill()
            process.wait()
        for stream in (process.stdin, process.stdout, process.stderr):
            if stream is not None and not stream.closed:
                stream.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="built asuite executable")
    parser.add_argument("tool", help="installed tool id with a captured snapshot")
    parser.add_argument("--iterations", type=int, default=30)
    parser.add_argument("--timeout", type=float, default=5.0)
    parser.add_argument("--output", type=Path, help="write the JSON report to this path")
    args = parser.parse_args()

    if args.iterations < 1:
        parser.error("--iterations must be positive")
    if not args.binary.is_file():
        parser.error(f"asuite binary does not exist: {args.binary}")
    suite_home = os.environ.get("AGENT_SUITE_HOME")
    home = os.environ.get("HOME")
    marker_value = os.environ.get("ASUITE_BENCH_BACKEND_MARKER")
    if not suite_home or not home or not marker_value:
        parser.error("set AGENT_SUITE_HOME, HOME, and ASUITE_BENCH_BACKEND_MARKER from shim-bench-fixture")
    suite_path = Path(suite_home)
    current = suite_path / "pkgs" / args.tool / "current"
    if not current.is_symlink():
        parser.error(f"no current version for benchmark tool: {current}")
    version = current.resolve().name
    snapshot_path = suite_path / "snapshots" / args.tool / f"{version}.json"
    try:
        snapshot = json.loads(snapshot_path.read_text())
    except (OSError, json.JSONDecodeError) as error:
        parser.error(f"cannot load benchmark snapshot {snapshot_path}: {error}")
    if not snapshot.get("lazy"):
        parser.error(f"benchmark snapshot is not eligible for lazy start: {snapshot_path}")
    marker = Path(marker_value)
    if marker.exists():
        parser.error(f"backend marker already exists: {marker}")
    if platform.system() not in {"Darwin", "Linux"}:
        parser.error("the benchmark supports macOS and Linux")

    latencies = []
    peak_rss = 0
    for _ in range(args.iterations):
        elapsed, rss = measure(args.binary.resolve(), args.tool, args.timeout)
        if marker.exists():
            parser.error(f"backend started during a handshake-only benchmark: {marker}")
        latencies.append(elapsed)
        peak_rss = max(peak_rss, rss)

    latencies.sort()
    p95_index = min(len(latencies) - 1, int(len(latencies) * 0.95))
    report = {
        "binary": args.binary.name,
        "tool": args.tool,
        "snapshot": str(snapshot_path.relative_to(suite_path)),
        "backend_spawns": 0,
        "platform": platform.platform(),
        "iterations": args.iterations,
        "initialize_latency_ms": {
            "minimum": round(latencies[0], 3),
            "median": round(statistics.median(latencies), 3),
            "p95": round(latencies[p95_index], 3),
            "maximum": round(latencies[-1], 3),
            "budget": 10,
            "passed": latencies[-1] < 10,
        },
        "peak_rss_bytes": {
            "source": "VmHWM after initialize" if platform.system() == "Linux" else "child rusage at exit",
            "maximum": peak_rss,
            "budget": 8 * 1024 * 1024,
            "passed": peak_rss < 8 * 1024 * 1024,
        },
    }
    rendered = json.dumps(report, indent=2) + "\n"
    print(rendered, end="")
    if args.output:
        args.output.write_text(rendered)
    return 0 if report["initialize_latency_ms"]["passed"] and report["peak_rss_bytes"]["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
