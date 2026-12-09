//! Hidden-ref git checkpoints.
//!
//! Snapshot: `git add -A -- .` into a private index file and `write-tree`.
//! The tree hash is the checkpoint id. `commit-tree` (parented on the previous
//! checkpoint) and `update-ref refs/prometheus/<task>/<label>` then run in the
//! background, because each git spawn costs tens of milliseconds on Windows;
//! they are awaited before the next checkpoint operation.
//!
//! The private index persists for the whole task, so after the first
//! snapshot (taken at `begin_task`) git only rehashes files whose stat
//! changed.
//!
//! Restore: snapshot the current state the same way, then
//! `read-tree --reset -u <current> <target>`: a two-tree checkout into the
//! private index that rewrites only the files that differ, creates the ones
//! that are missing and deletes (with now-empty directories) the ones the
//! checkpoint lacks. Ignored files are never in either tree, so they are
//! never touched. Unchanged files keep their mtime, so build caches stay warm.
//!
//! Every git call gets an explicit `GIT_DIR`, `GIT_WORK_TREE` and
//! `GIT_INDEX_FILE`, line-ending conversion off, and `--attr-source` set to
//! the empty tree so `.gitattributes` (eol, text, filters such as LFS) cannot
//! alter bytes: a restore is byte-for-byte what the snapshot saw.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, bail};
use async_trait::async_trait;
use prometheus_protocol::{CheckpointBackend, CheckpointId, RestoreSummary};
use tokio::process::Command;
use tokio::sync::Mutex;

/// Paths never checkpointed, on top of `.gitignore` and the user's global
/// excludes: dependency trees, virtual environments, caches and Prometheus's
/// own logs and session files (a restore must never delete those).
///
/// Anchored patterns (`/x`) are relative to the workspace, even when it is a
/// subdirectory of an enclosing repository; see [`workspace_pattern`].
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".nox/",
    ".gradle/",
    ".next/",
    ".nuxt/",
    ".turbo/",
    ".parcel-cache/",
    "/.prometheus/logs/",
    "/.prometheus/sessions/",
];

const AUTHOR: &str = "prometheus";
const AUTHOR_EMAIL: &str = "prometheus@localhost";

/// Checkpoints stored as hidden git refs. See the module docs for the
/// mechanism. Cheap to construct; nothing happens until `begin_task` (or the
/// first `snapshot`, which begins a task with a random id).
pub struct GitCheckpoints {
    workspace: PathBuf,
    git: PathBuf,
    extra_excludes: Vec<String>,
    session: Mutex<Option<Session>>,
}

struct Session {
    task_id: String,
    git_dir: PathBuf,
    work_tree: PathBuf,
    /// Directory the commands run in (the workspace, possibly a subdirectory
    /// of `work_tree`); `add -A -- .` limits snapshots to it.
    cwd: PathBuf,
    shadow: bool,
    /// Private temp dir: index, excludes file, shadow repo.
    tmp: PathBuf,
    index: PathBuf,
    excludes_file: PathBuf,
    empty_tree: Option<String>,
    /// Tree of the last snapshot.
    last_tree: Option<String>,
    /// Commit of the last snapshot, once its background write finished.
    last_commit: Option<String>,
    /// Background `commit-tree` + `update-ref` of the last snapshot; yields
    /// the commit hash. Awaited before the next git operation.
    pending: Option<tokio::task::JoinHandle<anyhow::Result<String>>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

impl GitCheckpoints {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            git: PathBuf::from("git"),
            extra_excludes: Vec::new(),
            session: Mutex::new(None),
        }
    }

    /// Use a specific git binary instead of `git` on PATH.
    pub fn with_git(mut self, git: impl Into<PathBuf>) -> Self {
        self.git = git.into();
        self
    }

    /// Extra gitignore-style patterns to leave out of checkpoints.
    pub fn with_excludes(mut self, patterns: impl IntoIterator<Item = String>) -> Self {
        self.extra_excludes.extend(patterns);
        self
    }

    /// The task id of the active session, if any.
    pub async fn task_id(&self) -> Option<String> {
        self.session
            .lock()
            .await
            .as_ref()
            .map(|s| s.task_id.clone())
    }

    /// Whether the active session uses a shadow repository (non-git workspace).
    pub async fn is_shadow(&self) -> Option<bool> {
        self.session.lock().await.as_ref().map(|s| s.shadow)
    }

    /// The git dir holding the checkpoints of the active session.
    pub async fn git_dir(&self) -> Option<PathBuf> {
        self.session
            .lock()
            .await
            .as_ref()
            .map(|s| s.git_dir.clone())
    }

    async fn open(&self, task_id: &str) -> anyhow::Result<Session> {
        let ws = absolute(&self.workspace)?;
        if !ws.is_dir() {
            bail!("workspace {} is not a directory", ws.display());
        }
        let tmp =
            std::env::temp_dir().join(format!("prometheus-ckpt-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).with_context(|| format!("creating {}", tmp.display()))?;

        let (git_dir, work_tree, prefix, shadow) = match self.detect_repo(&ws).await {
            Some((git_dir, top, prefix)) => (git_dir, top, prefix, false),
            None => {
                let git_dir = tmp.join("shadow.git");
                let out = self
                    .bare_cmd(&ws)
                    .args(["init", "--bare", "--quiet"])
                    .arg(&git_dir)
                    .output()
                    .await
                    .context("running git (is it installed?)")?;
                if !out.status.success() {
                    bail!(
                        "git init of the shadow repository failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                (git_dir, ws.clone(), String::new(), true)
            }
        };

        let excludes_file = tmp.join("exclude");
        // core.excludesFile patterns are relative to the top of the work tree,
        // so workspace-anchored ones get the workspace's path in front.
        let mut excludes: Vec<String> = DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect();
        if ws.join("Cargo.toml").is_file() {
            excludes.push("/target/".into());
        }
        excludes.extend(self.extra_excludes.iter().cloned());
        let mut excludes: Vec<String> = excludes
            .iter()
            .map(|p| workspace_pattern(p, &prefix))
            .collect();
        if let Some(global) = self.global_excludes(&ws).await {
            excludes.push(String::new());
            excludes.push(global);
        }
        std::fs::write(&excludes_file, excludes.join("\n") + "\n")?;

        let mut s = Session {
            task_id: task_id.to_owned(),
            git_dir,
            work_tree,
            cwd: ws,
            shadow,
            index: tmp.join("index"),
            excludes_file,
            tmp,
            empty_tree: None,
            last_tree: None,
            last_commit: None,
            pending: None,
        };
        // The empty tree, written through an empty index. Used as the
        // attribute source so .gitattributes cannot convert bytes.
        let empty_index = s.tmp.join("empty-index");
        let empty = self
            .git_out_with_index(&s, &empty_index, &["write-tree"])
            .await?;
        s.empty_tree = Some(empty);
        // Warm the private index so the first real snapshot only rehashes
        // what changed since the task began.
        self.git_out(&s, &["add", "-A", "--", "."]).await?;
        Ok(s)
    }

    /// `(absolute git dir, top-level work tree, prefix of ws in it)` if `ws`
    /// is inside a git work tree and not ignored by it. The prefix is git's
    /// `--show-prefix`: empty at the top, else like `sub/dir/`.
    async fn detect_repo(&self, ws: &Path) -> Option<(PathBuf, PathBuf, String)> {
        let out = self
            .bare_cmd(ws)
            .args([
                "rev-parse",
                "--is-inside-work-tree",
                "--absolute-git-dir",
                "--show-toplevel",
                "--show-prefix",
            ])
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        if lines.next()? != "true" {
            return None;
        }
        let git_dir = PathBuf::from(lines.next()?);
        let top = PathBuf::from(lines.next()?);
        let prefix = lines.next().unwrap_or("").to_owned();
        // A workspace that the enclosing repo ignores would snapshot as empty;
        // give it a shadow repository instead.
        let top_abs = absolute(&top).unwrap_or_else(|_| top.clone());
        let rel = ws
            .strip_prefix(&top)
            .or_else(|_| ws.strip_prefix(&top_abs))
            .ok()
            .filter(|r| !r.as_os_str().is_empty());
        if let Some(rel) = rel {
            let st = self
                .bare_cmd(&top)
                .args(["check-ignore", "-q", "--"])
                .arg(rel)
                .status()
                .await
                .ok()?;
            if st.success() {
                return None;
            }
        }
        Some((git_dir, top, prefix))
    }

    /// The user's global excludes file contents (core.excludesFile or the
    /// XDG default), so overriding core.excludesFile keeps them in force.
    async fn global_excludes(&self, ws: &Path) -> Option<String> {
        let out = self
            .bare_cmd(ws)
            .args(["config", "--path", "--get", "core.excludesFile"])
            .output()
            .await
            .ok()?;
        let path = if out.status.success() {
            PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
        } else {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| home_dir().map(|h| h.join(".config")))?;
            base.join("git").join("ignore")
        };
        std::fs::read_to_string(path).ok()
    }

    /// A git command with the inherited git environment scrubbed.
    fn bare_cmd(&self, cwd: &Path) -> Command {
        let mut c = Command::new(&self.git);
        c.current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for v in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_NAMESPACE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_COMMON_DIR",
            "GIT_PREFIX",
            "GIT_ATTR_SOURCE",
        ] {
            c.env_remove(v);
        }
        c.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    }

    fn cmd(&self, s: &Session, index: &Path) -> Command {
        let mut c = self.bare_cmd(&s.cwd);
        c.env("GIT_DIR", &s.git_dir)
            .env("GIT_WORK_TREE", &s.work_tree)
            .env("GIT_INDEX_FILE", index)
            .env("GIT_AUTHOR_NAME", AUTHOR)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_NAME", AUTHOR)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL);
        let mut excl = std::ffi::OsString::from("core.excludesFile=");
        excl.push(&s.excludes_file);
        c.args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.eol=lf",
        ])
        .args([
            "-c",
            "core.splitIndex=false",
            "-c",
            "core.untrackedCache=true",
            "-c",
            "core.quotePath=false",
        ])
        .args([
            "-c",
            "advice.addEmbeddedRepo=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ])
        .arg("-c")
        .arg(excl);
        if cfg!(windows) {
            c.args(["-c", "core.longpaths=true", "-c", "core.fscache=true"]);
        }
        if let Some(t) = &s.empty_tree {
            c.arg(format!("--attr-source={t}"));
        }
        c
    }

    async fn git_out(&self, s: &Session, args: &[&str]) -> anyhow::Result<String> {
        self.git_out_with_index(s, &s.index, args).await
    }

    async fn git_out_with_index(
        &self,
        s: &Session,
        index: &Path,
        args: &[&str],
    ) -> anyhow::Result<String> {
        let out = self
            .cmd(s, index)
            .args(args)
            .output()
            .await
            .with_context(|| format!("running git {}", args.join(" ")))?;
        if !out.status.success() {
            bail!(
                "git {} failed ({}): {}",
                args.first().copied().unwrap_or(""),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
    }

    /// Stage the workspace into the private index and write its tree.
    async fn current_tree(&self, s: &Session) -> anyhow::Result<String> {
        self.git_out(s, &["add", "-A", "--", "."]).await?;
        self.git_out(s, &["write-tree"]).await
    }

    async fn ensure_session<'a>(
        &self,
        guard: &'a mut Option<Session>,
    ) -> anyhow::Result<&'a mut Session> {
        if guard.is_none() {
            let id = format!("auto-{}", uuid::Uuid::new_v4().simple());
            *guard = Some(self.open(&id).await?);
        }
        guard.as_mut().context("no checkpoint session")
    }

    /// Wait for the previous snapshot's background commit and ref write.
    async fn settle(&self, s: &mut Session) -> anyhow::Result<()> {
        if let Some(h) = s.pending.take() {
            match h.await {
                Ok(Ok(commit)) => s.last_commit = Some(commit),
                Ok(Err(e)) => return Err(e.context("writing checkpoint ref")),
                Err(e) => bail!("checkpoint ref task failed: {e}"),
            }
        }
        Ok(())
    }

    async fn delete_refs(&self, s: &Session) -> anyhow::Result<()> {
        if s.shadow {
            return Ok(()); // the whole shadow repo goes with the temp dir
        }
        let prefix = format!("refs/prometheus/{}/", sanitize_ref(&s.task_id));
        let refs = self
            .git_out(s, &["for-each-ref", "--format=%(refname)", &prefix])
            .await?;
        let script: String = refs
            .lines()
            .filter(|l| !l.is_empty())
            .map(|r| format!("delete {r}\n"))
            .collect();
        if script.is_empty() {
            return Ok(());
        }
        let mut c = self.cmd(s, &s.index);
        c.args(["update-ref", "--stdin"]).stdin(Stdio::piped());
        run_with_stdin(c, script).await
    }
}

#[async_trait]
impl CheckpointBackend for GitCheckpoints {
    async fn begin_task(&self, task_id: &str) -> anyhow::Result<()> {
        let mut guard = self.session.lock().await;
        if let Some(mut old) = guard.take() {
            let _ = self.settle(&mut old).await;
            let _ = self.delete_refs(&old).await;
        }
        *guard = Some(self.open(task_id).await?);
        Ok(())
    }

    async fn snapshot(&self, label: &str) -> anyhow::Result<CheckpointId> {
        let mut guard = self.session.lock().await;
        let s = self.ensure_session(&mut guard).await?;
        let _ = self.settle(s).await;
        let tree = self.current_tree(s).await?;
        // The tree hash is the checkpoint id. The commit (for metadata and a
        // readable history) and the ref are written in the background so a
        // snapshot costs two git calls on the hot path.
        let refname = format!(
            "refs/prometheus/{}/{}",
            sanitize_ref(&s.task_id),
            sanitize_ref(label)
        );
        let reuse = if s.last_tree.as_deref() == Some(tree.as_str()) {
            s.last_commit.clone()
        } else {
            None
        };
        let commit_cmd = match reuse {
            Some(_) => None,
            None => {
                let mut c = self.cmd(s, &s.index);
                c.args([
                    "commit-tree",
                    "--no-gpg-sign",
                    &tree,
                    "-m",
                    &format!("prometheus checkpoint {label}"),
                ]);
                if let Some(p) = &s.last_commit {
                    c.args(["-p", p]);
                }
                Some(c)
            }
        };
        let mut ref_cmd = self.cmd(s, &s.index);
        ref_cmd
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped());
        s.pending = Some(tokio::spawn(async move {
            let commit = match (reuse, commit_cmd) {
                (Some(c), _) => c,
                (None, Some(mut cmd)) => {
                    let out = cmd.output().await.context("running git commit-tree")?;
                    if !out.status.success() {
                        bail!(
                            "git commit-tree failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        );
                    }
                    String::from_utf8_lossy(&out.stdout).trim().to_owned()
                }
                (None, None) => bail!("nothing to commit"),
            };
            run_with_stdin(ref_cmd, format!("update {refname} {commit}\n")).await?;
            Ok(commit)
        }));
        s.last_tree = Some(tree.clone());
        Ok(CheckpointId(tree))
    }

    async fn restore(&self, id: &CheckpointId) -> anyhow::Result<RestoreSummary> {
        let mut guard = self.session.lock().await;
        let s = self.ensure_session(&mut guard).await?;
        let _ = self.settle(s).await;
        let target = if is_hex_id(&id.0) {
            id.0.clone()
        } else {
            bail!("invalid checkpoint id {id}")
        };
        let current = self.current_tree(s).await?;
        if current == target {
            return Ok(RestoreSummary::default());
        }
        // Counting and checking out are independent; run them together.
        let tree_arg = format!("{target}^{{tree}}");
        let diff_args = [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            &current,
            &tree_arg,
        ];
        let read_args = ["read-tree", "--reset", "-u", &current, &tree_arg];
        let (diff, checkout) =
            tokio::join!(self.git_out(s, &diff_args), self.git_out(s, &read_args));
        checkout.with_context(|| format!("restoring checkpoint {id}"))?;
        let diff = diff?;
        let mut summary = RestoreSummary::default();
        let mut parts = diff.split('\0').filter(|p| !p.is_empty());
        while let (Some(status), Some(_path)) = (parts.next(), parts.next()) {
            match status.chars().next() {
                Some('D') => summary.files_removed += 1,
                Some(_) => summary.files_restored += 1,
                None => {}
            }
        }
        Ok(summary)
    }

    async fn end_task(&self) -> anyhow::Result<()> {
        let mut guard = self.session.lock().await;
        if let Some(mut s) = guard.take() {
            let settled = self.settle(&mut s).await;
            let res = self.delete_refs(&s).await.and(settled);
            drop(s); // removes the temp dir (and shadow repo)
            res?;
        }
        Ok(())
    }
}

async fn run_with_stdin(mut cmd: Command, input: String) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut child = cmd.spawn().context("running git update-ref")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).await?;
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!(
            "git update-ref --stdin failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Rebase a gitignore pattern written relative to the workspace onto the top
/// of the work tree, given the workspace's `--show-prefix` (`""` or `a/b/`).
/// Only anchored patterns (a `/` at the start or in the middle) change;
/// `node_modules/` and `*.pyc` already match at any depth.
fn workspace_pattern(pattern: &str, prefix: &str) -> String {
    if prefix.is_empty() || pattern.is_empty() || pattern.starts_with('#') {
        return pattern.to_owned();
    }
    let (neg, body) = match pattern.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", pattern),
    };
    if !body.trim_end_matches('/').contains('/') {
        return pattern.to_owned();
    }
    let mut out = String::from(neg);
    for c in prefix.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '!' | '#' | ' ') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push_str(body.strip_prefix('/').unwrap_or(body));
    out
}

fn is_hex_id(s: &str) -> bool {
    (4..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Turn any label into a single valid ref-name component.
fn sanitize_ref(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.contains("..") {
        out = out.replace("..", ".");
    }
    let mut out = out.trim_matches('.').to_owned();
    if out.ends_with(".lock") {
        out.push('_');
    }
    if out.is_empty() { "x".into() } else { out }
}

/// Absolute path without Windows verbatim (`\\?\`) prefixes, which git
/// does not understand.
fn absolute(p: &Path) -> anyhow::Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    let s = out.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => Ok(PathBuf::from(rest)),
        _ => Ok(out),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_ref_components() {
        assert_eq!(sanitize_ref("c3-s1"), "c3-s1");
        assert_eq!(sanitize_ref("step 1/a..b"), "step-1-a.b");
        assert_eq!(sanitize_ref(".x.lock"), "x.lock_");
        assert_eq!(sanitize_ref(""), "x");
    }

    #[test]
    fn rebases_anchored_patterns_onto_the_workspace_prefix() {
        let p = "loop compare/run[1]/";
        assert_eq!(
            workspace_pattern("/.prometheus/sessions/", p),
            r"loop\ compare/run\[1\]/.prometheus/sessions/"
        );
        assert_eq!(workspace_pattern("!/keep/me", "a/"), "!a/keep/me");
        assert_eq!(workspace_pattern("build/out", "a/"), "a/build/out");
        assert_eq!(workspace_pattern("node_modules/", p), "node_modules/");
        assert_eq!(workspace_pattern("*.pyc", p), "*.pyc");
        assert_eq!(workspace_pattern("# note", p), "# note");
        assert_eq!(workspace_pattern("/.prometheus/logs/", ""), "/.prometheus/logs/");
    }
}
