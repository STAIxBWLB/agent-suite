#!/usr/bin/env python3
"""Measure initialize latency and peak RSS for an installed asuite MCP shim."""

import argparse
import hashlib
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



def summarize(samples: list[float]) -> dict[str, object]:
    if not samples:
        return {"count": 0, "minimum": None, "median": None, "p95": None, "maximum": None}
    ordered = sorted(samples)
    p95_index = min(len(ordered) - 1, int(len(ordered) * 0.95))
    return {
        "count": len(ordered),
        "minimum": round(ordered[0], 3),
        "median": round(statistics.median(ordered), 3),
        "p95": round(ordered[p95_index], 3),
        "maximum": round(ordered[-1], 3),
    }


def measure_version_baseline(launcher: Path, timeout: float) -> float:
    started = time.perf_counter_ns()
    process = subprocess.Popen(
        [str(launcher), "version"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=os.environ.copy(),
    )
    assert process.stdout is not None
    selector = selectors.DefaultSelector()
    try:
        selector.register(process.stdout, selectors.EVENT_READ)
        if not selector.select(timeout):
            raise TimeoutError(f"{launcher.name} version did not answer within {timeout:g}s")
        response = process.stdout.readline()
        elapsed_ms = (time.perf_counter_ns() - started) / 1_000_000
        if not response.startswith(b"asuite "):
            stderr = process.stderr.read().decode(errors="replace") if process.stderr else ""
            raise RuntimeError(f"version baseline returned unexpected output {response!r}: {stderr.strip()}")
        if process.wait(timeout=timeout) != 0:
            raise RuntimeError(f"version baseline exited with status {process.returncode}")
        return elapsed_ms
    finally:
        selector.close()
        if process.poll() is None:
            process.kill()
            process.wait()
        for stream in (process.stdout, process.stderr):
            if stream is not None and not stream.closed:
                stream.close()


def profile_startup(launcher: Path, tool: str, timeout: float) -> dict[str, int]:
    request = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "asuite-shim-profile", "version": "1"},
        },
    }
    environment = os.environ.copy()
    environment["ASUITE_SHIM_PROFILE"] = "1"
    process = subprocess.Popen(
        [str(launcher), "mcp-shim", tool],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=environment,
    )
    assert process.stdin is not None and process.stdout is not None
    selector = selectors.DefaultSelector()
    try:
        selector.register(process.stdout, selectors.EVENT_READ)
        process.stdin.write((json.dumps(request, separators=(",", ":")) + "\n").encode())
        process.stdin.flush()
        if not selector.select(timeout):
            raise TimeoutError(f"profiled {tool} shim did not answer within {timeout:g}s")
        response = process.stdout.readline()
        message = json.loads(response)
        if message.get("id") != 1 or "result" not in message:
            raise RuntimeError(f"profiled shim returned an unexpected response: {message!r}")
        process.stdin.close()
        process.wait(timeout=timeout)
        stderr = process.stderr.read() if process.stderr is not None else b""
        if process.returncode != 0:
            raise RuntimeError(f"profiled shim exited with status {process.returncode}")
        for line in stderr.decode(errors="replace").splitlines():
            if line.startswith("asuite-shim-profile "):
                profile = json.loads(line.removeprefix("asuite-shim-profile "))
                return {key: int(value) for key, value in profile.items()}
        return {}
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
    launcher = suite_path / "bin" / "asuite"
    if not launcher.is_symlink() or not launcher.exists():
        parser.error(f"stable asuite launcher is missing: {launcher}")
    if hashlib.sha256(launcher.read_bytes()).digest() != hashlib.sha256(args.binary.read_bytes()).digest():
        parser.error("stable asuite launcher does not match the supplied binary")
    marker = Path(marker_value)
    if marker.exists():
        parser.error(f"backend marker already exists: {marker}")
    if platform.system() not in {"Darwin", "Linux"}:
        parser.error("the benchmark supports macOS and Linux")

    report = {
        "launcher": "bin/asuite",
        "tool": args.tool,
        "snapshot": str(snapshot_path.relative_to(suite_path)),
        "backend_spawns": 0,
        "platform": platform.platform(),
        "iterations_requested": args.iterations,
        "version_startup_control_ms": {
            **summarize([]),
            "samples": [],
            "measured_after_shim_rss_samples": True,
        },
        "initialize_latency_ms": {
            **summarize([]),
            "samples": [],
            "budget": 10,
            "passed": False,
        },
        "median_shim_over_control_ms": None,
        "startup_profile_us": {},
        "peak_rss_bytes": {
            "source": "VmHWM after initialize"
            if platform.system() == "Linux"
            else "child rusage at exit",
            "maximum": 0,
            "budget": 8 * 1024 * 1024,
            "passed": False,
        },
    }

    def write_report(*, emit: bool = False) -> None:
        rendered = json.dumps(report, indent=2) + "\n"
        if emit:
            print(rendered, end="")
        if args.output:
            args.output.write_text(rendered)

    latencies = []
    peak_rss = 0
    for iteration in range(args.iterations):
        try:
            elapsed, rss = measure(launcher, args.tool, args.timeout)
            if marker.exists():
                raise RuntimeError(f"backend started during a handshake-only benchmark: {marker}")
            latencies.append(elapsed)
            peak_rss = max(peak_rss, rss)
            report["last_completed_iteration"] = iteration + 1
            report["initialize_latency_ms"].update(summarize(latencies))
            report["initialize_latency_ms"]["samples"] = [round(value, 3) for value in latencies]
            report["initialize_latency_ms"]["passed"] = (
                len(latencies) == args.iterations and max(latencies) < 10
            )
            report["peak_rss_bytes"]["maximum"] = peak_rss
            report["peak_rss_bytes"]["passed"] = peak_rss < 8 * 1024 * 1024
            write_report()
        except Exception as error:
            report_error = f"{type(error).__name__}: {error}"
            report["error"] = report_error
            write_report()
            print(report_error, file=sys.stderr)
            return 1

    baseline_latencies = []
    try:
        for _ in range(args.iterations):
            baseline_latencies.append(measure_version_baseline(launcher, args.timeout))
        report["version_startup_control_ms"] = {
            **summarize(baseline_latencies),
            "samples": [round(value, 3) for value in baseline_latencies],
            "measured_after_shim_rss_samples": True,
        }
        report["median_shim_over_control_ms"] = round(
            statistics.median(latencies) - statistics.median(baseline_latencies), 3
        )
    except Exception as error:
        report["control_error"] = f"{type(error).__name__}: {error}"
        write_report(emit=True)
        print(report["control_error"], file=sys.stderr)
        return 1

    try:
        report["startup_profile_us"] = profile_startup(launcher, args.tool, args.timeout)
    except Exception as error:
        report["profile_error"] = f"{type(error).__name__}: {error}"
    write_report(emit=True)
    return 0 if report["initialize_latency_ms"]["passed"] and report["peak_rss_bytes"]["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
