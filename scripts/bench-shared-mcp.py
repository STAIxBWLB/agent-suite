#!/usr/bin/env python3
"""Verify shared MCP sessions and report RSS for concurrent shims plus their backend.

A prepared fixture can be measured directly, or staged using the integration test:
cargo test -p suite-cli --test shared_mcp -- --nocapture
"""

import argparse
import fcntl
import json
import os
from pathlib import Path
import selectors
import socket
import stat
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
CASES = ROOT / "vendor/mcp-stdio/fixtures/v1/socket/two-sessions.json"
# A stateless cache hit needs a clientCapabilities object.
META = {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}}
TIMEOUT = 12


class Client:
    def __init__(self, binary, tool, cwd, env, mode):
        self.mode = mode
        self.next_id = 0
        self.output = b""
        self.diagnostic = None
        self.process = subprocess.Popen(
            [str(binary), "mcp-shim", tool], cwd=cwd, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )

    def send(self, method, params=None, notification=False):
        self.next_id += 1
        frame = {"jsonrpc": "2.0", "method": method}
        if not notification:
            frame["id"] = self.next_id
        if params is not None:
            frame["params"] = params
        self.process.stdin.write((json.dumps(frame) + "\n").encode())
        self.process.stdin.flush()
        return self.next_id

    def read(self, request_id):
        deadline = time.monotonic() + TIMEOUT
        with selectors.DefaultSelector() as selector:
            selector.register(self.process.stdout, selectors.EVENT_READ)
            while b"\n" not in self.output:
                remain = deadline - time.monotonic()
                if remain <= 0 or not selector.select(remain):
                    raise RuntimeError(f"shim {self.process.pid} timed out on request {request_id}")
                data = os.read(self.process.stdout.fileno(), 65536)
                if not data:
                    self.process.wait(timeout=1)
                    diagnostic = self.process.stderr.read().decode(errors="replace").strip()
                    raise RuntimeError(f"shim {self.process.pid} closed: {diagnostic}")
                self.output += data
        line, self.output = self.output.split(b"\n", 1)
        frame = json.loads(line)
        if frame.get("id") != request_id or "result" not in frame:
            raise RuntimeError(f"unexpected response to {request_id}: {frame}")
        return frame["result"]

    def initialize(self):
        if self.mode == "legacy":
            result = self.read(self.send("initialize", {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "shared-benchmark", "version": "1"},
            }))
            assert result["protocolVersion"] == "2025-11-25", result
            self.send("notifications/initialized", notification=True)
        else:
            result = self.read(self.send("server/discover", {"_meta": META}))
            assert "2026-07-28" in result["supportedVersions"], result

    def tool_description(self):
        params = {"_meta": META} if self.mode == "stateless" else {}
        return self.read(self.send("tools/list", params))["tools"][0]["description"]

    def context_request(self):
        params = {"name": "context", "arguments": {}}
        if self.mode == "stateless":
            params["_meta"] = META
        return self.send("tools/call", params)

    def context_response(self, request_id):
        return json.loads(self.read(request_id)["content"][0]["text"])

    def close(self):
        if self.diagnostic is not None:
            return self.diagnostic
        self.process.stdin.close()
        try:
            self.process.wait(timeout=TIMEOUT)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        finally:
            self.process.stdout.close()
            self.diagnostic = self.process.stderr.read().decode(errors="replace").strip()
            self.process.stderr.close()
        return self.diagnostic


def memory_sample(pids):
    output = subprocess.check_output(
        ["ps", "-o", "pid=,rss=", "-p", ",".join(str(pid) for pid in sorted(pids))],
        text=True,
    )
    observed = {int(pid): int(rss) * 1024 for pid, rss in map(str.split, output.splitlines())}
    if observed.keys() != pids or any(rss <= 0 for rss in observed.values()):
        raise RuntimeError("RSS sample did not contain all live shim and backend processes")
    return observed


def client_env(case):
    env = dict(os.environ)
    env.pop("UNSET", None)
    env.update(case["env"])
    env["NOT_ALLOWLISTED"] = "must-not-reach-hello"
    return env


def benchmark(binary, directories, cases, count, socket_path, test_fallback):
    clients = []
    backend_ids = set()
    try:
        for index in range(count):
            case_index = index % len(cases)
            case = cases[case_index]
            client = Client(binary, "shared-fixture", directories[case_index], client_env(case), case["mode"])
            clients.append(client)
            client.initialize()
        requests = [client.context_request() for client in clients]
        for index, (client, request) in enumerate(zip(clients, requests)):
            case_index = index % len(cases)
            result = client.context_response(request)
            if result["shared"] is not True:
                raise RuntimeError(f"shim fell back unexpectedly: {result}; {client.close()}")
            assert result["cwd"] == str(directories[case_index]), result
            assert result["env"] == cases[case_index]["env"], result
            backend_ids.add(result["pid"])
        shim_ids = {client.process.pid for client in clients}
        assert len(shim_ids) == count and len(backend_ids) == 1, backend_ids
        assert backend_ids.isdisjoint(shim_ids), backend_ids
        backend_id = next(iter(backend_ids))
        peak = max((memory_sample(shim_ids | backend_ids) for _ in range(3)), key=lambda sample: sum(sample.values()))
        assert stat.S_IMODE(socket_path.stat().st_mode) == 0o600
        if test_fallback:
            for directory, case in zip(directories, cases):
                verify_hello_fallback(binary, directory, case, socket_path)
        return {
            "shim_count": count,
            "backend_count": len(backend_ids),
            "peak_sampled_combined_rss_bytes": sum(peak.values()),
            "backend_rss_bytes": peak[backend_id],
            "combined_shim_rss_bytes": sum(peak[pid] for pid in shim_ids),
        }
    finally:
        try:
            if backend_ids:
                clients[0].read(clients[0].send("fixture/stop"))
        finally:
            for client in clients:
                client.close()


def verify_hello_fallback(binary, cwd, case, socket_path):
    marker = socket_path.with_suffix(".sock.hello-mode")
    try:
        for mode in ("reject", "eof"):
            marker.write_text(mode)
            client = Client(binary, "shared-fixture", cwd, client_env(case), case["mode"])
            try:
                client.initialize()
                # The snapshot answers with the stdio schema the fallback backend
                # serves, before any backend starts.
                assert client.tool_description() == "stdio"
                assert subprocess.run(["pgrep", "-P", str(client.process.pid)]).returncode == 1
                result = client.context_response(client.context_request())
                assert result["shared"] is False, result
                assert result["cwd"] == str(cwd) and result["env"] == case["env"], result
            finally:
                diagnostic = client.close()
            assert "serving this session with a stdio backend" in diagnostic, diagnostic
            if mode == "reject":
                assert "Socket hello version differs from unreleased" in diagnostic, diagnostic
    finally:
        marker.unlink(missing_ok=True)


def verify_fallback(binary, cwd, case, suite):
    socket_path = suite / "run/mcp/shared-fixture/1.0.0.sock"
    deadline = time.monotonic() + TIMEOUT
    # A sentinel left by an earlier case is a regular file, not a socket.
    while socket_path.exists() and not socket_path.is_file():
        if time.monotonic() >= deadline:
            raise RuntimeError("shared fixture backend did not remove its socket")
        time.sleep(0.01)
    socket_path.write_text("non-socket sentinel\n")
    for tool in ("plain-fixture", "shared-fixture"):
        client = Client(binary, tool, cwd, client_env(case), case["mode"])
        try:
            client.initialize()
            assert client.tool_description() == "stdio"
            assert subprocess.run(["pgrep", "-P", str(client.process.pid)]).returncode == 1
            result = client.context_response(client.context_request())
            assert result["shared"] is False, result
            assert result["cwd"] == str(cwd) and result["env"] == case["env"], result
        finally:
            client.close()
    assert socket_path.read_text() == "non-socket sentinel\n"


def wait_for_idle_exit(socket_path, pid):
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        result = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True)
        # A detached backend can remain as a zombie until its adopter reaps it.
        exited = not result.stdout.strip() or result.stdout.strip().startswith("Z")
        if exited and not socket_path.exists():
            return
        time.sleep(0.025)
    raise RuntimeError(f"backend {pid} did not exit and remove its socket after the last session closed")


def assert_starter_lease_released(lease):
    try:
        descriptor = lease.open("rb")
    except FileNotFoundError:
        return
    with descriptor:
        try:
            fcntl.flock(descriptor, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise AssertionError(f"the shared backend still holds the exited shim's lease {lease}") from error


def verify_version_lifetime(binary, cwd, case, suite):
    def start():
        env = client_env(case)
        env["ASUITE_FIXTURE_IDLE_SECONDS"] = str(idle_timeout)
        client = Client(binary, "shared-fixture", cwd, env, case["mode"])
        clients.append(client)
        client.initialize()
        return client

    def context(client):
        result = client.context_response(client.context_request())
        assert result["shared"] is True, (result, client.close())
        return result

    clients = []
    idle_timeout = 1.0
    sockets = suite
    for name in ("run", "mcp", "shared-fixture"):
        sockets /= name
        sockets.mkdir(mode=0o700, exist_ok=True)
    old_path = sockets / "1.0.0.sock"
    marker = old_path.with_suffix(".sock.hello-mode")
    marker.write_text("exit-once")
    try:
        first = start()
        old = context(first)
        exited_pid = int(marker.with_suffix(".exited-pid").read_text())
        assert old["pid"] != exited_pid, "the shim must retry against a new shared backend"
        assert not marker.exists()

        last = start()
        assert old["version"] == "1.0.0" and context(last) == old, old
        assert old_path.is_socket()

        catalog = suite / "catalog.toml"
        catalog.write_text(catalog.read_text().replace('pin = "1.0.0"', 'pin = "2.0.0"', 1))
        update = subprocess.run(
            [str(binary), "update", "shared-fixture"], capture_output=True, text=True,
        )
        if update.returncode:
            raise RuntimeError(f"asuite update shared-fixture failed ({update.returncode}): {update.stderr.strip()}")
        assert context(first) == old
        assert context(last) == old

        new = start()
        current = context(new)
        current_path = sockets / "2.0.0.sock"
        assert current["version"] == "2.0.0" and current["pid"] != old["pid"], current
        assert current_path.is_socket() and old_path.is_socket()
        lease = suite / "leases" / "shared-fixture" / "1.0.0" / str(first.process.pid)
        assert lease.exists(), "the starting shim must have obtained a lease"
        diagnostic = first.close()
        assert first.process.returncode == 0, diagnostic
        assert "serving this session with a stdio backend" not in diagnostic, diagnostic
        assert old_path.is_socket() and context(last) == old
        assert_starter_lease_released(lease)
        time.sleep(idle_timeout * 2)
        assert old_path.is_socket() and context(last) == old
        last.close()
        wait_for_idle_exit(old_path, old["pid"])
        assert current_path.is_socket() and context(new) == current
        new.close()
        wait_for_idle_exit(current_path, current["pid"])
    finally:
        for client in clients:
            client.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda path: Path(path).resolve())
    parser.add_argument("--clients", type=int, default=50)
    parser.add_argument("--fallback", action="store_true")
    parser.add_argument("--lifetime", action="store_true")
    args = parser.parse_args()
    cases = json.loads(CASES.read_text())
    if args.clients < len(cases):
        parser.error("client count must include every transcript case")
    suite = Path(os.environ["AGENT_SUITE_HOME"])
    if args.fallback:
        runtime = suite
        for name in ("run", "mcp", "shared-fixture"):
            runtime /= name
            runtime.mkdir(mode=0o700, exist_ok=True)
        # A closed listener leaves a socket inode, unlike the sentinel used for fallback.
        with socket.socket(socket.AF_UNIX) as stale:
            stale_path = runtime / "1.0.0.sock"
            stale.bind(str(stale_path))
            stale_path.chmod(0o600)
    with tempfile.TemporaryDirectory(dir=suite.parent) as tmp:
        root = Path(tmp).resolve()
        directories = [root / case["cwd"].lstrip("/") for case in cases]
        for directory in directories:
            directory.mkdir()
        if args.lifetime:
            verify_version_lifetime(args.binary, directories[0], cases[0], suite)
            print("Shared hello retry, starter lease release, and AC4 version lifetime passed")
            return
        socket_path = suite / "run/mcp/shared-fixture/1.0.0.sock"
        report = benchmark(args.binary, directories, cases, args.clients, socket_path, args.fallback)
        if args.fallback:
            for directory, case in zip(directories, cases):
                verify_fallback(args.binary, directory, case, suite)
            report["u3_fallback_disabled_and_unreachable"] = "passed"
            report["u3_fallback_hello_rejected_and_eof"] = "passed"
    print(json.dumps(report, sort_keys=True))


if __name__ == "__main__":
    main()
