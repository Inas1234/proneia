//! Running shell commands: shell discovery, merged stdout+stderr, live line
//! streaming, deadlines, cancellation and process-tree kills.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use prometheus_protocol::Cancel;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::output::clean_line;

/// How long to keep reading after the shell exits, for output still in the
/// pipe or held open by a background process the command started.
const DRAIN_GRACE: Duration = Duration::from_millis(300);
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Environment for commands: no color, no pager, no prompts, unbuffered.
pub(crate) const SHELL_ENV: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("CLICOLOR", "0"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("PYTHONUNBUFFERED", "1"),
];

#[derive(Debug, Clone)]
pub struct Shell {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl Shell {
    pub fn name(&self) -> String {
        self.program
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// `bash -c` if bash is on PATH (Git Bash on Windows; never WSL's
/// `System32\bash.exe`), else `powershell -NoProfile -Command` on Windows or
/// `sh -c` elsewhere. Detected once per process.
pub fn detect_shell() -> &'static Shell {
    static SHELL: OnceLock<Shell> = OnceLock::new();
    SHELL.get_or_init(|| {
        if let Some(bash) = find_bash() {
            return Shell {
                program: bash,
                args: vec!["-c".into()],
            };
        }
        if cfg!(windows) {
            Shell {
                program: PathBuf::from("powershell"),
                args: vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                ],
            }
        } else {
            Shell {
                program: PathBuf::from("sh"),
                args: vec!["-c".into()],
            }
        }
    })
}

fn find_bash() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "bash.exe" } else { "bash" };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let low = dir.to_string_lossy().to_lowercase().replace('/', "\\");
        if cfg!(windows) && (low.contains("\\windows\\system32") || low.contains("windowsapps")) {
            continue;
        }
        let cand = dir.join(exe);
        if cand.is_file() {
            return Some(cand);
        }
    }
    if cfg!(windows) {
        // Git for Windows puts only `cmd\git.exe` on PATH by default.
        for dir in std::env::split_paths(&path) {
            let root = dir.parent().filter(|_| dir.join("git.exe").is_file());
            for rel in ["bin\\bash.exe", "usr\\bin\\bash.exe"] {
                let cand = root.map(|r| r.join(rel));
                if let Some(cand) = cand.filter(|c| c.is_file()) {
                    return Some(cand);
                }
            }
        }
        for base in [
            std::env::var_os("ProgramFiles"),
            std::env::var_os("ProgramW6432"),
        ]
        .into_iter()
        .flatten()
        {
            let cand = PathBuf::from(base).join("Git").join("bin").join("bash.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Exited,
    TimedOut,
    Cancelled,
}

#[derive(Debug)]
pub struct ShellRun {
    /// Full output, stdout and stderr interleaved in order, ANSI-stripped,
    /// `\r\n` normalized.
    pub output: String,
    pub exit_code: Option<i32>,
    pub end: End,
}

/// Run `cmd` in `cwd` until it exits, `deadline` passes or `cancel` is set.
/// Every complete line is passed to `on_line` (without its newline) as it
/// arrives.
pub async fn run_shell(
    shell: &Shell,
    cmd: &str,
    cwd: &Path,
    deadline: Instant,
    cancel: &Cancel,
    on_line: &mut (dyn FnMut(&str) + Send),
) -> std::io::Result<ShellRun> {
    let (mut reader, writer) = os_pipe::pipe()?;
    let writer2 = writer.try_clone()?;

    let mut command = tokio::process::Command::new(&shell.program);
    command
        .args(&shell.args)
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(writer2)
        .envs(SHELL_ENV.iter().copied())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let spawned = command.spawn();
    // The Command still owns the pipe's write ends; drop it so the reader
    // sees EOF once the child (and its children) close theirs.
    drop(command);
    let mut child = spawned?;
    let pid = child.id();

    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut lines = LineBuf::default();
    let mut output = String::new();
    let mut end = End::Exited;
    let mut status = None;
    let mut ticker = tokio::time::interval(CANCEL_POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Phase 1: until the shell exits (or must be stopped).
    loop {
        tokio::select! {
            chunk = rx.recv() => match chunk {
                Some(bytes) => lines.push(&bytes, &mut output, on_line),
                None => {
                    // Pipe closed; the process is exiting.
                    status = Some(wait_until(&mut child, deadline, cancel, &mut end, pid).await);
                    break;
                }
            },
            st = child.wait() => {
                status = Some(st.ok());
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                end = End::TimedOut;
                kill_tree(pid, &mut child).await;
                break;
            }
            _ = ticker.tick() => {
                if cancel.is_cancelled() {
                    end = End::Cancelled;
                    kill_tree(pid, &mut child).await;
                    break;
                }
            }
        }
    }
    // Phase 2: drain what is left in the pipe, bounded by a short grace.
    let grace = Instant::now() + DRAIN_GRACE;
    loop {
        tokio::select! {
            chunk = rx.recv() => match chunk {
                Some(bytes) => lines.push(&bytes, &mut output, on_line),
                None => break,
            },
            _ = tokio::time::sleep_until(grace) => break,
        }
    }
    lines.flush(&mut output, on_line);
    let exit_code = match end {
        End::Exited => match status.flatten() {
            Some(s) => s.code(),
            None => child.wait().await.ok().and_then(|s| s.code()),
        },
        _ => None,
    };
    Ok(ShellRun {
        output,
        exit_code,
        end,
    })
}

async fn wait_until(
    child: &mut tokio::process::Child,
    deadline: Instant,
    cancel: &Cancel,
    end: &mut End,
    pid: Option<u32>,
) -> Option<std::process::ExitStatus> {
    loop {
        tokio::select! {
            st = child.wait() => return st.ok(),
            _ = tokio::time::sleep_until(deadline) => {
                *end = End::TimedOut;
                kill_tree(pid, child).await;
                return None;
            }
            _ = tokio::time::sleep(CANCEL_POLL) => {
                if cancel.is_cancelled() {
                    *end = End::Cancelled;
                    kill_tree(pid, child).await;
                    return None;
                }
            }
        }
    }
}

/// Kill the shell and everything it started.
async fn kill_tree(pid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pid {
        #[cfg(windows)]
        {
            let _ = tokio::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        #[cfg(unix)]
        {
            // The shell leads its own process group (process_group(0)).
            let _ = tokio::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}

/// Splits a byte stream into cleaned lines.
#[derive(Default)]
struct LineBuf {
    pending: Vec<u8>,
}

impl LineBuf {
    fn push(&mut self, bytes: &[u8], output: &mut String, on_line: &mut (dyn FnMut(&str) + Send)) {
        self.pending.extend_from_slice(bytes);
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.pending.drain(..=pos).collect();
            let line = clean_line(&String::from_utf8_lossy(&raw[..raw.len() - 1]));
            on_line(&line);
            output.push_str(&line);
            output.push('\n');
        }
    }

    fn flush(&mut self, output: &mut String, on_line: &mut (dyn FnMut(&str) + Send)) {
        if !self.pending.is_empty() {
            let line = clean_line(&String::from_utf8_lossy(&self.pending));
            self.pending.clear();
            if !line.is_empty() {
                on_line(&line);
                output.push_str(&line);
            }
        }
    }
}
