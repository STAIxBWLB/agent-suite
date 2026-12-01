#!/usr/bin/env python3
"""Replay MCP transcript responses from a local JSON fixture."""

import json
import os
import sys
from pathlib import Path

default_path = Path(__file__).with_name("server.json")
fixture = json.loads(default_path.read_text())
case_path = os.environ.get("ASUITE_TRANSCRIPT_CASE_CONFIG")
if case_path:
    fixture.update(json.loads(Path(case_path).read_text()))
expected = list(fixture.get("expected", []))
tools = fixture.get("tools", [])
server_info = fixture["serverInfo"]


def pop_expected(request_id):
    for index, message in enumerate(expected):
        if message.get("id") == request_id:
            return expected.pop(index)
    return None


for raw_line in sys.stdin.buffer:
    try:
        request = json.loads(raw_line)
    except (json.JSONDecodeError, UnicodeDecodeError):
        response = pop_expected(None)
        if response is not None:
            print(json.dumps(response, separators=(",", ":")), flush=True)
        continue

    method = request.get("method")
    if "id" not in request:
        continue
    request_id = request.get("id")
    if not isinstance(request_id, (str, int)) or isinstance(request_id, bool):
        request_id = None

    recorded = pop_expected(request_id)
    if recorded is not None:
        print(json.dumps(recorded, separators=(",", ":")), flush=True)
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
    print(json.dumps(message, separators=(",", ":")), flush=True)
