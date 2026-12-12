//! MCP clients: JSON-RPC 2.0 over a child process's stdio (one message per
//! line) or over streamable HTTP (POST, answered with JSON or an event
//! stream).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;

use crate::clip;
use crate::config::{ServerConfig, Transport};

/// The MCP revision Proneia asks for; servers answer with the one they use.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

type Reply = Result<Value, String>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;
type Writer = Arc<tokio::sync::Mutex<Option<ChildStdin>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub enum Client {
    Stdio(StdioClient),
    Http(HttpClient),
}

impl Client {
    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        match self {
            Self::Stdio(c) => c.request(method, params, timeout).await,
            Self::Http(c) => c.request(method, params, timeout).await,
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        match self {
            Self::Stdio(c) => c.notify(method, params).await,
            Self::Http(c) => c.notify(method, params).await,
        }
    }

    /// Close stdin and wait briefly for the server to exit, then kill it;
    /// or end the HTTP session.
    pub async fn close(&self) {
        match self {
            Self::Stdio(c) => c.close().await,
            Self::Http(c) => c.close().await,
        }
    }
}

/// A server after the handshake.
pub struct Session {
    pub client: Client,
    /// Raw `tools/list` entries.
    pub tools: Vec<Value>,
    pub instructions: Option<String>,
    /// The server's own name (`serverInfo.name`).
    pub server: String,
}

/// Start or reach a server, handshake and list its tools. `log` is where a
/// stdio server's stderr goes.
pub async fn open(
    name: &str,
    cfg: &ServerConfig,
    workspace: &Path,
    log: &Path,
    timeout: Duration,
) -> Result<Session> {
    let cfg = cfg.expanded();
    let client = match cfg.transport()? {
        Transport::Stdio { command } => Client::Stdio(StdioClient::spawn(
            command, &cfg.args, &cfg.env, workspace, log,
        )?),
        Transport::Http { url } => Client::Http(HttpClient::new(url, &cfg.headers)?),
    };
    match handshake(&client, timeout).await {
        Ok((tools, instructions, server)) => Ok(Session {
            client,
            tools,
            instructions,
            server: if server.is_empty() {
                name.to_string()
            } else {
                server
            },
        }),
        Err(e) => {
            client.close().await;
            Err(e)
        }
    }
}

async fn handshake(
    client: &Client,
    timeout: Duration,
) -> Result<(Vec<Value>, Option<String>, String)> {
    let params = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {"roots": {"listChanged": false}},
        "clientInfo": {"name": "proneia", "version": env!("CARGO_PKG_VERSION")},
    });
    let init = client
        .request("initialize", params, timeout)
        .await
        .context("initialize")?;
    if let (Client::Http(h), Some(v)) =
        (client, init.get("protocolVersion").and_then(Value::as_str))
    {
        h.set_protocol(v);
    }
    client
        .notify("notifications/initialized", json!({}))
        .await
        .context("initialized")?;
    let mut tools = Vec::new();
    if init.pointer("/capabilities/tools").is_some() {
        let mut cursor: Option<String> = None;
        for _ in 0..100 {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |c| json!({"cursor": c}));
            let page = client
                .request("tools/list", params, timeout)
                .await
                .context("tools/list")?;
            if let Some(list) = page.get("tools").and_then(Value::as_array) {
                tools.extend(list.iter().cloned());
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
    }
    let instructions = init
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let server = init
        .pointer("/serverInfo/name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((tools, instructions, server))
}

fn rpc_result(m: &Value) -> Reply {
    if let Some(e) = m.get("error") {
        let msg = e.get("message").and_then(Value::as_str).unwrap_or("error");
        return Err(match e.get("code").and_then(Value::as_i64) {
            Some(c) => format!("{msg} (code {c})"),
            None => msg.to_string(),
        });
    }
    Ok(m.get("result").cloned().unwrap_or(Value::Null))
}

// ------------------------------------------------------------------ stdio

pub struct StdioClient {
    writer: Writer,
    pending: Pending,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

impl StdioClient {
    fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        workspace: &Path,
        log: &Path,
    ) -> Result<Self> {
        let program = resolve_program(command, workspace);
        let mut cmd = Command::new(&program);
        cmd.args(args)
            .envs(env)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: `npx.cmd` and friends must not flash a console.
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("could not start `{}`", program.display()))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            bail!("the server's stdio pipes are unavailable");
        };
        let writer: Writer = Arc::new(tokio::sync::Mutex::new(Some(stdin)));
        let pending: Pending = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        tokio::spawn(copy_stderr(stderr, log.to_path_buf()));
        tokio::spawn(read_loop(
            stdout,
            pending.clone(),
            writer.clone(),
            alive.clone(),
            workspace.to_path_buf(),
        ));
        Ok(Self {
            writer,
            pending,
            next_id: AtomicU64::new(1),
            alive,
            child: Mutex::new(Some(child)),
        })
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.alive.load(Ordering::SeqCst) {
            bail!("the server is not running");
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = write_line(&self.writer, &msg).await {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => bail!("the server exited"),
            Err(_) => {
                lock(&self.pending).remove(&id);
                let cancel = json!({"requestId": id, "reason": "timed out"});
                let _ = self.notify("notifications/cancelled", cancel).await;
                bail!("no answer to {method} within {}s", timeout.as_secs())
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        write_line(
            &self.writer,
            &json!({"jsonrpc": "2.0", "method": method, "params": params}),
        )
        .await
    }

    async fn close(&self) {
        self.writer.lock().await.take();
        let child = lock(&self.child).take();
        if let Some(mut c) = child
            && tokio::time::timeout(Duration::from_secs(2), c.wait())
                .await
                .is_err()
        {
            let _ = c.kill().await;
        }
    }
}

async fn write_line(writer: &Writer, msg: &Value) -> Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    let mut w = writer.lock().await;
    let stdin = w.as_mut().context("the server's input is closed")?;
    stdin
        .write_all(line.as_bytes())
        .await
        .context("writing to the server")?;
    stdin.flush().await.context("writing to the server")?;
    Ok(())
}

async fn read_loop(
    stdout: ChildStdout,
    pending: Pending,
    writer: Writer,
    alive: Arc<AtomicBool>,
    workspace: PathBuf,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // Servers may print other lines; only JSON-RPC messages count.
        let Ok(msg) = serde_json::from_slice::<Value>(buf.trim_ascii()) else {
            continue;
        };
        let msgs = match msg {
            Value::Array(a) => a,
            m => vec![m],
        };
        for m in msgs {
            handle(m, &pending, &writer, &workspace).await;
        }
    }
    alive.store(false, Ordering::SeqCst);
    let waiting: Vec<_> = lock(&pending).drain().map(|(_, tx)| tx).collect();
    for tx in waiting {
        let _ = tx.send(Err("the server exited".into()));
    }
}

async fn handle(m: Value, pending: &Pending, writer: &Writer, workspace: &Path) {
    let method = m.get("method").and_then(Value::as_str);
    let id = m.get("id").filter(|v| !v.is_null()).cloned();
    match (method, id) {
        (None, Some(id)) => {
            let tx = id.as_u64().and_then(|n| lock(pending).remove(&n));
            if let Some(tx) = tx {
                let _ = tx.send(rpc_result(&m));
            }
        }
        (Some(method), Some(id)) => {
            let reply = match answer(method, workspace) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(message) => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": message}})
                }
            };
            let _ = write_line(writer, &reply).await;
        }
        // Notifications (logging, progress, list changes) are not used.
        _ => {}
    }
}

/// Requests a server may send the client.
fn answer(method: &str, workspace: &Path) -> Result<Value, String> {
    match method {
        "ping" => Ok(json!({})),
        "roots/list" => {
            let name = workspace
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(json!({"roots": [{"uri": file_uri(workspace), "name": name}]}))
        }
        other => Err(format!("method {other} is not supported by this client")),
    }
}

pub fn file_uri(path: &Path) -> String {
    let s = path
        .to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "%20");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

async fn copy_stderr(stderr: ChildStderr, log: PathBuf) {
    if let Some(dir) = log.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .await
        .ok();
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if let Some(f) = file.as_mut() {
            let _ = f.write_all(&buf).await;
            let _ = f.flush().await;
        }
    }
}

/// Absolute paths as given; relative ones with a separator against the
/// workspace. On Windows a bare name is looked up on PATH with PATHEXT, so
/// `npx`, `uvx` and other `.cmd` shims work.
fn resolve_program(command: &str, workspace: &Path) -> PathBuf {
    let p = Path::new(command);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if command.contains('/') || command.contains('\\') {
        return workspace.join(p);
    }
    if cfg!(windows) && p.extension().is_none() {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                for ext in exts.split(';').filter(|e| !e.is_empty()) {
                    let candidate = dir.join(format!("{command}{}", ext.to_ascii_lowercase()));
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
    }
    p.to_path_buf()
}

// ------------------------------------------------------------------- http

pub struct HttpClient {
    http: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpClient {
    fn new(url: &str, headers: &BTreeMap<String, String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            http,
            url: url.to_string(),
            headers: headers.clone(),
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    fn set_protocol(&self, v: &str) {
        *lock(&self.protocol) = Some(v.to_string());
    }

    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut rb = self
            .http
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        for (k, v) in &self.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let session = lock(&self.session).clone();
        if let Some(s) = session {
            rb = rb.header("Mcp-Session-Id", s);
        }
        let protocol = lock(&self.protocol).clone();
        if let Some(p) = protocol {
            rb = rb.header("MCP-Protocol-Version", p);
        }
        rb
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        let resp = self
            .post(body)
            .send()
            .await
            .with_context(|| format!("POST {}", self.url))?;
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *lock(&self.session) = Some(s.to_string());
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let detail = if text.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", clip(&text, 300))
            };
            let hint = if status.as_u16() == 401 || status.as_u16() == 403 {
                " (the server wants credentials: add a header such as --header \"Authorization: Bearer <token>\")"
            } else {
                ""
            };
            bail!("HTTP {status}{detail}{hint}");
        }
        Ok(resp)
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let work = async {
            let resp = self.send(&body).await?;
            let sse = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|c| c.to_ascii_lowercase().starts_with("text/event-stream"));
            if sse {
                read_sse(resp, id).await
            } else {
                let v: Value = resp.json().await.context("the reply is not JSON")?;
                find_response(v, id).context("the reply has no response to this request")
            }
        };
        let msg = tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| anyhow!("no answer to {method} within {}s", timeout.as_secs()))??;
        rpc_result(&msg).map_err(|e| anyhow!(e))
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let body = json!({"jsonrpc": "2.0", "method": method, "params": params});
        tokio::time::timeout(Duration::from_secs(30), self.send(&body))
            .await
            .map_err(|_| anyhow!("no answer to {method}"))??;
        Ok(())
    }

    async fn close(&self) {
        let session = lock(&self.session).clone();
        let Some(s) = session else { return };
        let req = self
            .http
            .delete(&self.url)
            .header("Mcp-Session-Id", s)
            .send();
        let _ = tokio::time::timeout(Duration::from_secs(2), req).await;
    }
}

async fn read_sse(resp: reqwest::Response, id: u64) -> Result<Value> {
    use futures::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading the event stream")?;
        buf.extend(chunk.iter().copied().filter(|b| *b != b'\r'));
        while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
            let event: Vec<u8> = buf.drain(..end + 2).collect();
            if let Some(m) = event_response(&event, id) {
                return Ok(m);
            }
        }
    }
    event_response(&buf, id).context("the event stream ended without a response")
}

/// The response to `id` in one server-sent event, if it holds it.
fn event_response(event: &[u8], id: u64) -> Option<Value> {
    let text = String::from_utf8_lossy(event);
    let data: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(&data.join("\n"))
        .ok()
        .and_then(|v| find_response(v, id))
}

/// The response to `id` in a message or a batch.
fn find_response(v: Value, id: u64) -> Option<Value> {
    let is =
        |m: &Value| m.get("id").and_then(Value::as_u64) == Some(id) && m.get("method").is_none();
    match v {
        Value::Array(a) => a.into_iter().find(|m| is(m)),
        m if is(&m) => Some(m),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_responses_in_events_and_batches() {
        let ev = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n\n";
        assert_eq!(
            event_response(ev, 3),
            Some(json!({"jsonrpc": "2.0", "id": 3, "result": {}}))
        );
        let req = b"data: {\"jsonrpc\":\"2.0\",\"method\":\"x\",\"id\":3}\n\n";
        assert_eq!(event_response(req, 3), None);
        let batch = json!([{"id": 1, "result": 1}, {"id": 2, "result": 2}]);
        assert_eq!(find_response(batch, 2), Some(json!({"id": 2, "result": 2})));
        let err = json!({"error": {"code": -1, "message": "no"}});
        assert_eq!(rpc_result(&err), Err("no (code -1)".to_string()));
    }

    #[test]
    fn file_uris() {
        assert_eq!(file_uri(Path::new("/a b/c")), "file:///a%20b/c");
    }
}
