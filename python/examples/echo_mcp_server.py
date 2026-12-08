"""Minimal stdio MCP server (stdlib only) — used by the test-suite and as a template.

Configure in settings.json:
  "mcp_servers": {"demo": {"command": "python3", "args": ["python/examples/echo_mcp_server.py"]}}
"""
import json
import sys

TOOLS = [
    {"name": "echo", "description": "Echo back the given text",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "add", "description": "Add two numbers",
     "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}},
]


def reply(id_, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": id_, "result": result}) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    msg = json.loads(line)
    method, id_ = msg.get("method"), msg.get("id")
    if id_ is None:
        continue  # notification
    if method == "initialize":
        reply(id_, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "echo", "version": "0.1"}})
    elif method == "tools/list":
        reply(id_, {"tools": TOOLS})
    elif method == "tools/call":
        p = msg["params"]
        args = p.get("arguments", {})
        text = args.get("text", "") if p["name"] == "echo" else str(args.get("a", 0) + args.get("b", 0))
        reply(id_, {"content": [{"type": "text", "text": text}], "isError": False})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": id_, "error": {"code": -32601, "message": "not found"}}) + "\n")
        sys.stdout.flush()
