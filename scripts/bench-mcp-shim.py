#!/usr/bin/env python3
"""Measure initialize latency, peak RSS and the handshake footprint of an installed asuite MCP shim."""

import argparse
import hashlib
import json
import os
import platform
import re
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


def macos_footprint_bytes(pid: int) -> int:
    # Physical footprint, as Activity Monitor reports it (#162).
    output = subprocess.run(
        ["footprint", "-f", "bytes", "--noCategories", "-p", str(pid)],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    match = re.search(r"Footprint:\s*([\d,]+)\s*B", output)
    if match is None:
        raise RuntimeError(f"footprint did not report process {pid}: {output.strip()}")
    return int(match.group(1).replace(",", ""))


def read_response(process: subprocess.Popen, selector, tool: str, method: str, timeout: float) -> dict:
    if not selector.select(timeout):
        raise TimeoutError(f"{tool} did not answer {method} within {timeout:g}s")
    response = process.stdout.readline()
    if not response:
        stderr = process.stderr.read().decode(errors="replace") if process.stderr else ""
        raise RuntimeError(f"{tool} exited before answering {method}: {stderr.strip()}")
    try:
        return json.loads(response)
    except json.JSONDecodeError as error:
        raise RuntimeError(f"{tool} returned invalid JSON for {method}: {response[:200]!r}") from error


def macos_shim_peak_rss_bytes(process: subprocess.Popen, timeout: float) -> int:
    # Interleaved controls also exit before the shim. Read the shim's own rusage.
    deadline = time.monotonic() + timeout
    while True:
        pid, status, usage = os.wait4(process.pid, os.WNOHANG)
        if pid:
            process.returncode = os.waitstatus_to_exitcode(status)
            return int(usage.ru_maxrss)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise subprocess.TimeoutExpired(process.args, timeout)
        time.sleep(min(0.001, remaining))


def measure(binary: Path, tool: str, timeout: float) -> tuple[float, int, float, int | None]:
    """Initialize latency, peak RSS, time to the tools/list answer and, on
    macOS, the footprint after initialize, notifications/initialized and tools/list."""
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
        for message in (
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
        ):
            process.stdin.write((json.dumps(message, separators=(",", ":")) + "\n").encode())
        process.stdin.flush()
        listed = read_response(process, selector, tool, "tools/list", timeout)
        tools_list_ms = (time.perf_counter_ns() - started) / 1_000_000
        if listed.get("id") != 2 or "result" not in listed:
            raise RuntimeError(f"{tool} returned an unexpected tools/list response: {str(listed)[:200]}")
        footprint = macos_footprint_bytes(process.pid) if platform.system() == "Darwin" else None
        process.stdin.close()
        if rss is None:
            rss = macos_shim_peak_rss_bytes(process, timeout)
        else:
            process.wait(timeout=timeout)
        if process.returncode != 0:
            raise RuntimeError(f"{tool} shim exited with status {process.returncode}")
        return elapsed_ms, rss, tools_list_ms, footprint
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


def gate(
    shim: list[float], control: list[float], rss: list[int], iterations: int
) -> dict[str, object]:
    overhead = [elapsed - baseline for elapsed, baseline in zip(shim, control)]
    complete = iterations > 0 and len(shim) == len(control) == len(rss) == iterations
    latency_budget = 10
    overhead_budget = 2
    rss_budget = 8 * 1024 * 1024
    peak_rss = max(rss, default=0)
    return {
        "initialize_latency_ms": {
            **summarize(shim),
            "samples": [round(value, 3) for value in shim],
            "budget": latency_budget,
            "passed": complete and statistics.median(shim) < latency_budget,
        },
        "version_startup_control_ms": {
            **summarize(control),
            "samples": [round(value, 3) for value in control],
        },
        "shim_overhead_ms": {
            **summarize(overhead),
            "samples": [round(value, 3) for value in overhead],
            "budget": overhead_budget,
            "passed": complete and statistics.median(overhead) < overhead_budget,
        },
        "peak_rss_bytes": {
            "maximum": peak_rss,
            "budget": rss_budget,
            "passed": bool(rss) and peak_rss < rss_budget,
        },
    }


def self_check() -> int:
    # The slow-runner medians differ by 3 ms, but the median paired difference is 0.5 ms.
    slow_shim = [3.5] * 8 + [7.0] * 3 + [8.5] * 8 + [12.5]
    slow_control = [3.0] * 8 + [4.0] * 3 + [8.0] * 8 + [12.0]
    cases = [
        ("slow runner", slow_shim, slow_control, (True, True, True)),
        ("overhead regression", [7.0] * 20, [4.0] * 20, (True, False, True)),
        ("absolute regression", [11.0] * 20, [10.5] * 20, (False, True, True)),
        ("incomplete run", [7.0] * 19, [6.5] * 20, (False, False, True)),
    ]
    failures = 0
    for name, shim, control, expected in cases:
        result = gate(shim, control, [4 * 1024 * 1024] * len(shim), 20)
        actual = (
            result["initialize_latency_ms"]["passed"],
            result["shim_overhead_ms"]["passed"],
            result["peak_rss_bytes"]["passed"],
        )
        if actual == expected:
            print(f"{name}: OK")
        else:
            print(f"{name}: expected {expected}, got {actual}", file=sys.stderr)
            failures += 1
    return int(failures > 0)


def measure_version_baseline(launcher: Path, timeout: float) -> float:
    started = time.perf_counter_ns()
    process = subprocess.Popen(
        [str(launcher), "--version"],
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
    parser.add_argument("binary", type=Path, nargs="?", help="built asuite executable")
    parser.add_argument("tool", nargs="?", help="installed tool id with a captured snapshot")
    parser.add_argument("--iterations", type=int, default=30)
    parser.add_argument("--timeout", type=float, default=5.0)
    parser.add_argument("--output", type=Path, help="write the JSON report to this path")
    parser.add_argument("--self-check", action="store_true", help="check the benchmark gate without a binary")
    args = parser.parse_args()

    if args.self_check:
        return self_check()
    if args.binary is None or args.tool is None:
        parser.error("binary and tool are required for a benchmark run")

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

    latencies = []
    baseline_latencies = []
    rss_samples = []
    tools_list_latencies = []
    footprints = []
    report = {
        "launcher": "bin/asuite",
        "tool": args.tool,
        "snapshot": str(snapshot_path.relative_to(suite_path)),
        "backend_spawns": 0,
        "platform": platform.platform(),
        "iterations_requested": args.iterations,
        "startup_profile_us": {},
    }

    def update_gate() -> None:
        report.update(gate(latencies, baseline_latencies, rss_samples, args.iterations))
        report["tools_list_latency_ms"] = summarize(tools_list_latencies)
        if footprints:
            # Recorded, not gated: macOS only (#162).
            report["handshake_footprint_bytes"] = {
                "median": int(statistics.median(footprints)),
                "maximum": max(footprints),
                "source": "footprint after initialize, notifications/initialized and tools/list",
            }
        report["peak_rss_bytes"]["source"] = (
            "VmHWM after initialize" if platform.system() == "Linux" else "child rusage at exit"
        )

    def write_report(*, emit: bool = False) -> None:
        rendered = json.dumps(report, indent=2) + "\n"
        if emit:
            print(rendered, end="")
        if args.output:
            args.output.write_text(rendered)

    for iteration in range(args.iterations):
        try:
            baseline_latencies.append(measure_version_baseline(launcher, args.timeout))
            elapsed, rss, tools_list_ms, footprint = measure(launcher, args.tool, args.timeout)
            if marker.exists():
                raise RuntimeError(f"backend started during a handshake-only benchmark: {marker}")
            latencies.append(elapsed)
            rss_samples.append(rss)
            tools_list_latencies.append(tools_list_ms)
            if footprint is not None:
                footprints.append(footprint)
            report["last_completed_iteration"] = iteration + 1
            update_gate()
            write_report()
        except Exception as error:
            update_gate()
            report["error"] = f"{type(error).__name__}: {error}"
            write_report()
            print(report["error"], file=sys.stderr)
            return 1

    try:
        report["startup_profile_us"] = profile_startup(launcher, args.tool, args.timeout)
    except Exception as error:
        report["profile_error"] = f"{type(error).__name__}: {error}"
    write_report(emit=True)
    passed = all(
        report[metric]["passed"]
        for metric in ("initialize_latency_ms", "shim_overhead_ms", "peak_rss_bytes")
    )
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
