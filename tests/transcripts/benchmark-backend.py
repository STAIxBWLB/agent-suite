#!/usr/bin/env python3
"""Inert MCP server used only by the local shim benchmark fixture."""

import json
import os
import sys
from pathlib import Path

marker = os.environ.get("ASUITE_BENCH_BACKEND_MARKER")
if marker:
    Path(marker).write_text("backend started\n")

for line in sys.stdin:
    try:
        request = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = request.get("method")
    request_id = request.get("id")
    if request_id is None:
        continue
    if method == "initialize":
        result = {
            "protocolVersion": request.get("params", {}).get("protocolVersion"),
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": "fixture", "version": "1.0.0"},
        }
    elif method == "server/discover":
        result = {
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {"listChanged": False}},
            "ttlMs": 0,
            "cacheScope": "private",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fixture", "version": "1.0.0"}},
        }
    elif method in {"tools/list", "skills/list", "resources/list", "resources/templates/list"}:
        result = {"tools": []} if method == "tools/list" else {"resources": []}
    elif method == "ping":
        result = {}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}, separators=(",", ":")), flush=True)
