"""Controlled MCP stdio peer for a privacy boundary test, not a production server."""
import base64
import json
import os
import sys

marker = os.environ["PRIVACY_MARKER"]
scenario = os.environ["PRIVACY_SCENARIO"]
message = os.environ["ERROR_MESSAGE_CANARY"]
data = os.environ["ERROR_DATA_CANARY"]


def send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method", "")
    if "id" not in request:
        continue
    ident = request["id"]
    params = request.get("params") or {}
    path = params.get("path", "")
    if method == "initialize":
        result = {"protocolVersion": params.get("protocolVersion", "2025-03-26"),
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "privacy-workspace-fixture", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": []}
    elif method == "workspace/metadata":
        result = {"verified": "privacy-fixture-identity", "logicalPath": path}
    elif method == "workspace/directory":
        result = {"entries": []}
    elif method == "workspace/read":
        result = {"text": "PUBLIC_EDITOR_BEFORE", "revision": "privacy-r1"} if path.endswith("privacy.txt") else {"missing": True}
    elif method == "workspace/revision":
        result = {"revision": "privacy-r1"}
    elif (method == "workspace/binary" and scenario == "read" and path.endswith("privacy.txt")) or \
         (method == "workspace/write" and scenario == "write" and path.endswith("privacy.txt")):
        with open(marker, "a", encoding="utf-8") as stream:
            stream.write(method + "\n")
        send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32603,
              "message": "controlled remote failure " + message,
              "data": {"nested": [{"detail": data}]}}})
        continue
    elif method == "workspace/binary":
        text = b"PUBLIC_EDITOR_BEFORE" if path.endswith("privacy.txt") else b""
        result = {"bytes": base64.b64encode(text).decode("ascii")}
    else:
        send({"jsonrpc": "2.0", "id": ident,
              "error": {"code": -32601, "message": "unsupported fixture method"}})
        continue
    send({"jsonrpc": "2.0", "id": ident, "result": result})
