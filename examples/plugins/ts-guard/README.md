# ts-guard

An example Prometheus plugin written with `@prometheus-agent/sdk`.

- **`before_chain` guard.** It blocks any chain that edits, writes, or names
  in a shell command a protected path, before anything runs. Reads are
  allowed unless `guardReads` is set. The block reason goes back to the
  model, and a warning notice appears in the UI. The plugin is
  `failClosed`: if it crashes, chains are blocked rather than run unchecked.
- **`json_valid` predicate.** With `true`, the step's output (or, for
  `edit`/`write`, its file) must parse as JSON. With `false`, it must not.
  With `"path"`, that file must parse.
- **`/guard` command.** Lists the protected patterns.

```sh
(cd ../../../sdk/typescript && npm install && npm run build)
npm install && npm run build
```

```toml
# .prometheus/config.toml
[[plugins]]
name = "ts-guard"
command = "node"
args = ["examples/plugins/ts-guard/dist/index.js"]
env = { TS_GUARD_PROTECTED = ".env,.env.*,secrets/**,infra/prod/**" }
```

Patterns use gitignore-style globs. A pattern without `/` matches at any
depth (`.env` matches `config/.env`). `dir/**` matches the directory and
everything under it. The defaults are `.env`, `.env.*`, `*.pem`, `*.key`,
`secrets/**`, `.git/**` and `.prometheus/config.toml`. Settings come from
the `initialize` config (`protected`, `guardReads`) or from the env vars
`TS_GUARD_PROTECTED` and `TS_GUARD_READS=1`.

Example step: `{"id": "s3", "do": "write", "path": "package.json", "content": "…", "expect": {"json_valid": true}}`.
