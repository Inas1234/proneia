# Prometheus

Run-ahead coding agent in Rust. Read `docs/architecture.md` first; the original spec is `docs/spec.md`.

- Workspace crates live in `crates/`; all depend only on `prometheus-protocol` except `prometheus-cli`.
- `prometheus-protocol` is the shared contract: additive changes only.
- Test one crate with its own target dir: `CARGO_TARGET_DIR=target/<name> cargo test -p <crate>`.
- Claude subscription: `prometheus login claude-oauth` runs Prometheus's own OAuth flow (`crates/prometheus-models/src/claude_oauth.rs`), reusing Claude Code's OAuth client id; `claude-oauth:<model>` then calls the Messages API with those tokens. The `claude-code` provider still goes through the official Claude Code CLI (`claude -p`).
