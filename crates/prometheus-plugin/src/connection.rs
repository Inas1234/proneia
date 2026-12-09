//! One running plugin process: spawn, newline-delimited JSON-RPC over its
//! stdio, request/response correlation, timeouts, stderr capture and crash
//! detection. Everything here fails soft: a broken plugin is disabled and
//! reported, never propagated as a panic.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prometheus_protocol::config::PluginConfig;
use prometheus_protocol::event::{Event, NoticeLevel};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::error::PluginError;
use crate::wire::{self, Incoming, LogParams, RpcError};

/// Lines queued for a plugin's stdin before notifications start being dropped.
const WRITE_QUEUE: usize = 1024;

/// A message from a plugin (or about one) for the user: plugin `notice`
/// notifications, and warnings when a plugin is disabled or misbehaves.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PluginNotice {
    pub plugin: String,
    pub level: NoticeLevel,
    pub message: String,
}

impl PluginNotice {
    /// The `Notice` event the UI shows, e.g. `[ts-guard] blocked edit .env`.
    pub fn to_event(&self) -> Event {
        Event::Notice {
            level: self.level,
            message: format!("[{}] {}", self.plugin, self.message),
        }
    }
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>;

pub(crate) struct Connection {
    pub(crate) name: String,
    writer: Mutex<Option<mpsc::Sender<String>>>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    disabled: Mutex<Option<String>>,
    shutting_down: AtomicBool,
    quiet: AtomicBool,
    child: Mutex<Option<Child>>,
    notices: mpsc::UnboundedSender<PluginNotice>,
    log: mpsc::UnboundedSender<LogMsg>,
    warned_dropped_events: AtomicBool,
    warned_stdout_junk: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Connection {
    /// Start the plugin process and its I/O tasks. Does not handshake.
    pub(crate) fn spawn(
        cfg: &PluginConfig,
        workspace: &Path,
        log_dir: &Path,
        notices: mpsc::UnboundedSender<PluginNotice>,
    ) -> Result<Arc<Connection>, PluginError> {
        let spawn_err = |reason: String| PluginError::Spawn {
            plugin: cfg.name.clone(),
            reason,
        };
        let program = resolve_program(&cfg.command, workspace);
        let mut cmd = Command::new(&program);
        cmd.args(&cfg.args)
            .current_dir(workspace)
            .envs(&cfg.env)
            .env("PROMETHEUS_PLUGIN", &cfg.name)
            .env("PROMETHEUS_WORKSPACE", workspace)
            .env("PROMETHEUS_PROTOCOL", wire::PROTOCOL_VERSION.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| spawn_err(format!("`{}`: {e}", program.display())))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(spawn_err("stdio pipes unavailable".into()));
        };

        let (log_tx, log_rx) = mpsc::unbounded_channel();
        tokio::spawn(write_log(
            log_dir.join(format!("{}.log", file_safe(&cfg.name))),
            log_rx,
        ));
        let _ = log_tx.send(LogMsg::Data(
            format!(
                "--- {} plugin {} started: {} {} (pid {}) ---\n",
                timestamp(),
                cfg.name,
                program.display(),
                cfg.args.join(" "),
                child.id().unwrap_or(0)
            )
            .into_bytes(),
        ));

        let (write_tx, write_rx) = mpsc::channel(WRITE_QUEUE);
        tokio::spawn(write_stdin(stdin, write_rx));
        tokio::spawn(pump_stderr(stderr, log_tx.clone()));

        let conn = Arc::new(Connection {
            name: cfg.name.clone(),
            writer: Mutex::new(Some(write_tx)),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            disabled: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            quiet: AtomicBool::new(false),
            child: Mutex::new(Some(child)),
            notices,
            log: log_tx,
            warned_dropped_events: AtomicBool::new(false),
            warned_stdout_junk: AtomicBool::new(false),
        });
        tokio::spawn(read_stdout(conn.clone(), stdout));
        Ok(conn)
    }

    pub(crate) fn disabled_reason(&self) -> Option<String> {
        lock(&self.disabled).clone()
    }

    pub(crate) fn is_alive(&self) -> bool {
        lock(&self.disabled).is_none()
    }

    /// Send a request and wait for its answer. A timeout disables the plugin.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        if let Some(reason) = self.disabled_reason() {
            return Err(PluginError::Disabled {
                plugin: self.name.clone(),
                reason,
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        // Checked after inserting: the reader marks the plugin disabled before
        // it drains `pending`, so a request can never be stranded.
        let sender = lock(&self.writer).clone();
        let (Some(sender), None) = (sender, self.disabled_reason()) else {
            lock(&self.pending).remove(&id);
            let reason = self.disabled_reason().unwrap_or_else(|| "shut down".into());
            return Err(PluginError::Disabled {
                plugin: self.name.clone(),
                reason,
            });
        };
        let line = wire::request_line(id, method, &params);
        let exchange = async {
            sender.send(line).await.ok()?;
            rx.await.ok()
        };
        match tokio::time::timeout(timeout, exchange).await {
            Err(_) => {
                lock(&self.pending).remove(&id);
                self.disable(format!(
                    "did not answer `{method}` within {:.1}s",
                    timeout.as_secs_f64()
                ));
                Err(PluginError::Timeout {
                    plugin: self.name.clone(),
                    method: method.into(),
                    secs: timeout.as_secs_f64(),
                })
            }
            Ok(None) => {
                lock(&self.pending).remove(&id);
                let reason = self
                    .disabled_reason()
                    .unwrap_or_else(|| "connection closed".into());
                Err(PluginError::Crashed {
                    plugin: self.name.clone(),
                    method: method.into(),
                    reason,
                })
            }
            Ok(Some(Ok(v))) => Ok(v),
            Ok(Some(Err(e))) => Err(PluginError::Remote {
                plugin: self.name.clone(),
                method: method.into(),
                code: e.code,
                message: e.message,
            }),
        }
    }

    /// Fire-and-forget notification. Never waits: if the plugin is not
    /// reading its stdin, notifications are dropped (with one warning).
    pub(crate) fn notify(&self, method: &str, params: &Value) -> bool {
        self.send_line(wire::notification_line(method, params))
    }

    fn send_line(&self, line: String) -> bool {
        if !self.is_alive() {
            return false;
        }
        let Some(sender) = lock(&self.writer).clone() else {
            return false;
        };
        match sender.try_send(line) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.warned_dropped_events.swap(true, Ordering::Relaxed) {
                    self.warn(format!(
                        "is not reading its input; dropping messages (queue of {WRITE_QUEUE} full)"
                    ));
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Disable the plugin: fail future calls fast, warn once, kill it.
    pub(crate) fn disable(&self, reason: String) {
        {
            let mut d = lock(&self.disabled);
            if d.is_some() {
                return;
            }
            *d = Some(reason.clone());
        }
        let shutting_down = self.shutting_down.load(Ordering::SeqCst);
        if !shutting_down {
            self.log_line("host", &format!("disabled: {reason}"));
        }
        if !shutting_down && !self.quiet.load(Ordering::SeqCst) {
            tracing::warn!(plugin = %self.name, "plugin disabled: {reason}");
            let _ = self.notices.send(PluginNotice {
                plugin: self.name.clone(),
                level: NoticeLevel::Warn,
                message: format!("plugin disabled: {reason}"),
            });
        }
        lock(&self.writer).take();
        self.kill();
    }

    /// While quiet, disabling the plugin sends no notice (the caller reports).
    pub(crate) fn set_quiet(&self, quiet: bool) {
        self.quiet.store(quiet, Ordering::SeqCst);
    }

    pub(crate) fn kill(&self) {
        if let Some(child) = lock(&self.child).as_mut() {
            let _ = child.start_kill();
        }
    }

    pub(crate) fn warn(&self, message: String) {
        tracing::warn!(plugin = %self.name, "{message}");
        self.log_line("host", &message);
        let _ = self.notices.send(PluginNotice {
            plugin: self.name.clone(),
            level: NoticeLevel::Warn,
            message,
        });
    }

    /// Graceful stop: `shutdown` request, close stdin, wait, then kill.
    pub(crate) async fn shutdown(&self, timeout: Duration) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.is_alive() {
            let _ = self.request("shutdown", Value::Null, timeout).await;
        }
        lock(&self.writer).take();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let exited = match lock(&self.child).as_mut() {
                Some(child) => !matches!(child.try_wait(), Ok(None)),
                None => true,
            };
            if exited || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.disable("shut down".into());
        self.kill();
        self.log_line("host", "stopped");
        // Let stderr drain, then make sure the log is on disk.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (done, flushed) = oneshot::channel();
        if self.log.send(LogMsg::Flush(done)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(1), flushed).await;
        }
    }

    fn log_line(&self, source: &str, message: &str) {
        let _ = self.log.send(LogMsg::Data(
            format!("{} [{source}] {message}\n", timestamp()).into_bytes(),
        ));
    }

    fn handle_line(&self, line: &str) {
        match wire::parse_incoming(line) {
            Ok(Incoming::Response { id, result }) => {
                let tx = lock(&self.pending).remove(&id);
                match tx {
                    Some(tx) => {
                        let _ = tx.send(result);
                    }
                    None => self.log_line(
                        "host",
                        &format!("response to unknown or expired request id {id}"),
                    ),
                }
            }
            Ok(Incoming::Notification { method, params }) => {
                self.handle_notification(&method, params)
            }
            Ok(Incoming::Request { id, method, params }) => {
                if method == "log" || method == "notice" {
                    self.handle_notification(&method, params);
                    self.send_line(wire::result_response_line(&id, &Value::Null));
                } else {
                    self.send_line(wire::error_response_line(
                        &id,
                        wire::METHOD_NOT_FOUND,
                        &format!("host has no method `{method}`"),
                    ));
                }
            }
            Err(why) => {
                self.log_line("stdout", line);
                if !self.warned_stdout_junk.swap(true, Ordering::Relaxed) {
                    self.warn(format!(
                        "wrote a non-protocol line to stdout ({why}); plugins must log to stderr"
                    ));
                }
            }
        }
    }

    fn handle_notification(&self, method: &str, params: Value) {
        let p: LogParams = serde_json::from_value(params).unwrap_or(LogParams {
            level: None,
            message: String::new(),
        });
        let level = p.level.as_deref().unwrap_or("info");
        match method {
            "log" => {
                self.log_line(level, &p.message);
                match wire::notice_level(Some(level)) {
                    NoticeLevel::Warn => tracing::warn!(plugin = %self.name, "{}", p.message),
                    NoticeLevel::Info => tracing::debug!(plugin = %self.name, "{}", p.message),
                }
            }
            "notice" => {
                self.log_line(&format!("notice/{level}"), &p.message);
                let _ = self.notices.send(PluginNotice {
                    plugin: self.name.clone(),
                    level: wire::notice_level(Some(level)),
                    message: p.message,
                });
            }
            other => self.log_line("host", &format!("ignored notification `{other}`")),
        }
    }

    /// Called when stdout closes: the process is gone (or going).
    async fn on_stdout_closed(&self) {
        let mut status = None;
        for _ in 0..50 {
            match lock(&self.child).as_mut().map(|c| c.try_wait()) {
                Some(Ok(Some(s))) => {
                    status = Some(s);
                    break;
                }
                Some(Ok(None)) => {}
                _ => break,
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let reason = match status {
            Some(s) => format!("process exited ({s})"),
            None => "process closed its stdout".into(),
        };
        self.disable(reason);
        // Dropping the senders wakes every waiting request with `Crashed`.
        lock(&self.pending).clear();
    }
}

async fn read_stdout(conn: Arc<Connection>, stdout: tokio::process::ChildStdout) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim();
                if !line.is_empty() {
                    conn.handle_line(line);
                }
            }
        }
    }
    conn.on_stdout_closed().await;
}

async fn write_stdin(mut stdin: tokio::process::ChildStdin, mut rx: mpsc::Receiver<String>) {
    while let Some(mut line) = rx.recv().await {
        line.push('\n');
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
    // Dropping stdin closes the pipe: the plugin sees EOF.
}

async fn pump_stderr(mut stderr: tokio::process::ChildStderr, log: mpsc::UnboundedSender<LogMsg>) {
    let mut buf = vec![0u8; 8192];
    while let Ok(n) = stderr.read(&mut buf).await {
        if n == 0 || log.send(LogMsg::Data(buf[..n].to_vec())).is_err() {
            break;
        }
    }
}

enum LogMsg {
    Data(Vec<u8>),
    /// Answered once everything queued before it is on disk.
    Flush(oneshot::Sender<()>),
}

async fn write_log(path: PathBuf, mut rx: mpsc::UnboundedReceiver<LogMsg>) {
    let file = async {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
    };
    let mut file = match file.await {
        Ok(f) => Some(f),
        Err(e) => {
            tracing::warn!("cannot open plugin log {}: {e}", path.display());
            None
        }
    };
    while let Some(msg) = rx.recv().await {
        let chunk = match msg {
            LogMsg::Data(chunk) => chunk,
            LogMsg::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        };
        if let Some(f) = file.as_mut() {
            if f.write_all(&chunk).await.is_err() {
                file = None;
            } else {
                let _ = f.flush().await;
            }
        }
    }
}

/// Resolve the plugin command. Relative paths with a separator are taken
/// relative to the workspace. On Windows a bare name is looked up on PATH
/// with PATHEXT, so `npx`, `tsx` and other `.cmd` shims work.
pub(crate) fn resolve_program(command: &str, workspace: &Path) -> PathBuf {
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

fn file_safe(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `2026-12-09T13:05:42Z`, without pulling in a time crate.
fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_shape() {
        let t = timestamp();
        assert_eq!(t.len(), 20, "{t}");
        assert!(t.starts_with("20"));
    }

    #[test]
    fn program_resolution() {
        let ws = Path::new("/ws");
        assert_eq!(resolve_program("./p/x.py", ws), ws.join("./p/x.py"));
        assert_eq!(file_safe("a/b c"), "a_b_c");
    }
}
