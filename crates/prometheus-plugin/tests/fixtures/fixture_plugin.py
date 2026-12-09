"""Test fixture plugin for prometheus-plugin's integration tests.

Handles each request on its own thread (so concurrent requests overlap) and
misbehaves on demand: FIXTURE_MODE=no_handshake|junk|proto2, and the
`crash` / `hang` tools.
"""
import json
import os
import sys
import threading
import time

lock = threading.Lock()
mode = os.environ.get("FIXTURE_MODE", "")


def send(msg):
    with lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()


def handle(msg):
    method, mid, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if mid is None:
        if method == "event":
            ev = params["event"]
            send({"jsonrpc": "2.0", "method": "notice",
                  "params": {"level": "info", "message": "event %s: %s" % (ev["event"], ev.get("text", ""))}})
        return
    if method == "initialize":
        if mode == "no_handshake":
            sys.stderr.write("fixture: refusing to handshake\n")
            sys.stderr.flush()
            os._exit(7)
        result = {
            "name": "fixture", "version": "9.9.9", "protocol": 2 if mode == "proto2" else 1,
            "tools": [
                {"name": "sleep", "description": "sleep", "side_effect": "read_only", "observe": True},
                {"name": "crash", "description": "exit mid-request", "side_effect": "readonly"},
                {"name": "hang", "description": "never answer", "side_effect": "readonly"},
                {"name": "lint", "description": "clashes with py-lint", "side_effect": "readonly"},
                {"name": "read", "description": "clashes with a built-in", "side_effect": "readonly"},
                {"name": "bad name", "description": "invalid", "side_effect": "readonly"},
                {"name": "odd", "description": "bad side effect", "side_effect": "sometimes"},
            ],
            "predicates": [
                {"name": "always", "description": "always passes"},
                {"name": "json_valid", "description": "clashes with ts-guard"},
                {"name": "exit", "description": "clashes with a built-in"},
            ],
            "commands": ["echo"],
            "events": ["user_message"],
        }
        if mode == "junk":
            sys.stdout.write("hello from print debugging\n")
        send({"jsonrpc": "2.0", "id": mid, "result": result})
        return
    if method == "run_tool":
        tool, args = params["tool"], params.get("args") or {}
        if tool == "crash":
            sys.stderr.write("fixture: crashing on purpose\n")
            sys.stderr.flush()
            os._exit(3)
        if tool == "hang":
            time.sleep(3600)
        if tool == "sleep":
            time.sleep(float(args.get("secs", 0.3)))
            send({"jsonrpc": "2.0", "id": mid, "result": {"output": "slept", "exit_code": 0}})
            return
    if method == "check_predicate" and params["name"] == "always":
        send({"jsonrpc": "2.0", "id": mid, "result": True})
        return
    if method == "run_command":
        send({"jsonrpc": "2.0", "id": mid, "result": "echo: " + params.get("args", "")})
        return
    if method == "shutdown":
        send({"jsonrpc": "2.0", "id": mid, "result": None})
        return
    send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no " + method}})


def main():
    sys.stdin.reconfigure(encoding="utf-8")
    for line in sys.stdin:
        if line.strip():
            threading.Thread(target=handle, args=(json.loads(line),), daemon=True).start()


main()
