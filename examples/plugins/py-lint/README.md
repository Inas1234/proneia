# py-lint

An example Prometheus plugin in one file of plain Python 3.7+, with no SDK
and no dependencies. It speaks the JSON-RPC protocol directly.

It adds a read-only `lint` step type whose report goes back to the model,
and a `/lint` command. The checks are: trailing whitespace (W291), long
lines (E501), mixed tab and space indentation (E101), merge conflict
markers (E100), a missing final newline (W292), Python syntax errors (E999)
and invalid JSON (E900). The tool exits 0 when everything is clean and 1
otherwise.

```toml
# .prometheus/config.toml
[[plugins]]
name = "py-lint"
command = "python"          # or python3
args = ["examples/plugins/py-lint/py_lint.py"]
env = { PY_LINT_MAX_LINE = "100" }
```

In a chain:

```json
{"id": "s3", "do": "lint", "paths": ["src", "setup.py"], "expect": {"exit": 0}}
```

Try it by hand:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"workspace":".","config":{}}}' | python py_lint.py
```
