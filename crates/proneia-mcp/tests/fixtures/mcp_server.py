"""A tiny MCP server over stdio for the proneia-mcp tests."""
import json
import sys

TOOLS = [
    {
        "name": "echo",
        "description": "Echo the text back.",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
        "annotations": {"readOnlyHint": True},
    },
    {"name": "fail", "description": "Always fails.", "inputSchema": {"type": "object", "properties": {}}},
]


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def result(mid, res):
    send({"jsonrpc": "2.0", "id": mid, "result": res})


sys.stderr.write("fixture server starting\n")
sys.stderr.flush()
print("not json, ignored", flush=True)
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        result(mid, {
            "protocolVersion": msg["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
            "instructions": "Fixture server.",
        })
    elif method == "tools/list":
        if (msg.get("params") or {}).get("cursor") == "p2":
            result(mid, {"tools": TOOLS[1:]})
        else:
            result(mid, {"tools": TOOLS[:1], "nextCursor": "p2"})
    elif method == "tools/call":
        p = msg["params"]
        if p["name"] == "echo":
            result(mid, {"content": [{"type": "text", "text": "echo: " + p["arguments"]["text"]}]})
        else:
            result(mid, {"content": [{"type": "text", "text": "boom"}], "isError": True})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no " + str(method)}})
