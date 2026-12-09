#!/usr/bin/env python3
"""py-lint: an example Prometheus plugin in one file of plain Python (3.7+).

It adds a read-only `lint` step type whose output goes back to the model,
and a `/lint` slash command. No SDK and no dependencies: the whole plugin
protocol is newline-delimited JSON-RPC 2.0 on stdin/stdout.

Use it in a chain:

    {"id": "s3", "do": "lint", "paths": ["src"], "expect": {"exit": 0}}

Configure it in `.prometheus/config.toml`:

    [[plugins]]
    name = "py-lint"
    command = "python"
    args = ["examples/plugins/py-lint/py_lint.py"]
    env = { PY_LINT_MAX_LINE = "100" }
"""

import json
import os
import sys

PROTOCOL = 1
SKIP_DIRS = {".git", ".hg", ".svn", "node_modules", "target", "dist", "build", ".prometheus",
             "__pycache__", ".venv", "venv", ".mypy_cache", ".pytest_cache", ".tox"}
TEXT_EXTS = {".py", ".pyi", ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".json", ".toml",
             ".yaml", ".yml", ".md", ".txt", ".go", ".java", ".c", ".h", ".cpp", ".hpp", ".cs",
             ".rb", ".sh", ".css", ".scss", ".html", ".sql", ".kt", ".swift", ".lua", ".ini", ".cfg"}
MAX_BYTES = 1_000_000
MAX_ISSUES_SHOWN = 200

workspace = os.getcwd()
settings = {}


# ------------------------------------------------------------------ protocol

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def log(level, message):
    send({"jsonrpc": "2.0", "method": "log", "params": {"level": level, "message": message}})


class RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


# --------------------------------------------------------------------- lint

def max_line():
    value = settings.get("max_line") or os.environ.get("PY_LINT_MAX_LINE") or 120
    try:
        return int(value)
    except (TypeError, ValueError):
        return 120


def iter_files(paths):
    for p in paths:
        full = p if os.path.isabs(p) else os.path.join(workspace, p)
        if os.path.isfile(full):
            yield full
        elif os.path.isdir(full):
            for root, dirs, files in os.walk(full):
                dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
                for name in sorted(files):
                    if os.path.splitext(name)[1].lower() in TEXT_EXTS:
                        yield os.path.join(root, name)
        else:
            yield full  # reported as missing below


def rel(path):
    r = os.path.relpath(path, workspace)
    return (path if r.startswith("..") else r).replace(os.sep, "/")


def lint_file(path, limit):
    """Return a list of (line, col, code, message)."""
    if not os.path.exists(path):
        return [(0, 0, "E902", "no such file")]
    try:
        if os.path.getsize(path) > MAX_BYTES:
            return []
        with open(path, "rb") as f:
            raw = f.read()
    except OSError as e:
        return [(0, 0, "E902", "cannot read: %s" % e.strerror)]
    if b"\0" in raw:
        return []  # binary
    text = raw.decode("utf-8", errors="replace")
    issues = []
    lines = text.split("\n")
    for i, line in enumerate(lines, 1):
        line = line.rstrip("\r")
        if line != line.rstrip():
            issues.append((i, len(line.rstrip()) + 1, "W291", "trailing whitespace"))
        if len(line) > limit:
            issues.append((i, limit + 1, "E501", "line too long (%d > %d)" % (len(line), limit)))
        indent = line[: len(line) - len(line.lstrip())]
        if " " in indent and "\t" in indent:
            issues.append((i, 1, "E101", "indentation mixes tabs and spaces"))
        if line.startswith(("<<<<<<< ", ">>>>>>> ")) or line == "=======":
            issues.append((i, 1, "E100", "merge conflict marker"))
    if text and not text.endswith("\n"):
        issues.append((len(lines), 1, "W292", "no newline at end of file"))
    ext = os.path.splitext(path)[1].lower()
    if ext == ".py":
        try:
            compile(text, path, "exec", dont_inherit=True)
        except SyntaxError as e:
            issues.append((e.lineno or 0, e.offset or 0, "E999", "SyntaxError: %s" % e.msg))
    elif ext == ".json":
        try:
            json.loads(text.lstrip("﻿"))
        except ValueError as e:
            issues.append((getattr(e, "lineno", 0), getattr(e, "colno", 0), "E900", "invalid JSON: %s" % getattr(e, "msg", e)))
    return sorted(issues)


def lint(paths):
    """Lint `paths`; return (report text, exit code)."""
    limit = max_line()
    files = 0
    out = []
    total = 0
    for path in iter_files(paths or ["."]):
        files += 1
        for line, col, code, message in lint_file(path, limit):
            total += 1
            if total <= MAX_ISSUES_SHOWN:
                out.append("%s:%d:%d: %s %s" % (rel(path), line, col, code, message))
    if total > MAX_ISSUES_SHOWN:
        out.append("... %d more issues not shown" % (total - MAX_ISSUES_SHOWN))
    if total:
        out.append("%d issue%s in %d file%s checked" % (total, "" if total == 1 else "s", files, "" if files == 1 else "s"))
        return "\n".join(out), 1
    return "clean: %d file%s checked" % (files, "" if files == 1 else "s"), 0


def paths_from_args(args):
    paths = args.get("paths")
    if isinstance(paths, str):
        paths = [paths]
    if not isinstance(paths, list):
        paths = []
    if isinstance(args.get("path"), str):
        paths.append(args["path"])
    return [p for p in paths if isinstance(p, str)]


# ------------------------------------------------------------------ methods

def initialize(params):
    global workspace, settings
    workspace = params.get("workspace") or workspace
    settings = params.get("config") or {}
    log("info", "py-lint ready in %s (max line %d)" % (workspace, max_line()))
    return {
        "name": "py-lint",
        "version": "0.1.0",
        "protocol": PROTOCOL,
        "tools": [{
            "name": "lint",
            "description": "Lint files or directories (trailing whitespace, long lines, tabs, conflict markers, "
                           "Python syntax, JSON validity). Exit 0 when clean.",
            "args_schema": {
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "path": {"type": "string"},
                },
            },
            "side_effect": "readonly",
            "observe": True,
        }],
        "predicates": [],
        "commands": [{"name": "lint", "description": "Lint paths (default: the workspace)"}],
        "system_prompt": 'Use {"do": "lint", "paths": [...], "expect": {"exit": 0}} after editing to check style '
                         "and syntax; its report lists `path:line:col: CODE message`.",
        "events": [],
        "hooks": [],
    }


def run_tool(params):
    if params.get("tool") != "lint":
        raise RpcError(-32602, "unknown tool %r" % params.get("tool"))
    output, code = lint(paths_from_args(params.get("args") or {}))
    return {"output": output, "exit_code": code}


def run_command(params):
    if params.get("name") != "lint":
        raise RpcError(-32602, "unknown command %r" % params.get("name"))
    output, _ = lint((params.get("args") or "").split())
    return {"output": output}


METHODS = {
    "initialize": initialize,
    "run_tool": run_tool,
    "run_command": run_command,
    "shutdown": lambda params: None,
}


def main():
    # The protocol is UTF-8 whatever the platform's default encoding is.
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError as e:
            send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "invalid JSON: %s" % e}})
            continue
        method, msg_id = msg.get("method"), msg.get("id")
        if method is None:
            continue  # a response; we never send requests
        handler = METHODS.get(method)
        if msg_id is None:
            continue  # notifications (`event`) are not subscribed to
        if handler is None:
            send({"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32601, "message": "unknown method %s" % method}})
            continue
        try:
            send({"jsonrpc": "2.0", "id": msg_id, "result": handler(msg.get("params") or {})})
        except RpcError as e:
            send({"jsonrpc": "2.0", "id": msg_id, "error": {"code": e.code, "message": str(e)}})
        except Exception as e:  # a bug in a handler must not kill the plugin
            sys.stderr.write("py-lint: %s failed: %r\n" % (method, e))
            send({"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32000, "message": str(e)}})


if __name__ == "__main__":
    main()
