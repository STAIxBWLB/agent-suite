#!/usr/bin/env python3
"""Offline fixture backend for the version-bound shared MCP transport."""

import argparse
import json
import os
from pathlib import Path
import socketserver
import sys
import threading
import time


INFO = {"name": "fixture", "version": "FIXTURE_PACKAGE_VERSION"}
STAT = "io.modelcontextprotocol/"


def reply(request, context):
    method = request.get("method")
    if request.get("id") is None:
        return None
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": INFO,
        }
    elif method == "server/discover":
        result = {
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {"listChanged": False}},
            "ttlMs": 0,
            "cacheScope": "private",
            "_meta": {STAT + "serverInfo": INFO},
        }
    elif method == "tools/list" and context["shared"] and os.environ.get("ASUITE_FIXTURE_SOCKET_TOOLS_ERROR"):
        return {"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "fixture"}}
    elif method == "tools/list":
        # Like vmem, the socket serves a schema that differs from stdio.
        transport = "socket" if context["shared"] else "stdio"
        if context["shared"] and os.environ.get("ASUITE_FIXTURE_PER_PROCESS"):
            transport += f"-{os.getpid()}"
        result = {"tools": [{"name": "context", "description": transport, "inputSchema": {"type": "object"}}]}
    elif method == "skills/list":
        result = {"skills": []}
    elif method in ("resources/list", "resources/templates/list"):
        result = {"resources": []} if method == "resources/list" else {"resourceTemplates": []}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": json.dumps(context)}]}
    else:
        result = {}
    return {"jsonrpc": "2.0", "id": request["id"], "result": result}


def exchange(source, sink, context, stop=None):
    for line in source:
        request = json.loads(line)
        response = reply(request, context)
        if response is not None:
            sink.write((json.dumps(response) + "\n").encode())
            sink.flush()
        if stop and request.get("method") == "fixture/stop":
            stop()
            return


class Session(socketserver.StreamRequestHandler):
    def handle(self):
        raw = self.rfile.readline()
        if not raw:
            return
        mode_path = Path(str(self.server.server_address) + ".hello-mode")
        if mode_path.exists():
            mode = mode_path.read_text()
            if mode == "exit-once":
                mode_path.unlink()
                mode_path.with_suffix(".exited-pid").write_text(str(os.getpid()))
                self.server.shutdown()
                # Keep the connection open until the listener path is gone so
                # the shim sees EOF only after the backend begins exiting.
                self.server.socket_removed.wait()
                return
            if mode == "reject":
                error = {"jsonrpc": "2.0", "id": None, "error": {
                    "code": -32600, "message": "Socket hello version differs from unreleased.",
                }}
                self.wfile.write((json.dumps(error) + "\n").encode())
                self.wfile.flush()
            return
        hello = json.loads(raw)
        assert set(hello) == {"v", "tool", "version", "cwd", "env", "pid"}
        assert hello["v"] == 1 and hello["tool"] == "FIXTURE_TOOL_ID" and hello["version"] == INFO["version"]
        assert Path(hello["cwd"]).is_absolute()
        assert isinstance(hello["env"], dict) and all(type(value) is str for value in hello["env"].values())
        assert type(hello["pid"]) is int and hello["pid"] > 0
        context = dict(cwd=hello["cwd"], env=hello["env"], pid=os.getpid(), shared=True, version=INFO["version"])
        exchange(self.rfile, self.wfile, context, self.server.shutdown)


class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

    def __init__(self, path, timeout):
        super().__init__(path, Session)
        self.timeout = 0.1
        self.idle_timeout = min(timeout, float(os.environ.get("ASUITE_FIXTURE_IDLE_SECONDS", "5")))
        self.last_idle = time.monotonic()
        self.active = 0
        self.lock = threading.Lock()
        self.stopping = threading.Event()
        self.socket_removed = threading.Event()

    def process_request(self, request, address):
        with self.lock:
            self.active += 1
        super().process_request(request, address)

    def process_request_thread(self, request, address):
        try:
            super().process_request_thread(request, address)
        finally:
            with self.lock:
                self.active -= 1
                self.last_idle = time.monotonic()

    def run(self):
        while not self.stopping.is_set():
            self.handle_request()
            with self.lock:
                if not self.active and time.monotonic() - self.last_idle >= self.idle_timeout:
                    return

    def shutdown(self):
        self.stopping.set()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["mcp"])
    parser.add_argument("--listen")
    parser.add_argument("--idle-exit-ms", type=int)
    args = parser.parse_args()
    if args.listen is None:
        env = {key: os.environ[key] for key in ["FIXTURE"] if key in os.environ}
        exchange(sys.stdin.buffer, sys.stdout.buffer, dict(cwd=os.getcwd(), env=env, pid=os.getpid(), shared=False, version=INFO["version"]))
        return
    if os.environ.get("ASUITE_FIXTURE_NO_LISTEN"):
        sys.exit("fixture: socket listener disabled")
    assert args.idle_exit_ms is not None and args.idle_exit_ms > 0
    server = Server(args.listen, args.idle_exit_ms / 1000)
    try:
        server.run()
    finally:
        server.server_close()
        Path(args.listen).unlink(missing_ok=True)
        server.socket_removed.set()


if __name__ == "__main__":
    main()
