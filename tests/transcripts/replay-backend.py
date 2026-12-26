#!/usr/bin/env python3
"""Replay MCP transcript responses from a local JSON fixture."""

import argparse
import json
import os
import socket
import sys
import time
from pathlib import Path

def replay(reader, writer, case_path):
    def write(message):
        writer.write((json.dumps(message, separators=(",", ":")) + "\n").encode())
        writer.flush()

    default_path = Path(__file__).with_name("server.json")
    fixture = json.loads(default_path.read_text())
    if case_path:
        fixture.update(json.loads(Path(case_path).read_text()))
    time.sleep(fixture.get("startDelay", 0))
    expected = list(fixture.get("expected", []))
    tools = fixture.get("tools", [])
    server_info = fixture["serverInfo"]


    def pop_expected(request_id):
        for index, message in enumerate(expected):
            if message.get("id") == request_id:
                return expected.pop(index)
        return None

    for raw_line in reader:
        try:
            request = json.loads(raw_line)
        except (json.JSONDecodeError, UnicodeDecodeError):
            if "stall" in fixture:
                Path(case_path).with_suffix(".stalled").touch()
                # Ends with the test, which removes this file.
                deadline = time.monotonic() + fixture["stall"]
                while Path(__file__).exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                os._exit(0)
            response = pop_expected(None)
            if response is not None:
                write(response)
            continue

        method = request.get("method")
        if "id" not in request:
            continue
        request_id = request.get("id")
        if not isinstance(request_id, (str, int)) or isinstance(request_id, bool):
            request_id = None

        recorded = pop_expected(request_id)
        if recorded is not None:
            write(recorded)
            continue

        params = request.get("params", {})
        protocol = params.get("protocolVersion") if isinstance(params, dict) else None
        if method == "initialize" and protocol in {
            "2024-11-05",
            "2025-03-26",
            "2025-06-18",
            "2025-11-25",
        }:
            result = dict(fixture["initialize"])
            result["protocolVersion"] = protocol
            message = {"jsonrpc": "2.0", "id": request_id, "result": result}
        elif method == "server/discover":
            metadata = params.get("_meta", {}) if isinstance(params, dict) else {}
            discovery_protocol = metadata.get("protocolVersion", metadata.get("io.modelcontextprotocol/protocolVersion"))
            capabilities = metadata.get(
                "clientCapabilities",
                metadata.get("io.modelcontextprotocol/clientCapabilities"),
            )
            if discovery_protocol == "2026-07-28" and isinstance(capabilities, dict):
                message = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": fixture["serverDiscover"],
                }
            else:
                message = pop_expected(request_id)
        elif method == "tools/list" and isinstance(params, dict) and "_meta" in params:
            metadata = params["_meta"]
            stateless_protocol = metadata.get(
                "protocolVersion",
                metadata.get("io.modelcontextprotocol/protocolVersion"),
            )
            capabilities = metadata.get(
                "clientCapabilities",
                metadata.get("io.modelcontextprotocol/clientCapabilities"),
            )
            if stateless_protocol == "2026-07-28" and isinstance(capabilities, dict):
                message = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": fixture["statelessTools"],
                }
            else:
                message = pop_expected(request_id)
        elif method == "tools/list":
            message = {
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {"tools": tools},
            }
        else:
            message = pop_expected(request_id)
            if message is None and method == "ping":
                message = {"jsonrpc": "2.0", "id": request_id, "result": {}}
            if message is None:
                message = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32601, "message": "Method not found"},
                }
        write(message)


def listen(path, timeout):
    metadata = json.loads(Path(__file__).with_name("server.json").read_text())
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(path))
        path.chmod(0o600)
        listener.listen()
        listener.settimeout(min(timeout, 1))
        try:
            while True:
                connection, _ = listener.accept()
                with connection, connection.makefile("rb") as reader, connection.makefile("wb") as writer:
                    frame = reader.readline()
                    if not frame:
                        continue
                    hello = json.loads(frame)
                    assert hello["v"] == 1
                    assert hello["tool"] == metadata["tool"]
                    assert hello["version"] == metadata["version"]
                    assert hello["env"].keys() <= set(metadata["env"])
                    assert ("PATH" in hello["env"]) == ("PATH" in metadata["env"])
                    case = Path(hello["cwd"]) / "case.json"
                    try:
                        case.lstat()
                    except FileNotFoundError:
                        # Install captures the default handshake without a recorded case.
                        case = None
                    else:
                        case.with_suffix(".shared").touch()
                    replay(reader, writer, case)
        except socket.timeout:
            pass
        finally:
            path.unlink()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["mcp"])
    parser.add_argument("--listen", type=Path)
    parser.add_argument("--idle-exit-ms", type=int)
    args = parser.parse_args()
    if args.listen:
        listen(args.listen, args.idle_exit_ms / 1000)
    else:
        replay(sys.stdin.buffer, sys.stdout.buffer, os.environ.get("ASUITE_TRANSCRIPT_CASE_CONFIG"))
