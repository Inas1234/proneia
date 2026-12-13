//! `claude-code:<model>`: the user's Claude subscription, through the official
//! Claude Code CLI used as a plain model.
//!
//! Proneia never handles a Claude credential. It starts the user's own
//! signed-in `claude` binary in its documented non-interactive mode and lets
//! the CLI make the model calls with its own login:
//!
//! ```text
//! claude -p --input-format stream-json --output-format stream-json --verbose
//!        --include-partial-messages --model <model> --tools ""
//!        --system-prompt-file <tmp> --json-schema <response schema>
//!        --setting-sources "" --strict-mcp-config --mcp-config {"mcpServers":{}}
//!        --no-session-persistence --safe-mode --disable-slash-commands
//! ```
//!
//! * One process per adapter stays alive across calls, so the conversation and
//!   its prompt cache live in a single Claude Code session. Each call sends only
//!   the log messages the session has not seen yet. If the log was rewritten
//!   (e.g. observation masking), the system prompt or schema changed, or a turn
//!   was cancelled or failed, the process is restarted and the earlier log is
//!   replayed as a transcript inside the first user message.
//! * `--tools ""` removes every built-in tool; `--json-schema` makes the CLI add
//!   a `StructuredOutput` tool and keep asking until the model calls it (tier
//!   Schema). The schema is the chain schema plus an optional `reply` string,
//!   with `steps` no longer required: the model answers in prose by filling
//!   `reply` and leaving `steps` out.
//! * `--safe-mode` keeps the user's CLAUDE.md, auto-memory, hooks, plugins,
//!   skills and MCP servers out; `--setting-sources ""`, `--strict-mcp-config`
//!   with an empty `--mcp-config` and `--disable-slash-commands` repeat that for
//!   CLIs that predate safe mode. `--bare` is not used: it disables
//!   subscription login.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use proneia_protocol::config::ProviderConfig;
use proneia_protocol::{
    Image, Message, MessageContent, ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse,
    Role, StreamSink, Tier, Usage,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::auth::{
    CLAUDE_INSTALL_HINT, CLAUDE_LOGIN_EXPIRED_HINT, CLAUDE_LOGIN_HINT, claude_command,
};

/// Schema field holding a prose answer (a question or a final answer).
pub const REPLY_FIELD: &str = "reply";

/// Appended to the system prompt so the model knows about `reply`.
const ANSWER_FORMAT_NOTE: &str = "\n\n# Answer format\nAnswer by calling the StructuredOutput tool exactly once. \
To act, put a chain in `steps` (with optional `note` and `atomic`). Only when you must ask the user something, or \
give a final answer in prose, leave `steps` out and write the text in `reply`. Never fill both.";

/// Env vars that mark a process as part of a running Claude Code session. A
/// parent Claude Code (or Claude desktop) sets them; a nested `claude` that
/// inherits them would think it is that session's child, and
/// `CLAUDE_CODE_SIMPLE` would even switch it to `--bare`, which cannot use a
/// subscription. Everything else, `ANTHROPIC_*` included, is passed through.
pub(crate) const HOST_SESSION_ENV: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SIMPLE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_AGENT_SDK_VERSION",
    "CLAUDE_AGENT_SDK_MCP_NO_PREFIX",
];

/// Isolation flags an older CLI may not know; dropped (with a warning) if
/// the CLI rejects them.
const OPTIONAL_FLAGS: &[&str] = &["--safe-mode", "--disable-slash-commands"];

pub fn build(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    Ok(Arc::new(ClaudeCodeAdapter::new(model, cfg)?))
}

/// See the module docs.
pub struct ClaudeCodeAdapter {
    model: String,
    program: PathBuf,
    context_window: u32,
    session: Mutex<Option<Session>>,
    /// Optional flags the installed CLI rejected.
    dropped_flags: StdMutex<Vec<&'static str>>,
    /// The `model` of the CLI's latest `system`/`init` event.
    init_model: StdMutex<Option<String>>,
    /// `CLAUDE_CODE_EFFORT_LEVEL` for the CLI; `None` leaves its default.
    effort: Option<&'static str>,
}

impl ClaudeCodeAdapter {
    pub fn new(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Self> {
        let model = model.trim();
        anyhow::ensure!(
            !model.is_empty(),
            "claude-code needs a model, e.g. `claude-code:opus`"
        );
        Ok(Self {
            model: model.to_string(),
            program: claude_command(cfg.command.as_deref()),
            context_window: cfg
                .context_window
                .unwrap_or_else(|| default_context_window(model)),
            session: Mutex::new(None),
            dropped_flags: StdMutex::new(Vec::new()),
            init_model: StdMutex::new(None),
            effort: match crate::thinking::thinking_options("claude-code", model)
                .resolve(cfg.thinking.unwrap_or_default())
            {
                proneia_protocol::config::ThinkingEffort::Auto | proneia_protocol::config::ThinkingEffort::Off => None,
                e => Some(e.label()),
            },
        })
    }

    /// Stops the background `claude` process, if any. The next call starts a
    /// new one.
    pub async fn shutdown(&self) {
        self.session.lock().await.take();
    }

    fn cli_args(&self, prompt_file: &Path, schema: &Value) -> Vec<String> {
        let mut args: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--model",
            &self.model,
            "--tools",
            "",
            "--system-prompt-file",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(prompt_file.to_string_lossy().into_owned());
        args.push("--json-schema".into());
        args.push(schema.to_string());
        for a in [
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
        ] {
            args.push(a.into());
        }
        args.push("--no-session-persistence".into());
        let dropped = self
            .dropped_flags
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default();
        args.extend(
            OPTIONAL_FLAGS
                .iter()
                .filter(|f| !dropped.contains(f))
                .map(|f| f.to_string()),
        );
        args
    }

    async fn spawn(&self, system: &str, schema: &Value, key: u64) -> Result<Session, ModelError> {
        let prompt_file = TempFile::create(system)
            .map_err(|e| ModelError::Other(format!("writing system prompt: {e}")))?;
        let mut cmd = Command::new(&self.program);
        cmd.args(self.cli_args(prompt_file.path(), schema))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for v in HOST_SESSION_ENV {
            cmd.env_remove(v);
        }
        if let Some(e) = self.effort {
            cmd.env("CLAUDE_CODE_EFFORT_LEVEL", e);
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ModelError::Auth(format!(
                    "Claude Code CLI `{}` not found. {CLAUDE_INSTALL_HINT}",
                    self.program.display()
                ))
            } else {
                ModelError::Other(format!("starting `{}`: {e}", self.program.display()))
            }
        })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(ModelError::Other("claude CLI started without pipes".into()));
        };
        let stderr_buf = Arc::new(StdMutex::new(String::new()));
        tokio::spawn(collect_stderr(stderr, stderr_buf.clone()));
        Ok(Session {
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            stderr: stderr_buf,
            key,
            sent: Vec::new(),
            busy: false,
            _prompt_file: prompt_file,
        })
    }

    /// If the CLI died because it rejected an optional flag, remembers to drop
    /// that flag and returns true.
    fn drop_rejected_flag(&self, stderr: &str) -> bool {
        let Some(flag) = OPTIONAL_FLAGS
            .iter()
            .find(|f| stderr.contains(&format!("unknown option '{f}'")))
        else {
            return false;
        };
        let Ok(mut dropped) = self.dropped_flags.lock() else {
            return false;
        };
        if dropped.contains(flag) {
            return false;
        }
        tracing::warn!("the installed Claude Code CLI does not support {flag}; running without it");
        dropped.push(flag);
        true
    }
}

#[async_trait]
impl ModelAdapter for ClaudeCodeAdapter {
    fn id(&self) -> String {
        format!("claude-code:{}", self.model)
    }

    fn tier(&self) -> Tier {
        Tier::Schema
    }

    fn resolved_model(&self) -> Option<String> {
        self.init_model.lock().unwrap().clone()
    }

    fn supports_prompt_cache(&self) -> bool {
        true
    }

    fn context_window(&self) -> u32 {
        self.context_window
    }

    async fn complete(
        &self,
        req: ModelRequest<'_>,
        sink: &dyn StreamSink,
    ) -> Result<ModelResponse, ModelError> {
        let schema = response_schema(req.chain_schema);
        let system = format!("{}{ANSWER_FORMAT_NOTE}", req.system);
        let key = {
            let mut h = DefaultHasher::new();
            system.hash(&mut h);
            schema.to_string().hash(&mut h);
            h.finish()
        };
        let prints: Vec<u64> = req.log.iter().map(fingerprint).collect();

        let mut guard = self.session.lock().await;
        let reuse = match guard.as_mut() {
            Some(s) => s.delta_start(key, &prints, req.log),
            None => None,
        };
        let mut text = match reuse {
            Some(start) => render_messages(&req.log[start..]),
            None => {
                guard.take();
                render_fresh(req.log)?
            }
        };
        if text.trim().is_empty() {
            text = "(continue)".into();
        }

        let mut attempts = 0;
        loop {
            attempts += 1;
            if guard.is_none() {
                *guard = Some(self.spawn(&system, &schema, key).await?);
            }
            let Some(session) = guard.as_mut() else {
                continue;
            };
            session.busy = true;
            let line = json!({"type": "user", "message": {"role": "user", "content": text}})
                .to_string()
                + "\n";
            let wrote = async {
                session.stdin.write_all(line.as_bytes()).await?;
                session.stdin.flush().await
            }
            .await;
            let turn = match wrote {
                Ok(()) => run_turn(&mut session.stdout, sink).await,
                Err(_) => Err(TurnError::Exited),
            };
            match turn {
                Ok(outcome) => {
                    if let Some(m) = &outcome.init_model {
                        *self.init_model.lock().unwrap() = Some(m.clone());
                    }
                    let res = outcome.into_response();
                    if res.is_ok() {
                        session.busy = false;
                        session.sent = prints;
                    } else {
                        // The CLI session now holds a half-finished exchange.
                        guard.take();
                    }
                    return res;
                }
                Err(err) => {
                    let stderr = session.stderr_text().await;
                    let status = session.child.try_wait().ok().flatten();
                    guard.take();
                    if attempts < 4 && self.drop_rejected_flag(&stderr) {
                        continue;
                    }
                    return Err(exit_error(err, &stderr, status));
                }
            }
        }
    }
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr: Arc<StdMutex<String>>,
    /// Hash of the system prompt and schema the process was started with.
    key: u64,
    /// Fingerprints of the log messages already in the CLI session.
    sent: Vec<u64>,
    /// A turn was started and not finished (the caller cancelled it).
    busy: bool,
    _prompt_file: TempFile,
}

impl Session {
    /// Index of the first log message to send, if this session can continue
    /// the conversation: same system and schema, the log still starts with
    /// what was sent, and what follows is our reply and then user messages.
    fn delta_start(&mut self, key: u64, prints: &[u64], log: &[Message]) -> Option<usize> {
        if self.busy || self.key != key || !matches!(self.child.try_wait(), Ok(None)) {
            return None;
        }
        let n = self.sent.len();
        if n == 0 || prints.len() <= n || prints[..n] != self.sent[..] {
            return None;
        }
        let tail = &log[n..];
        let first_user = tail.iter().position(|m| m.role == Role::User)?;
        if tail[first_user..].iter().any(|m| m.role != Role::User) {
            return None;
        }
        Some(n + first_user)
    }

    async fn stderr_text(&self) -> String {
        // Give the reader task a moment to drain the pipe after an exit.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        self.stderr.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

async fn collect_stderr(mut stderr: tokio::process::ChildStderr, buf: Arc<StdMutex<String>>) {
    let mut chunk = [0u8; 4096];
    while let Ok(n) = stderr.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        if let Ok(mut b) = buf.lock() {
            b.push_str(&String::from_utf8_lossy(&chunk[..n]));
            if b.len() > 16_384 {
                let cut = b.len() - 8_192;
                let cut = (cut..b.len())
                    .find(|i| b.is_char_boundary(*i))
                    .unwrap_or(b.len());
                b.drain(..cut);
            }
        }
    }
}

/// A file deleted on drop (the system prompt, passed by path because Windows
/// command lines are capped at 32K characters and `.cmd` shims cannot carry
/// newlines).
struct TempFile(PathBuf);

impl TempFile {
    fn create(contents: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "proneia-system-{}.md",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&path, contents)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn fingerprint(m: &Message) -> u64 {
    let mut h = DefaultHasher::new();
    serde_json::to_string(m).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// The chain schema plus an optional prose `reply`; `steps` is no longer
/// required so the model can answer with `reply` alone.
pub fn response_schema(chain_schema: &Value) -> Value {
    let mut s = chain_schema.clone();
    if let Some(obj) = s.as_object_mut() {
        if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
            props.insert(
                REPLY_FIELD.into(),
                json!({
                    "type": "string",
                    "description": "Prose for the user, used instead of `steps` only to ask a question or give a final answer. Leave out when sending steps."
                }),
            );
        }
        obj.insert("required".into(), json!([]));
        obj.insert(
            "description".into(),
            json!("Either a chain (`steps`, optional `note`/`atomic`) or a prose `reply` to the user, never both."),
        );
    }
    s
}

fn render_content(c: &MessageContent) -> String {
    match c {
        MessageContent::Text { text } => text.clone(),
        MessageContent::ChainCall { input, .. } => serde_json::to_string(input).unwrap_or_default(),
        MessageContent::ChainResult { text, images, .. } if !images.is_empty() => format!(
            "{text}\n{}",
            Image::text_note(images, "the Claude Code route takes text only")
        ),
        MessageContent::ChainResult { text, .. } => text.clone(),
    }
}

/// Several log messages as one user turn.
fn render_messages(msgs: &[Message]) -> String {
    msgs.iter()
        .map(|m| render_content(&m.content))
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The first user turn of a new CLI session: earlier messages (if any) as a
/// transcript, then the trailing user messages.
fn render_fresh(log: &[Message]) -> Result<String, ModelError> {
    let k = log
        .iter()
        .rposition(|m| m.role != Role::User)
        .map(|i| i + 1)
        .unwrap_or(0);
    if k == log.len() && !log.is_empty() {
        return Err(ModelError::Other(
            "the log ends with an assistant message; nothing to send".into(),
        ));
    }
    let current = render_messages(&log[k..]);
    if k == 0 {
        return Ok(current);
    }
    let mut out = String::from(
        "<conversation_so_far>\nThe model session was restarted, so the conversation up to now is replayed here. \
Your own earlier answers appear under [assistant].\n",
    );
    for m in &log[..k] {
        let who = match (m.role, &m.content) {
            (Role::Assistant, _) => "[assistant]",
            (Role::User, MessageContent::ChainResult { .. }) => "[chain result]",
            (Role::User, _) => "[user]",
        };
        out.push_str(&format!("\n{who}\n{}\n", render_content(&m.content)));
    }
    out.push_str("</conversation_so_far>\n\n");
    out.push_str(&current);
    Ok(out)
}

fn default_context_window(model: &str) -> u32 {
    let m = model.to_ascii_lowercase();
    let old = [
        "claude-3",
        "-4-5",
        "-4-1",
        "-4-0",
        "opus-4-2",
        "sonnet-4-2",
        "haiku-4",
    ]
    .iter()
    .any(|p| m.contains(p));
    if old { 200_000 } else { 1_000_000 }
}

// ---------------------------------------------------------------------------
// One turn of the stream-json protocol
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum TurnError {
    /// stdout closed before a `result` event.
    Exited,
}

#[derive(Debug, Default)]
struct TurnOutcome {
    subtype: String,
    is_error: bool,
    result_text: String,
    structured: Option<Value>,
    usage: Usage,
    stop_reason: Option<String>,
    terminal_reason: Option<String>,
    api_status: Option<u64>,
    /// `error` of an assistant event (`authentication_failed`, `rate_limit`, ...).
    error_kind: Option<String>,
    error_text: Option<String>,
    /// `model` of the `system`/`init` event.
    init_model: Option<String>,
}

/// Reads events until the turn's `result`, streaming text, thinking and the
/// growing `reply` to `sink`.
async fn run_turn<R: AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
    sink: &dyn StreamSink,
) -> Result<TurnOutcome, TurnError> {
    let mut out = TurnOutcome::default();
    let mut structured_block: Option<u64> = None;
    let mut reply = ReplyStreamer::default();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) | Err(_) => return Err(TurnError::Exited),
        };
        let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else {
            if !line.trim().is_empty() {
                tracing::debug!("claude CLI: {line}");
            }
            continue;
        };
        if ev.get("parent_tool_use_id").is_some_and(|p| !p.is_null()) {
            continue;
        }
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "stream_event" => {
                let e = &ev["event"];
                match e.get("type").and_then(Value::as_str).unwrap_or("") {
                    "content_block_start" => {
                        let b = &e["content_block"];
                        let is_so = b["type"] == "tool_use" && b["name"] == "StructuredOutput";
                        structured_block = if is_so {
                            e["index"].as_u64()
                        } else {
                            structured_block
                        };
                        if is_so {
                            reply = ReplyStreamer::default();
                        }
                    }
                    "content_block_delta" => {
                        let d = &e["delta"];
                        match d.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text_delta" => sink.text_delta(d["text"].as_str().unwrap_or("")),
                            "thinking_delta" => {
                                sink.thinking_delta(d["thinking"].as_str().unwrap_or(""))
                            }
                            "input_json_delta" if e["index"].as_u64() == structured_block => {
                                if let Some(new) =
                                    reply.push(d["partial_json"].as_str().unwrap_or(""))
                                {
                                    sink.text_delta(&new);
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            "rate_limit_event" => {
                let limits = crate::limits::from_rate_limit_event(&ev["rate_limit_info"]);
                if !limits.is_empty() {
                    sink.usage_limits(&limits);
                }
            }
            "assistant" => {
                let content = ev["message"]["content"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if let Some(kind) = ev.get("error").and_then(Value::as_str) {
                    out.error_kind = Some(kind.to_string());
                    let text: Vec<&str> =
                        content.iter().filter_map(|b| b["text"].as_str()).collect();
                    out.error_text = Some(text.join("\n")).filter(|t| !t.is_empty());
                }
                for b in &content {
                    if b["type"] == "tool_use" && b["name"] == "StructuredOutput" {
                        out.structured = Some(b["input"].clone());
                    }
                }
            }
            "system" => match ev.get("subtype").and_then(Value::as_str).unwrap_or("") {
                "init" => {
                    if let Some(m) = ev.get("model").and_then(Value::as_str) {
                        out.init_model = Some(m.to_string());
                    }
                    let src = ev
                        .get("apiKeySource")
                        .and_then(Value::as_str)
                        .unwrap_or("none");
                    if src != "none" {
                        tracing::warn!(
                            "Claude Code is using an API key ({src}), so these calls are billed to that key, not to a Claude subscription"
                        );
                    }
                }
                "api_retry" => tracing::warn!(
                    "Claude Code is retrying a model call ({} {}, attempt {} of {})",
                    ev["error_status"],
                    ev["error"].as_str().unwrap_or("error"),
                    ev["attempt"],
                    ev["max_retries"]
                ),
                _ => {}
            },
            "result" => {
                out.subtype = ev["subtype"].as_str().unwrap_or("").to_string();
                out.is_error = ev["is_error"].as_bool().unwrap_or(false);
                out.result_text = ev["result"].as_str().unwrap_or("").to_string();
                if let Some(s) = ev.get("structured_output").filter(|s| !s.is_null()) {
                    out.structured = Some(s.clone());
                }
                out.stop_reason = ev["stop_reason"].as_str().map(str::to_string);
                out.terminal_reason = ev["terminal_reason"].as_str().map(str::to_string);
                out.api_status = ev["api_error_status"].as_u64();
                let u = &ev["usage"];
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                out.usage = Usage {
                    input_tokens: n("input_tokens"),
                    cached_input_tokens: n("cache_read_input_tokens"),
                    cache_write_tokens: n("cache_creation_input_tokens"),
                    output_tokens: n("output_tokens"),
                    cost_usd: None,
                };
                return Ok(out);
            }
            _ => {}
        }
    }
}

impl TurnOutcome {
    fn into_response(self) -> Result<ModelResponse, ModelError> {
        if self.is_error || self.subtype != "success" {
            return Err(self.error());
        }
        let output = self
            .structured
            .and_then(output_from_structured)
            .unwrap_or_else(|| ModelOutput::Text {
                text: self.result_text.clone(),
            });
        if matches!(&output, ModelOutput::Text { text } if text.trim().is_empty()) {
            return Err(ModelError::BadResponse(
                "Claude Code returned an empty answer".into(),
            ));
        }
        Ok(ModelResponse {
            output,
            usage: self.usage,
            stop_reason: self.stop_reason,
        })
    }

    fn error(&self) -> ModelError {
        let text = self
            .error_text
            .clone()
            .or_else(|| Some(self.result_text.clone()).filter(|t| !t.trim().is_empty()))
            .unwrap_or_else(|| format!("Claude Code turn ended with `{}`", self.subtype));
        let lower = text.to_lowercase();
        if is_expired_login(&lower) {
            return ModelError::Auth(format!("{CLAUDE_LOGIN_EXPIRED_HINT}. The CLI said: {text}"));
        }
        if self.terminal_reason.as_deref() == Some("prompt_too_long")
            || lower.contains("prompt is too long")
        {
            return ModelError::ContextOverflow(text);
        }
        match self.error_kind.as_deref() {
            Some(
                "authentication_failed"
                | "oauth_org_not_allowed"
                | "account_on_hold"
                | "verification_required"
                | "cloud_credential_error",
            ) => return ModelError::Auth(format!("{text} ({CLAUDE_LOGIN_HINT})")),
            Some("billing_error") => return ModelError::Auth(text),
            Some("rate_limit") => {
                return ModelError::RateLimited {
                    retry_after_secs: reset_after_secs(&text),
                };
            }
            Some("overloaded" | "server_error") => return ModelError::Overloaded(text),
            Some("max_output_tokens") => return ModelError::OutputLimit(text),
            _ => {}
        }
        match self.api_status {
            Some(401 | 403) => return ModelError::Auth(format!("{text} ({CLAUDE_LOGIN_HINT})")),
            Some(429) => {
                return ModelError::RateLimited {
                    retry_after_secs: reset_after_secs(&text),
                };
            }
            Some(500..=599) => return ModelError::Overloaded(text),
            _ => {}
        }
        if self.subtype == "error_max_structured_output_retries" {
            return ModelError::BadResponse(format!(
                "the model did not answer in the chain schema: {text}"
            ));
        }
        if lower.contains("not logged in")
            || lower.contains("/login")
            || lower.contains("invalid api key")
        {
            return ModelError::Auth(format!("{text} ({CLAUDE_LOGIN_HINT})"));
        }
        if lower.contains("usage limit")
            || lower.contains("hit your limit")
            || lower.contains("rate limit")
        {
            return ModelError::RateLimited {
                retry_after_secs: reset_after_secs(&text),
            };
        }
        ModelError::Other(text)
    }
}

/// Maps the model's StructuredOutput input to a response. A chain becomes
/// its JSON text (tier Schema); a `reply` becomes prose.
fn output_from_structured(v: Value) -> Option<ModelOutput> {
    let Value::Object(mut m) = v else {
        return Some(ModelOutput::Text {
            text: v.to_string(),
        });
    };
    let reply = m
        .remove(REPLY_FIELD)
        .and_then(|r| r.as_str().map(str::to_string))
        .filter(|r| !r.trim().is_empty());
    let has_steps = m
        .get("steps")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if has_steps {
        return Some(ModelOutput::Text {
            text: Value::Object(m).to_string(),
        });
    }
    if let Some(text) = reply {
        return Some(ModelOutput::Text { text });
    }
    // `steps: []` or an empty object: pass it on and let validation complain.
    m.contains_key("steps").then(|| ModelOutput::Text {
        text: Value::Object(m).to_string(),
    })
}

/// Seconds until a usage limit resets, from the `...|<unix time>` suffix the
/// CLI has used for subscription limits.
fn reset_after_secs(text: &str) -> Option<u64> {
    let (_, tail) = text.rsplit_once('|')?;
    let digits: String = tail
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let at: i64 = digits.parse().ok()?;
    let now = crate::auth::now_unix();
    (at > now).then(|| (at - now) as u64)
}

fn exit_error(
    err: TurnError,
    stderr: &str,
    status: Option<std::process::ExitStatus>,
) -> ModelError {
    let TurnError::Exited = err;
    let msg = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    let lower = stderr.to_lowercase();
    if is_expired_login(&lower) {
        return ModelError::Auth(format!("{CLAUDE_LOGIN_EXPIRED_HINT}. The CLI said: {msg}"));
    }
    if lower.contains("not logged in") || lower.contains("/login") || lower.contains("auth login") {
        return ModelError::Auth(format!("{msg} ({CLAUDE_LOGIN_HINT})"));
    }
    if lower.contains("unknown option") {
        return ModelError::Other(format!(
            "the installed Claude Code CLI is too old for Proneia ({msg}); update it with `claude update`"
        ));
    }
    let code = status
        .and_then(|s| s.code())
        .map(|c| format!(" (exit code {c})"))
        .unwrap_or_default();
    ModelError::Other(if msg.is_empty() {
        format!("the claude CLI exited unexpectedly{code}")
    } else {
        format!("the claude CLI exited{code}: {msg}")
    })
}

/// The CLI's own login failed or ran out. `claude auth status` can still
/// report `loggedIn: true` in this state.
fn is_expired_login(lower: &str) -> bool {
    lower.contains("failed to authenticate")
        || lower.contains("reached its time limit")
        || lower.contains("cannot be renewed")
}

/// A model name no API serves. Asking for it proves the login without
/// spending tokens: a working login reaches the API and gets `404
/// model_not_found`; a broken one fails with `authentication_failed` first.
pub const PROBE_MODEL: &str = "claude-proneia-auth-probe";

/// Checks that the Claude Code CLI can actually authenticate, which `claude
/// auth status` alone does not prove. Costs no tokens (see [`PROBE_MODEL`]);
/// takes about 1.5 s. `Err(ModelError::Auth)` means the user must log in.
pub async fn probe_login(command: Option<&str>) -> Result<(), ModelError> {
    let program = claude_command(command);
    let mut cmd = Command::new(&program);
    cmd.args([
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--model",
        PROBE_MODEL,
        "--tools",
        "",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        "--no-session-persistence",
        "--safe-mode",
        "--disable-slash-commands",
        "ping",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    for v in HOST_SESSION_ENV {
        cmd.env_remove(v);
    }
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ModelError::Auth(format!(
                "Claude Code CLI `{}` not found. {CLAUDE_INSTALL_HINT}",
                program.display()
            ))
        } else {
            ModelError::Other(format!("starting `{}`: {e}", program.display()))
        }
    })?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(ModelError::Other("claude CLI started without pipes".into()));
    };
    let stderr_buf = Arc::new(StdMutex::new(String::new()));
    let stderr_task = tokio::spawn(collect_stderr(stderr, stderr_buf.clone()));
    let mut lines = BufReader::new(stdout).lines();
    let sink = proneia_protocol::NullSink;
    let turn = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_turn(&mut lines, &sink),
    )
    .await;
    match turn {
        Err(_) => Err(ModelError::Network(
            "the login probe timed out after 60s".into(),
        )),
        Ok(Err(err)) => {
            let status = child.wait().await.ok();
            let _ = stderr_task.await;
            let stderr = stderr_buf.lock().map(|s| s.clone()).unwrap_or_default();
            Err(exit_error(err, &stderr, status))
        }
        Ok(Ok(outcome)) => probe_verdict(&outcome),
    }
}

fn probe_verdict(outcome: &TurnOutcome) -> Result<(), ModelError> {
    let reached_api =
        outcome.error_kind.as_deref() == Some("model_not_found") || outcome.api_status == Some(404);
    if !outcome.is_error || reached_api {
        return Ok(());
    }
    Err(outcome.error())
}

/// Pulls the `reply` string out of a StructuredOutput input while it streams,
/// so a question to the user appears as it is written.
#[derive(Debug, Default)]
struct ReplyStreamer {
    buf: String,
    emitted: usize,
    done: bool,
}

impl ReplyStreamer {
    fn push(&mut self, fragment: &str) -> Option<String> {
        if self.done {
            return None;
        }
        self.buf.push_str(fragment);
        let start = reply_value_start(&self.buf)?;
        let (decoded, closed) = decode_partial_json_string(&self.buf[start..]);
        self.done = closed;
        (decoded.len() > self.emitted).then(|| {
            let new = decoded[self.emitted..].to_string();
            self.emitted = decoded.len();
            new
        })
    }
}

/// Byte index just past the opening quote of the `"reply"` value, once known.
fn reply_value_start(buf: &str) -> Option<usize> {
    let key = format!("\"{REPLY_FIELD}\"");
    let mut from = 0;
    while let Some(i) = buf[from..].find(&key) {
        let at = from + i;
        from = at + key.len();
        if at > 0 && buf.as_bytes()[at - 1] == b'\\' {
            continue;
        }
        // `"reply"` may also be a plain value (`"do": "reply"`); only a key
        // followed by a string value counts. An empty rest means "wait".
        let rest = buf[from..].trim_start();
        let Some(rest) = rest.strip_prefix(':').map(str::trim_start) else {
            if rest.is_empty() {
                return None;
            }
            continue;
        };
        match rest.strip_prefix('"') {
            Some(after) => return Some(buf.len() - after.len()),
            None if rest.is_empty() => return None,
            None => continue,
        }
    }
    None
}

/// Decodes a JSON string body up to its closing quote or the last complete
/// character. Returns the text and whether the closing quote was seen.
fn decode_partial_json_string(s: &str) -> (String, bool) {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => return (out, true),
            '\\' => {
                let rest: String = chars.clone().collect();
                let Some(e) = rest.chars().next() else { break };
                let simple = match e {
                    'n' => Some('\n'),
                    't' => Some('\t'),
                    'r' => Some('\r'),
                    'b' => Some('\u{8}'),
                    'f' => Some('\u{c}'),
                    '/' => Some('/'),
                    '\\' => Some('\\'),
                    '"' => Some('"'),
                    _ => None,
                };
                if let Some(ch) = simple {
                    out.push(ch);
                    chars.next();
                    continue;
                }
                if e != 'u' {
                    chars.next();
                    continue;
                }
                let Some(hi) = rest.get(1..5).and_then(|h| u32::from_str_radix(h, 16).ok()) else {
                    break;
                };
                if (0xD800..0xDC00).contains(&hi) {
                    let Some(lo) = rest
                        .get(5..11)
                        .filter(|t| t.starts_with("\\u"))
                        .and_then(|t| u32::from_str_radix(&t[2..], 16).ok())
                    else {
                        break;
                    };
                    if let Some(ch) = char::from_u32(
                        0x10000 + ((hi - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF),
                    ) {
                        out.push(ch);
                    }
                    for _ in 0..11 {
                        chars.next();
                    }
                } else {
                    out.push(char::from_u32(hi).unwrap_or('\u{fffd}'));
                    for _ in 0..5 {
                        chars.next();
                    }
                }
            }
            c => out.push(c),
        }
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proneia_protocol::NullSink;
    use proneia_protocol::schema::chain_schema;

    #[derive(Default)]
    struct Rec(StdMutex<Vec<String>>, StdMutex<Vec<String>>);
    impl StreamSink for Rec {
        fn text_delta(&self, t: &str) {
            self.0.lock().unwrap().push(t.to_string());
        }
        fn thinking_delta(&self, t: &str) {
            self.1.lock().unwrap().push(t.to_string());
        }
    }

    async fn turn(fixture: &str, sink: &dyn StreamSink) -> Result<TurnOutcome, TurnError> {
        let mut lines = BufReader::new(fixture.as_bytes()).lines();
        run_turn(&mut lines, sink).await
    }

    /// Recorded from Claude Code 2.1.332 against a local mock of the Messages API.
    const CHAIN_TURN: &str = r#"{"type":"system","subtype":"init","session_id":"s","tools":["StructuredOutput"],"apiKeySource":"none","model":"claude-haiku-5-5"}
{"type":"system","subtype":"status","status":"requesting","session_id":"s"}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_mock"}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me plan."}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Planning. "}},"parent_tool_use_id":null}
not json noise
{"type":"stream_event","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"StructuredOutput","input":{}}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"note\": \"read it\", "}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"README.md\"}]}"}},"parent_tool_use_id":null}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"StructuredOutput","input":{"note":"read it","steps":[{"id":"s1","do":"read","path":"README.md"}]}}]},"parent_tool_use_id":null}
{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"Structured output provided successfully"}]},"parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":false,"result":"{\"note\":\"read it\",\"steps\":[{\"id\":\"s1\",\"do\":\"read\",\"path\":\"README.md\"}]}","structured_output":{"note":"read it","steps":[{"id":"s1","do":"read","path":"README.md"}]},"stop_reason":"tool_use","terminal_reason":"completed","usage":{"input_tokens":120,"cache_creation_input_tokens":30,"cache_read_input_tokens":50,"output_tokens":42},"total_cost_usd":0.00003}
{"type":"system","subtype":"status","status":"idle"}"#;

    #[tokio::test]
    async fn init_model_is_recorded() {
        let adapter = ClaudeCodeAdapter::new("opus", &ProviderConfig::default()).unwrap();
        assert_eq!(adapter.resolved_model(), None);
        let out = turn(CHAIN_TURN, &NullSink).await.unwrap();
        assert_eq!(out.init_model.as_deref(), Some("claude-haiku-5-5"));
        *adapter.init_model.lock().unwrap() = out.init_model.clone();
        assert_eq!(adapter.resolved_model().as_deref(), Some("claude-haiku-5-5"));
    }

    #[tokio::test]
    async fn chain_turn_maps_to_schema_text() {
        let sink = Rec::default();
        let out = turn(CHAIN_TURN, &sink).await.unwrap();
        let resp = out.into_response().unwrap();
        let ModelOutput::Text { text } = &resp.output else {
            panic!("expected text")
        };
        let v = crate::parse::extract_chain_json(text).unwrap();
        assert_eq!(v["steps"][0]["path"], "README.md");
        assert_eq!(
            resp.usage,
            Usage {
                input_tokens: 120,
                cached_input_tokens: 50,
                cache_write_tokens: 30,
                output_tokens: 42,
                cost_usd: None
            }
        );
        assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(sink.0.lock().unwrap().join(""), "Planning. ");
        assert_eq!(sink.1.lock().unwrap().join(""), "Let me plan.");
    }

    #[tokio::test]
    async fn reply_turn_is_prose_and_streams() {
        let fixture = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"StructuredOutput","input":{}}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"reply\": \"Which fi"}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"le, \\\"a\\\" or b\\u00e9?\"}"}},"parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":false,"result":"","structured_output":{"reply":"Which file, \"a\" or bé?"},"usage":{}}"#;
        let sink = Rec::default();
        let resp = turn(fixture, &sink).await.unwrap().into_response().unwrap();
        assert_eq!(
            resp.output,
            ModelOutput::Text {
                text: "Which file, \"a\" or bé?".into()
            }
        );
        assert_eq!(sink.0.lock().unwrap().join(""), "Which file, \"a\" or bé?");
    }

    #[tokio::test]
    async fn errors_map_to_model_errors() {
        let auth = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Failed to authenticate: this login reached its time limit and cannot be renewed."}]},"error":"authentication_failed","parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate","terminal_reason":"api_error","usage":{}}"#;
        let e = turn(auth, &NullSink)
            .await
            .unwrap()
            .into_response()
            .unwrap_err();
        assert!(
            matches!(&e, ModelError::Auth(m) if m.starts_with("Claude Code login expired: run `claude auth login` (or `proneia login`)")),
            "{e:?}"
        );
        // Without the error kind, the text alone is recognized.
        let bare = r#"{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate: this login reached its time limit and cannot be renewed.","usage":{}}"#;
        let e = turn(bare, &NullSink)
            .await
            .unwrap()
            .into_response()
            .unwrap_err();
        assert!(
            matches!(&e, ModelError::Auth(m) if m.starts_with(CLAUDE_LOGIN_EXPIRED_HINT)),
            "{e:?}"
        );

        let too_long = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Prompt is too long"}]},"error":"invalid_request","api_error_status":400,"parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":true,"result":"Prompt is too long","api_error_status":400,"terminal_reason":"prompt_too_long","usage":{}}"#;
        let e = turn(too_long, &NullSink)
            .await
            .unwrap()
            .into_response()
            .unwrap_err();
        assert!(matches!(e, ModelError::ContextOverflow(_)), "{e:?}");

        let limit = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Claude AI usage limit reached|99999999999"}]},"error":"rate_limit","parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":true,"result":"x","api_error_status":429,"usage":{}}"#;
        let e = turn(limit, &NullSink)
            .await
            .unwrap()
            .into_response()
            .unwrap_err();
        assert!(
            matches!(
                e,
                ModelError::RateLimited {
                    retry_after_secs: Some(_)
                }
            ),
            "{e:?}"
        );

        let overloaded = r#"{"type":"result","subtype":"success","is_error":true,"result":"Overloaded","api_error_status":529,"usage":{}}"#;
        assert!(
            turn(overloaded, &NullSink)
                .await
                .unwrap()
                .into_response()
                .unwrap_err()
                .is_retryable()
        );

        let retries = r#"{"type":"result","subtype":"error_max_structured_output_retries","is_error":true,"usage":{}}"#;
        let e = turn(retries, &NullSink)
            .await
            .unwrap()
            .into_response()
            .unwrap_err();
        assert!(matches!(e, ModelError::BadResponse(_)), "{e:?}");

        assert!(matches!(
            turn("{\"type\":\"system\"}\n", &NullSink).await,
            Err(TurnError::Exited)
        ));
    }

    #[test]
    fn exit_errors() {
        let e = exit_error(
            TurnError::Exited,
            "error: unknown option '--json-schema'\n",
            None,
        );
        assert!(matches!(e, ModelError::Other(m) if m.contains("too old")));
        let e = exit_error(
            TurnError::Exited,
            "Not logged in · Please run /login\n",
            None,
        );
        assert!(matches!(e, ModelError::Auth(_)));
        let e = exit_error(
            TurnError::Exited,
            "Failed to authenticate: token revoked\n",
            None,
        );
        assert!(matches!(e, ModelError::Auth(m) if m.starts_with(CLAUDE_LOGIN_EXPIRED_HINT)));
    }

    /// Probe outputs recorded from Claude Code 2.1.332 (signed in, against a
    /// mock API; and with the owner's expired login).
    #[tokio::test]
    async fn probe_verdicts() {
        let reached = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"There's an issue with the selected model (claude-proneia-auth-probe)."}]},"error":"model_not_found","parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":true,"result":"There's an issue with the selected model","api_error_status":404,"terminal_reason":"api_error","usage":{}}"#;
        assert!(probe_verdict(&turn(reached, &NullSink).await.unwrap()).is_ok());
        let expired = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again"}]},"error":"authentication_failed","parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate","api_error_status":null,"terminal_reason":"api_error","usage":{}}"#;
        let e = probe_verdict(&turn(expired, &NullSink).await.unwrap()).unwrap_err();
        assert!(matches!(e, ModelError::Auth(m) if m.starts_with(CLAUDE_LOGIN_EXPIRED_HINT)));
        let overloaded = r#"{"type":"result","subtype":"success","is_error":true,"result":"Overloaded","api_error_status":529,"usage":{}}"#;
        assert!(matches!(
            probe_verdict(&turn(overloaded, &NullSink).await.unwrap()),
            Err(ModelError::Overloaded(_))
        ));
    }

    #[test]
    fn schema_allows_reply_without_steps() {
        let s = response_schema(&chain_schema(&[]));
        assert_eq!(s["properties"]["reply"]["type"], "string");
        assert!(s["properties"]["steps"].is_object());
        assert_eq!(s["required"], json!([]));
        assert_eq!(s["type"], "object");
    }

    #[test]
    fn structured_output_mapping() {
        let chain = output_from_structured(
            json!({"steps": [{"id": "s1", "do": "finish"}], "reply": "ignored"}),
        )
        .unwrap();
        let ModelOutput::Text { text } = chain else {
            panic!()
        };
        assert!(!text.contains("ignored") && text.contains("\"steps\""));
        assert_eq!(
            output_from_structured(json!({"reply": "Which one?"})),
            Some(ModelOutput::Text {
                text: "Which one?".into()
            })
        );
        assert_eq!(output_from_structured(json!({})), None);
    }

    #[test]
    fn transcript_replay_and_delta() {
        let log = vec![
            Message::user("fix the bug"),
            Message {
                role: Role::Assistant,
                content: MessageContent::ChainCall {
                    call_id: None,
                    input: json!({"steps": []}),
                },
            },
            Message {
                role: Role::User,
                content: MessageContent::ChainResult {
                    call_id: None,
                    text: "chain 1: surprise at s2".into(),
                    is_error: true,
                    images: Vec::new(),
                },
            },
            Message::user("also add a test"),
        ];
        let fresh = render_fresh(&log).unwrap();
        assert!(fresh.starts_with("<conversation_so_far>"));
        assert!(
            fresh.contains("[user]\nfix the bug") && fresh.contains("[assistant]\n{\"steps\":[]}")
        );
        assert!(
            fresh.ends_with("</conversation_so_far>\n\nchain 1: surprise at s2\n\nalso add a test")
        );
        assert_eq!(render_fresh(&log[..1]).unwrap(), "fix the bug");
        assert!(render_fresh(&log[..2]).is_err());
    }

    #[test]
    fn images_degrade_to_a_note_with_the_saved_path() {
        let m = Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: None,
                text: "chain c1: 1/1 steps as expected (screenshot s1)".into(),
                is_error: false,
                images: vec![Image {
                    media_type: "image/jpeg".into(),
                    data: "/9j/AAA=".into(),
                    width: 1280,
                    height: 800,
                    path: Some(".proneia/screenshots/shot-1.png".into()),
                }],
            },
        };
        let text = render_messages(&[m]);
        assert_eq!(
            text,
            "chain c1: 1/1 steps as expected (screenshot s1)\n[1 image not shown (the Claude Code route takes text only); saved at .proneia/screenshots/shot-1.png]"
        );
        assert!(!text.contains("/9j/"));
    }

    #[tokio::test]
    async fn delta_start_rules() {
        // A real child process is needed for `try_wait`; any long-lived command works.
        let program = if cfg!(windows) { "cmd" } else { "cat" };
        let mut cmd = Command::new(program);
        if cfg!(windows) {
            cmd.args(["/C", "more"]);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut s = Session {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()).lines(),
            stderr: Arc::default(),
            child,
            key: 7,
            sent: Vec::new(),
            busy: false,
            _prompt_file: TempFile::create("x").unwrap(),
        };
        let u1 = Message::user("a");
        let a1 = Message::assistant("{\"steps\":[]}");
        let u2 = Message::user("b");
        let log = vec![u1.clone(), a1.clone(), u2.clone()];
        let prints: Vec<u64> = log.iter().map(fingerprint).collect();
        assert_eq!(s.delta_start(7, &prints, &log), None, "nothing sent yet");
        s.sent = prints[..1].to_vec();
        assert_eq!(s.delta_start(7, &prints, &log), Some(2));
        assert_eq!(s.delta_start(8, &prints, &log), None, "system changed");
        let rewritten = vec![Message::user("A"), a1.clone(), u2.clone()];
        let rp: Vec<u64> = rewritten.iter().map(fingerprint).collect();
        assert_eq!(s.delta_start(7, &rp, &rewritten), None, "log rewritten");
        let odd = vec![u1, a1.clone(), u2, a1];
        let op: Vec<u64> = odd.iter().map(fingerprint).collect();
        assert_eq!(
            s.delta_start(7, &op, &odd),
            None,
            "assistant after the new user turn"
        );
        s.busy = true;
        assert_eq!(s.delta_start(7, &prints, &log), None, "cancelled turn");
    }

    #[test]
    fn partial_json_strings() {
        assert_eq!(
            decode_partial_json_string(r#"ab\"c\n"#),
            ("ab\"c\n".into(), false)
        );
        assert_eq!(decode_partial_json_string(r#"x\u00e"#), ("x".into(), false));
        assert_eq!(
            decode_partial_json_string(r#"x😀" tail"#),
            ("x😀".into(), true)
        );
        assert_eq!(
            decode_partial_json_string(r#"x\ud83d"#),
            ("x".into(), false)
        );
        let mut r = ReplyStreamer::default();
        assert_eq!(
            r.push("{\"steps\": [{\"cmd\": \"echo \\\"reply\\\"\"}], \"re"),
            None
        );
        assert_eq!(r.push("ply\" : \"Hi"), Some("Hi".into()));
        assert_eq!(r.push("\\"), None);
        assert_eq!(r.push("n!\"}"), Some("\n!".into()));
        assert_eq!(r.push("more"), None);
    }

    #[test]
    fn args_and_models() {
        let a = ClaudeCodeAdapter::new(
            "opus",
            &ProviderConfig {
                command: Some("my-claude".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(a.id(), "claude-code:opus");
        assert_eq!(a.tier(), Tier::Schema);
        assert_eq!(a.context_window(), 1_000_000);
        assert!(a.program.to_string_lossy().contains("my-claude"));
        let args = a.cli_args(Path::new("sys.md"), &json!({"type": "object"}));
        let joined = args.join(" ");
        for f in [
            "--tools",
            "--json-schema",
            "--safe-mode",
            "--strict-mcp-config",
            "--setting-sources",
            "--system-prompt-file",
        ] {
            assert!(joined.contains(f), "{f} missing");
        }
        assert!(!args.iter().any(|a| a == "--bare"));
        let tools = args.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(args[tools + 1], "");
        assert!(a.drop_rejected_flag("error: unknown option '--safe-mode'"));
        assert!(!a.drop_rejected_flag("error: unknown option '--safe-mode'"));
        assert!(
            !a.cli_args(Path::new("s"), &json!({}))
                .iter()
                .any(|x| x == "--safe-mode")
        );
        assert_eq!(default_context_window("claude-haiku-4-5"), 200_000);
        assert!(ClaudeCodeAdapter::new(" ", &ProviderConfig::default()).is_err());
    }
}
