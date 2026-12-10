//! What the welcome card and status rows show: model, route, cwd, git branch,
//! instruction files and the last finished task in this workspace.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use prometheus_core::instructions::{MAX_INSTRUCTION_BYTES, find_instruction_files, load_instructions};
use prometheus_core::session::{SessionRecord, list_sessions, read_records, session_path};
use prometheus_core::{Agent, Settings, prometheus_home};
use prometheus_models::display::{display_name, route_label};
use prometheus_protocol::Event;
use prometheus_tui::{LastTask, SessionInfo};

/// Current branch from `.git/HEAD`; a detached HEAD gives its first 7 chars.
/// A `.git` file (worktree) is followed to its gitdir. Any error is `None`.
pub fn git_branch(workspace: &Path) -> Option<String> {
    let dot_git = workspace.join(".git");
    let git_dir = if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
        let p = PathBuf::from(target);
        if p.is_absolute() { p } else { workspace.join(p) }
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref:") {
        let r = r.trim();
        return Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string());
    }
    (head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit())).then(|| head[..7].to_string())
}

/// The newest session (by mtime) that has a `TaskFinished`: its last one,
/// with turns and baseline as the delta from the previous `TaskFinished`.
pub fn last_task(workspace: &Path) -> Option<LastTask> {
    for id in list_sessions(workspace) {
        let path = session_path(workspace, &id);
        let Ok(records) = read_records(&path) else { continue };
        let mut prev = (0u32, 0u32);
        let mut found = None;
        for r in records {
            if let SessionRecord::Event(Event::TaskFinished { summary, stats }) = r {
                let cur = (stats.turns, stats.turns + stats.turns_saved);
                found = Some(LastTask {
                    summary,
                    turns: cur.0.saturating_sub(prev.0),
                    baseline: cur.1.saturating_sub(prev.1),
                    age: String::new(),
                });
                prev = cur;
            }
        }
        if let Some(mut t) = found {
            let secs = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .map_or(0, |d| d.as_secs());
            t.age = age_label(secs);
            return Some(t);
        }
    }
    None
}

fn age_label(secs: u64) -> String {
    let plural = |n: u64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => plural(secs / 60, "minute"),
        3600..=86_399 => plural(secs / 3600, "hour"),
        86_400..=172_799 => "yesterday".into(),
        _ => plural(secs / 86_400, "day"),
    }
}

fn short_cwd(workspace: &Path) -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    if let Some(home) = home
        && let Ok(rest) = workspace.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display().to_string().replace('\\', "/"))
        };
    }
    workspace.display().to_string()
}

/// Everything the UI shows about the session. With an agent, its resolved
/// model and context window win over the configured spec. `last_task` is
/// read once at startup with [`last_task`] (only the welcome card uses it),
/// so refreshes don't rescan the sessions folder.
pub fn session_info(
    settings: &Settings,
    agent: Option<&Agent>,
    workspace: &Path,
    last_task: Option<&LastTask>,
) -> SessionInfo {
    let spec = &settings.config.model;
    let model_part = spec.split_once(':').map_or(spec.as_str(), |(_, m)| m);
    let model = agent.map(|a| a.model());
    let resolved = model.as_ref().and_then(|m| m.resolved_model());
    let (route, auth) = route_label(spec);
    SessionInfo {
        model_display: display_name(resolved.as_deref().unwrap_or(model_part)),
        route,
        auth: auth.to_string(),
        cwd: short_cwd(workspace),
        branch: git_branch(workspace),
        context_window: model.as_ref().map(|m| m.context_window()),
        last_task: last_task.cloned(),
        instructions: instruction_labels(settings, prometheus_home().as_deref(), workspace),
    }
}

/// Labels of the instruction files a new session puts in its prompt,
/// user-level first. Only looks at file sizes, so it is cheap to refresh.
pub fn instruction_labels(settings: &Settings, home: Option<&Path>, workspace: &Path) -> Vec<String> {
    if !settings.agent.project_instructions {
        return Vec::new();
    }
    find_instruction_files(home, workspace)
        .into_iter()
        .filter(|f| f.bytes > 0)
        .map(|f| f.label)
        .collect()
}

/// The `instructions` line of `prometheus status`.
pub fn instructions_status(settings: &Settings, home: Option<&Path>, workspace: &Path) -> String {
    if !settings.agent.project_instructions {
        return "off (agent.project_instructions = false)".into();
    }
    let loaded = load_instructions(home, workspace, MAX_INSTRUCTION_BYTES);
    if loaded.is_empty() {
        return "none (add AGENTS.md or CLAUDE.md to the workspace)".into();
    }
    loaded
        .iter()
        .map(|i| {
            if i.truncated {
                format!(
                    "{} (cut to {} of {} bytes)",
                    i.file.label,
                    i.text.len(),
                    i.file.bytes
                )
            } else {
                i.file.label.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_protocol::event::SessionStats;

    fn repo(head: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        std::fs::write(d.path().join(".git/HEAD"), head).unwrap();
        d
    }

    #[test]
    fn branch_from_head() {
        let d = repo("ref: refs/heads/fix/x\n");
        assert_eq!(git_branch(d.path()).as_deref(), Some("fix/x"));
    }

    #[test]
    fn detached_head_short_sha() {
        let d = repo("0123456789abcdef0123456789abcdef01234567\n");
        assert_eq!(git_branch(d.path()).as_deref(), Some("0123456"));
    }

    #[test]
    fn no_repo_no_branch() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(git_branch(d.path()), None);
    }

    #[test]
    fn worktree_gitdir_file_followed() {
        let d = tempfile::tempdir().unwrap();
        let gitdir = d.path().join("main/.git/worktrees/w");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feat/w\n").unwrap();
        let ws = d.path().join("w");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        assert_eq!(git_branch(&ws).as_deref(), Some("feat/w"));
    }

    fn finished(summary: &str, turns: u32, saved: u32) -> String {
        let e = Event::TaskFinished {
            summary: summary.into(),
            stats: SessionStats { turns, turns_saved: saved, ..Default::default() },
        };
        serde_json::to_string(&e).unwrap()
    }

    #[test]
    fn last_task_uses_delta() {
        let ws = tempfile::tempdir().unwrap();
        let p = session_path(ws.path(), "s1");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body = format!("{}\n{}\n", finished("first", 3, 5), finished("second", 7, 12));
        std::fs::write(&p, body).unwrap();
        let t = last_task(ws.path()).unwrap();
        assert_eq!(t.summary, "second");
        assert_eq!(t.turns, 4);
        assert_eq!(t.baseline, 19 - 8);
        assert_eq!(t.age, "just now");
    }

    #[test]
    fn no_sessions_no_last_task() {
        let ws = tempfile::tempdir().unwrap();
        assert_eq!(last_task(ws.path()), None);
    }

    #[test]
    fn ages() {
        assert_eq!(age_label(30), "just now");
        assert_eq!(age_label(60), "1 minute ago");
        assert_eq!(age_label(7200), "2 hours ago");
        assert_eq!(age_label(90_000), "yesterday");
        assert_eq!(age_label(3 * 86_400), "3 days ago");
    }

    #[test]
    fn instruction_files_in_status_and_welcome() {
        let mut settings = Settings {
            config: prometheus_protocol::Config::default(),
            agent: prometheus_core::AgentOptions::default(),
            model_set: false,
        };
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let none = instructions_status(&settings, Some(home.path()), ws.path());
        assert!(none.starts_with("none"), "{none}");
        assert!(instruction_labels(&settings, Some(home.path()), ws.path()).is_empty());

        std::fs::write(home.path().join("AGENTS.md"), "user").unwrap();
        std::fs::write(ws.path().join("CLAUDE.md"), "x".repeat(MAX_INSTRUCTION_BYTES + 10)).unwrap();
        let s = instructions_status(&settings, Some(home.path()), ws.path());
        let labels = instruction_labels(&settings, Some(home.path()), ws.path());
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert!(labels[0].ends_with("AGENTS.md"), "user-level first: {labels:?}");
        assert_eq!(labels[1], "CLAUDE.md");
        let cut = format!("CLAUDE.md (cut to {} of {} bytes)", MAX_INSTRUCTION_BYTES - 4, MAX_INSTRUCTION_BYTES + 10);
        assert_eq!(s, format!("{}, {cut}", labels[0]));

        settings.agent.project_instructions = false;
        assert!(instructions_status(&settings, Some(home.path()), ws.path()).starts_with("off"));
        assert!(instruction_labels(&settings, Some(home.path()), ws.path()).is_empty());
    }
}
