//! Background processes started by `shell` steps with `background`.
//!
//! Each process runs in the workspace through the same shell as `shell`
//! steps, with stdout and stderr merged into one log under
//! `.prometheus/logs/bg-<name>.log` and the recent lines kept in memory. The
//! whole process tree is killed on `stop`, on restart under the same name,
//! and when the last handle is dropped: a Job Object on Windows (which the
//! OS also closes if Prometheus dies), a process group on Unix.
//!
//! Git checkpoints do not cover processes: rolling a chain back leaves them
//! running.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use prometheus_protocol::{Cancel, Ready};
use tokio::time::Instant;

use crate::output::clean_line;
use crate::shell::{SHELL_ENV, Shell};

/// Built-in step: recent output of a background process.
pub const LOGS_TOOL: &str = "logs";
/// Built-in step: stop a background process (or all of them).
pub const STOP_TOOL: &str = "stop";

/// Recent lines kept in memory per process.
const KEEP_LINES: usize = 2000;
/// Without a `ready` condition, how long a process must survive to pass.
pub const STARTUP_GRACE: Duration = Duration::from_secs(1);
/// Readiness timeout when neither `ready.timeout_secs` nor the step's
/// `timeout_secs` is given.
pub const DEFAULT_READY_SECS: u64 = 60;
const POLL: Duration = Duration::from_millis(100);
/// How long a polite stop (Unix SIGTERM) may take before the tree is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What the UI shows about one background process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub name: String,
    pub cmd: String,
    pub pid: Option<u32>,
    /// `Some(code)` once it exited (`None` inside: killed by a signal).
    pub exited: Option<Option<i32>>,
    /// The port from its `ready` condition, if any.
    pub port: Option<u16>,
    pub uptime: Duration,
}

impl ProcInfo {
    /// `web :5173`, `api (exited 1)`.
    pub fn label(&self) -> String {
        let mut s = self.name.clone();
        if let Some(p) = self.port {
            s.push_str(&format!(" :{p}"));
        }
        match self.exited {
            None => {}
            Some(Some(c)) => s.push_str(&format!(" (exited {c})")),
            Some(None) => s.push_str(" (killed)"),
        }
        s
    }
}

/// The session's background processes. Cheap to clone; the processes are
/// killed when the last clone is dropped.
#[derive(Clone)]
pub struct Processes {
    inner: Arc<Inner>,
}

struct Inner {
    workspace: PathBuf,
    shell: Shell,
    procs: Mutex<HashMap<String, Arc<Proc>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let procs: Vec<Arc<Proc>> = match self.procs.get_mut() {
            Ok(m) => m.drain().map(|(_, p)| p).collect(),
            Err(e) => e.into_inner().drain().map(|(_, p)| p).collect(),
        };
        for p in procs {
            p.kill_now();
        }
    }
}

/// One running (or exited) process.
struct Proc {
    name: String,
    cmd: String,
    pid: Option<u32>,
    started: std::time::Instant,
    log_rel: String,
    port: Option<u16>,
    state: Mutex<State>,
    tree: Tree,
}

#[derive(Default)]
struct State {
    lines: VecDeque<String>,
    /// Lines ever received (more than `lines.len()` once it wraps).
    total: u64,
    /// Output after the last newline.
    partial: String,
    exited: Option<Option<i32>>,
    /// The output pipe closed.
    eof: bool,
}

/// How a start ended.
#[derive(Debug)]
pub struct Started {
    /// Output up to the moment it was ready (or failed).
    pub output: String,
    /// Workspace-relative log path.
    pub log_path: String,
    /// `None` when it is ready; otherwise why the step failed.
    pub failure: Option<String>,
    /// One line for the report, e.g. `web ready (port 5173) after 1.2s`.
    pub status: String,
}

/// Recent output of a process.
#[derive(Debug)]
pub struct Logs {
    pub text: String,
    /// `web: running (pid 12, up 40s); last 40 of 120 lines; log ...`.
    pub header: String,
}

impl Processes {
    pub fn new(workspace: impl Into<PathBuf>, shell: Shell) -> Self {
        Self {
            inner: Arc::new(Inner {
                workspace: workspace.into(),
                shell,
                procs: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Proc>>> {
        self.inner.procs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every known process, sorted by name.
    pub fn list(&self) -> Vec<ProcInfo> {
        let mut v: Vec<ProcInfo> = self.map().values().map(|p| p.info()).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// A lister that does not keep the processes alive (for the UI).
    pub fn lister(&self) -> impl Fn() -> Vec<ProcInfo> + Send + Sync + 'static {
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        move || {
            weak.upgrade()
                .map(|inner| Processes { inner }.list())
                .unwrap_or_default()
        }
    }

    /// Start `cmd` as `name` (stopping a process already under that name)
    /// and wait until `ready` holds, it exits, `deadline` passes or `cancel`
    /// is set. A process that fails to get ready is stopped. Every output
    /// line seen while waiting goes to `on_line`.
    pub async fn start(
        &self,
        name: &str,
        cmd: &str,
        ready: Option<&Ready>,
        deadline: Instant,
        cancel: &Cancel,
        on_line: &mut (dyn FnMut(&str) + Send),
    ) -> Started {
        let stopped_old = self.stop(name).await;
        let fail = |why: String, log_path: String| Started {
            output: String::new(),
            log_path,
            status: why.clone(),
            failure: Some(why),
        };
        let regex = match ready.and_then(|r| r.output.as_deref()) {
            Some(re) => match regex::Regex::new(re) {
                Ok(r) => Some(r),
                Err(e) => {
                    return fail(
                        format!("`ready.output` is not a valid regex: {e}"),
                        String::new(),
                    );
                }
            },
            None => None,
        };
        if let Some(port) = ready.and_then(|r| r.port)
            && port_open(port).await
        {
            return fail(
                format!(
                    "port {port} was already in use before the process started (another server is running?); not started"
                ),
                String::new(),
            );
        }
        let proc = match self.spawn(name, cmd, ready.and_then(|r| r.port)) {
            Ok(p) => p,
            Err(e) => return fail(format!("could not start the process: {e}"), log_rel(name)),
        };
        self.map().insert(name.to_owned(), proc.clone());

        let t0 = Instant::now();
        let mut seen: u64 = 0;
        let mut output = String::new();
        let mut matched = regex.is_none();
        let mut port_ok = ready.and_then(|r| r.port).is_none();
        let mut url_ok = ready.and_then(|r| r.url.as_deref()).is_none();
        let mut url_status = String::new();
        let has_ready = ready.is_some_and(|r| !r.is_empty());
        let grace = t0 + STARTUP_GRACE;
        let failure = loop {
            // New output.
            let (new, partial, exited, eof) = proc.since(&mut seen);
            for line in &new {
                on_line(line);
                output.push_str(line);
                output.push('\n');
                if !matched && regex.as_ref().is_some_and(|r| r.is_match(line)) {
                    matched = true;
                }
            }
            if !matched && regex.as_ref().is_some_and(|r| r.is_match(&partial)) {
                matched = true;
            }
            if let Some(code) = exited {
                // Let the last output in before reporting.
                let until = Instant::now() + Duration::from_millis(300);
                let mut eof = eof;
                while !eof && Instant::now() < until {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let (more, _, _, e) = proc.since(&mut seen);
                    for line in &more {
                        on_line(line);
                        output.push_str(line);
                        output.push('\n');
                    }
                    eof = e;
                }
                output.push_str(&proc.state().partial);
                let code = code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "none (killed)".into());
                let when = if has_ready {
                    "before it was ready"
                } else {
                    "right after it started"
                };
                break Some(format!("the process exited with code {code} {when}"));
            }
            if has_ready {
                if let (false, Some(port)) = (port_ok, ready.and_then(|r| r.port)) {
                    port_ok = port_open(port).await;
                }
                if let (false, Some(url)) = (url_ok, ready.and_then(|r| r.url.as_deref()))
                    && let Some(st) = url_answers(url).await
                {
                    url_ok = true;
                    url_status = st;
                }
                if matched && port_ok && url_ok {
                    break None;
                }
            } else if Instant::now() >= grace {
                break None;
            }
            if cancel.is_cancelled() {
                break Some("cancelled by the user".to_owned());
            }
            if Instant::now() >= deadline {
                let mut waiting = Vec::new();
                if let (false, Some(re)) = (matched, ready.and_then(|r| r.output.as_deref())) {
                    waiting.push(format!("output /{re}/"));
                }
                if let (false, Some(p)) = (port_ok, ready.and_then(|r| r.port)) {
                    waiting.push(format!("port {p}"));
                }
                if let (false, Some(u)) = (url_ok, ready.and_then(|r| r.url.as_deref())) {
                    waiting.push(format!("url {u}"));
                }
                break Some(format!(
                    "not ready after {:.0}s (still waiting for {})",
                    t0.elapsed().as_secs_f64(),
                    waiting.join(", ")
                ));
            }
            tokio::time::sleep(POLL).await;
        };
        let secs = t0.elapsed().as_secs_f64();
        let restarted = if stopped_old.is_some() {
            "; the old one was stopped first"
        } else {
            ""
        };
        match failure {
            None => {
                let mut what = Vec::new();
                if let Some(re) = ready.and_then(|r| r.output.as_deref()) {
                    what.push(format!("output /{re}/"));
                }
                if let Some(p) = ready.and_then(|r| r.port) {
                    what.push(format!("port {p}"));
                }
                if let Some(u) = ready.and_then(|r| r.url.as_deref()) {
                    what.push(format!("{u} answered {url_status}").trim_end().to_owned());
                }
                let how = if what.is_empty() {
                    format!("running after {secs:.1}s")
                } else {
                    format!("ready after {secs:.1}s ({})", what.join(", "))
                };
                let pid = proc.pid.map(|p| format!(", pid {p}")).unwrap_or_default();
                Started {
                    status: format!(
                        "background `{name}` {how}{pid}; log {}{restarted}",
                        proc.log_rel
                    ),
                    output,
                    log_path: proc.log_rel.clone(),
                    failure: None,
                }
            }
            Some(why) => {
                let exited = proc.state().exited.is_some();
                let why = if exited {
                    why
                } else {
                    self.stop(name).await;
                    format!("{why}; stopped it")
                };
                Started {
                    status: why.clone(),
                    output,
                    log_path: proc.log_rel.clone(),
                    failure: Some(why),
                }
            }
        }
    }

    fn spawn(&self, name: &str, cmd: &str, port: Option<u16>) -> std::io::Result<Arc<Proc>> {
        let ws = &self.inner.workspace;
        let dir = ws.join(".prometheus").join("logs");
        std::fs::create_dir_all(&dir)?;
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(&ignore, "*\n")?;
        }
        let rel = log_rel(name);
        let mut log = std::fs::File::create(ws.join(&rel))?;
        let _ = writeln!(log, "$ {cmd}");

        let (mut reader, writer) = os_pipe::pipe()?;
        let writer2 = writer.try_clone()?;
        let shell = &self.inner.shell;
        let mut command = std::process::Command::new(&shell.program);
        command
            .args(&shell.args)
            .arg(cmd)
            .current_dir(ws)
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(writer2);
        for (k, v) in SHELL_ENV {
            command.env(k, v);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let spawned = command.spawn();
        // Release the pipe's write ends held by the Command.
        drop(command);
        let mut child = spawned?;
        let pid = child.id();
        let tree = Tree::adopt(&child);

        let proc = Arc::new(Proc {
            name: name.to_owned(),
            cmd: cmd.to_owned(),
            pid: Some(pid),
            started: std::time::Instant::now(),
            log_rel: rel,
            port,
            state: Mutex::new(State::default()),
            tree,
        });

        let p = Arc::downgrade(&proc);
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                pending.extend_from_slice(&buf[..n]);
                let mut lines = Vec::new();
                while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                    let raw: Vec<u8> = pending.drain(..=pos).collect();
                    lines.push(clean_line(&String::from_utf8_lossy(&raw[..raw.len() - 1])));
                }
                let partial = clean_line(&String::from_utf8_lossy(&pending));
                for l in &lines {
                    let _ = writeln!(log, "{l}");
                }
                let Some(p) = p.upgrade() else { break };
                let mut st = p.state();
                for l in lines {
                    if st.lines.len() == KEEP_LINES {
                        st.lines.pop_front();
                    }
                    st.lines.push_back(l);
                    st.total += 1;
                }
                st.partial = partial;
            }
            if !pending.is_empty() {
                let _ = write!(log, "{}", clean_line(&String::from_utf8_lossy(&pending)));
            }
            if let Some(p) = p.upgrade() {
                p.state().eof = true;
            }
        });

        let p = Arc::downgrade(&proc);
        std::thread::spawn(move || {
            let code = child.wait().ok().map(|s| s.code());
            if let Some(p) = p.upgrade() {
                p.state().exited = Some(code.flatten());
            }
        });
        Ok(proc)
    }

    /// Recent output of `name`: the last `lines` lines (all kept, if 0).
    pub fn logs(&self, name: &str, lines: usize) -> Result<Logs, String> {
        let proc = self.map().get(name).cloned();
        let Some(proc) = proc else {
            return Err(self.unknown(name));
        };
        let st = proc.state();
        let n = if lines == 0 {
            st.lines.len()
        } else {
            lines.min(st.lines.len())
        };
        let mut text: Vec<&str> = st
            .lines
            .iter()
            .skip(st.lines.len() - n)
            .map(String::as_str)
            .collect();
        if !st.partial.is_empty() {
            text.push(&st.partial);
        }
        let state = match st.exited {
            None => format!(
                "running ({}up {})",
                proc.pid.map(|p| format!("pid {p}, ")).unwrap_or_default(),
                fmt_secs(proc.started.elapsed())
            ),
            Some(Some(c)) => format!("exited with code {c}"),
            Some(None) => "killed".to_owned(),
        };
        let shown = if (n as u64) < st.total {
            format!("last {n} of {} lines", st.total)
        } else {
            format!("{} lines", st.total)
        };
        Ok(Logs {
            text: text.join("\n"),
            header: format!("{name}: {state}; {shown}; full log {}", proc.log_rel),
        })
    }

    fn unknown(&self, name: &str) -> String {
        let names: Vec<String> = self.list().into_iter().map(|p| p.name).collect();
        if names.is_empty() {
            format!("no background process named `{name}` (none running)")
        } else {
            format!(
                "no background process named `{name}` (known: {})",
                names.join(", ")
            )
        }
    }

    /// Stop `name` and its whole process tree. `None` if no such process.
    pub async fn stop(&self, name: &str) -> Option<String> {
        let proc = self.map().remove(name)?;
        Some(proc.stop().await)
    }

    /// Stop every process; one line per process stopped.
    pub async fn stop_all(&self) -> Vec<String> {
        let procs: Vec<Arc<Proc>> = self.map().drain().map(|(_, p)| p).collect();
        let mut out = Vec::new();
        for p in procs {
            out.push(p.stop().await);
        }
        out
    }

    /// Kill everything now, without waiting (for exit paths).
    pub fn kill_all_now(&self) {
        let procs: Vec<Arc<Proc>> = self.map().drain().map(|(_, p)| p).collect();
        for p in procs {
            p.kill_now();
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.inner.workspace
    }
}

impl Proc {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lines after `seen` (advancing it), the partial line, exit, eof.
    fn since(&self, seen: &mut u64) -> (Vec<String>, String, Option<Option<i32>>, bool) {
        let st = self.state();
        let new = st.total.saturating_sub(*seen).min(st.lines.len() as u64) as usize;
        let lines = st
            .lines
            .iter()
            .skip(st.lines.len() - new)
            .cloned()
            .collect();
        *seen = st.total;
        (lines, st.partial.clone(), st.exited, st.eof)
    }

    fn info(&self) -> ProcInfo {
        ProcInfo {
            name: self.name.clone(),
            cmd: self.cmd.clone(),
            pid: self.pid,
            exited: self.state().exited,
            port: self.port,
            uptime: self.started.elapsed(),
        }
    }

    async fn stop(&self) -> String {
        let up = fmt_secs(self.started.elapsed());
        if let Some(code) = self.state().exited {
            // The shell is gone, but what it started may live on.
            self.tree.kill(self.pid);
            let code = code.map(|c| c.to_string()).unwrap_or_else(|| "none".into());
            return format!("`{}` had already exited (code {code})", self.name);
        }
        self.tree.terminate(self.pid);
        let polite = Instant::now() + STOP_GRACE;
        while self.state().exited.is_none() && Instant::now() < polite {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.tree.kill(self.pid);
        let hard = Instant::now() + Duration::from_secs(5);
        while self.state().exited.is_none() && Instant::now() < hard {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pid = self.pid.map(|p| format!(" (pid {p})")).unwrap_or_default();
        if self.state().exited.is_some() {
            format!("stopped `{}`{pid} after {up}", self.name)
        } else {
            format!(
                "sent `{}`{pid} a kill, but it had not exited after 5s",
                self.name
            )
        }
    }

    fn kill_now(&self) {
        self.tree.kill(self.pid);
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if self.state().exited.is_none() {
            self.kill_now();
        }
    }
}

fn log_rel(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(".prometheus/logs/bg-{safe}.log")
}

fn fmt_secs(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// Connect to the first of `addrs` that answers. They are tried at once:
/// on Windows a refused connection takes seconds to report, and a dev
/// server may listen on only one of IPv4 and IPv6 loopback.
async fn connect_any(addrs: Vec<std::net::SocketAddr>) -> Option<tokio::net::TcpStream> {
    if addrs.is_empty() {
        return None;
    }
    let tries = addrs
        .into_iter()
        .map(|a| Box::pin(tokio::net::TcpStream::connect(a)));
    let any = futures::future::select_ok(tries);
    match tokio::time::timeout(Duration::from_millis(800), any).await {
        Ok(Ok((s, _))) => Some(s),
        _ => None,
    }
}

/// Does something accept TCP connections on `port` (IPv4 or IPv6 loopback)?
async fn port_open(port: u16) -> bool {
    let addrs = vec![
        std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)),
    ];
    connect_any(addrs).await.is_some()
}

/// Does `url` answer? For `http://` any HTTP response counts (its status
/// line is returned); for other schemes a TCP connection is enough.
async fn url_answers(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || hostport.starts_with('[') => match p.parse::<u16>() {
            Ok(p) => (h, p),
            Err(_) => (hostport, default_port),
        },
        _ => (hostport, default_port),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<std::net::SocketAddr> = match tokio::net::lookup_host((host, port)).await {
        Ok(a) => a.collect(),
        Err(_) => return None,
    };
    let mut stream = connect_any(addrs).await?;
    if !scheme.eq_ignore_ascii_case("http") {
        return Some(String::new());
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = format!("GET {path} HTTP/1.0\r\nHost: {hostport}\r\nConnection: close\r\n\r\n");
    let io = async {
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = vec![0u8; 256];
        let mut got = 0;
        while got < buf.len() {
            let n = stream.read(&mut buf[got..]).await.ok()?;
            if n == 0 {
                break;
            }
            got += n;
            if buf[..got].contains(&b'\n') {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..got]).into_owned();
        let line = head.lines().next().unwrap_or("").trim().to_owned();
        line.starts_with("HTTP/").then(|| {
            line.split_whitespace()
                .nth(1)
                .map(|c| format!("HTTP {c}"))
                .unwrap_or_default()
        })
    };
    tokio::time::timeout(Duration::from_secs(2), io)
        .await
        .ok()
        .flatten()
}

// --- Killing process trees.

#[cfg(windows)]
mod tree {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// A Job Object holding the process and everything it starts. Closing
    /// it (also when Prometheus exits for any reason) kills them all.
    pub struct Tree {
        job: Option<Job>,
    }

    struct Job(HANDLE);
    // SAFETY: a job handle is a kernel object handle, usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: we own the handle; closing kills the job's processes.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    impl Tree {
        pub fn adopt(child: &std::process::Child) -> Tree {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: plain Win32 calls on handles we own; the info struct
            // is zero-initialized and sized correctly.
            let job = unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    None
                } else {
                    let job = Job(h);
                    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    let set = SetInformationJobObject(
                        job.0,
                        JobObjectExtendedLimitInformation,
                        &info as *const _ as *const core::ffi::c_void,
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    );
                    let assigned = set != 0
                        && AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) != 0;
                    assigned.then_some(job)
                }
            };
            Tree { job }
        }

        /// Windows has no polite stop for a console tree; kill it.
        pub fn terminate(&self, pid: Option<u32>) {
            self.kill(pid);
        }

        pub fn kill(&self, pid: Option<u32>) {
            match &self.job {
                // SAFETY: valid job handle owned by self.
                Some(job) => unsafe {
                    TerminateJobObject(job.0, 1);
                },
                None => {
                    if let Some(pid) = pid {
                        let _ = std::process::Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &pid.to_string()])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Tree;

        #[test]
        fn processes_are_put_in_a_job_object_and_killed_with_it() {
            let mut child = std::process::Command::new("cmd")
                .args(["/c", "ping -n 30 127.0.0.1 >nul"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let tree = Tree::adopt(&child);
            assert!(tree.job.is_some(), "not assigned to a job object");
            let t0 = std::time::Instant::now();
            tree.kill(None);
            child.wait().unwrap();
            assert!(t0.elapsed() < std::time::Duration::from_secs(5));
        }
    }
}

#[cfg(unix)]
mod tree {
    /// The process leads its own process group; signals go to the group.
    pub struct Tree;

    impl Tree {
        pub fn adopt(_child: &std::process::Child) -> Tree {
            Tree
        }

        pub fn terminate(&self, pid: Option<u32>) {
            signal(pid, "-TERM");
        }

        pub fn kill(&self, pid: Option<u32>) {
            signal(pid, "-KILL");
        }
    }

    fn signal(pid: Option<u32>, sig: &str) {
        if let Some(pid) = pid {
            let _ = std::process::Command::new("kill")
                .args([sig, "--", &format!("-{pid}")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

use tree::Tree;
