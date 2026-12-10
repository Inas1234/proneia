//! Instruction files, read once at session start the way Claude Code reads
//! `CLAUDE.md`: an optional user-level `~/.prometheus/AGENTS.md` that applies
//! to every project, then the workspace's `AGENTS.md`, or its `CLAUDE.md`
//! when there is no `AGENTS.md` (one of the two, never both).
//!
//! Turn them off with `agent.project_instructions = false`.

use std::path::{Path, PathBuf};

/// Project file names, in the order they are looked for. The first one that
/// exists is used.
pub const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// The user-level file, in the Prometheus home directory.
pub const USER_FILE: &str = "AGENTS.md";
/// Bytes of instructions kept in the prompt, all files together.
pub const MAX_INSTRUCTION_BYTES: usize = 40 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// `~/.prometheus/AGENTS.md`: every project.
    User,
    /// `AGENTS.md` or `CLAUDE.md` in the workspace root.
    Project,
}

/// An instruction file that exists. Found without reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    pub scope: Scope,
    pub path: PathBuf,
    /// How the prompt and the UI name it: `AGENTS.md`, `~/.prometheus/AGENTS.md`.
    pub label: String,
    pub bytes: u64,
}

/// An instruction file as it goes into the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instructions {
    pub file: InstructionFile,
    pub text: String,
    /// Only the head of the file fits under [`MAX_INSTRUCTION_BYTES`].
    pub truncated: bool,
}

/// The instruction files for `workspace`, user-level first. `home` is the
/// Prometheus home (`~/.prometheus`); `None` skips the user-level file.
pub fn find_instruction_files(home: Option<&Path>, workspace: &Path) -> Vec<InstructionFile> {
    let mut out = Vec::new();
    if let Some(home) = home {
        let path = home.join(USER_FILE);
        if let Some(bytes) = file_size(&path) {
            out.push(InstructionFile {
                scope: Scope::User,
                label: tilde(&path),
                path,
                bytes,
            });
        }
    }
    for name in PROJECT_FILES {
        let path = workspace.join(name);
        if let Some(bytes) = file_size(&path) {
            out.push(InstructionFile {
                scope: Scope::Project,
                label: name.to_string(),
                path,
                bytes,
            });
            break;
        }
    }
    out
}

/// Read the instruction files, keeping at most `budget` bytes in all. Files
/// that are empty or unreadable are left out.
pub fn load_instructions(home: Option<&Path>, workspace: &Path, budget: usize) -> Vec<Instructions> {
    let read: Vec<(InstructionFile, String)> = find_instruction_files(home, workspace)
        .into_iter()
        .filter_map(|f| {
            let bytes = std::fs::read(&f.path).ok()?;
            let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
            let text = text.trim().to_string();
            (!text.is_empty()).then_some((f, text))
        })
        .collect();
    let caps = split_budget(&read.iter().map(|(_, t)| t.len()).collect::<Vec<_>>(), budget);
    read.into_iter()
        .zip(caps)
        .map(|((file, text), cap)| {
            if text.len() <= cap {
                return Instructions { file, text, truncated: false };
            }
            Instructions {
                text: head(&text, cap).trim_end().to_string(),
                file,
                truncated: true,
            }
        })
        .collect()
}

/// Per-file caps: everything when it all fits; otherwise each file gets an
/// even share, and what a small file leaves goes to the others.
fn split_budget(sizes: &[usize], budget: usize) -> Vec<usize> {
    let mut caps = vec![0; sizes.len()];
    let mut left = budget;
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| sizes[i]);
    for (n, &i) in order.iter().enumerate() {
        let share = left / (sizes.len() - n);
        caps[i] = sizes[i].min(share);
        left -= caps[i];
    }
    caps
}

/// At most `max` bytes from the start of `text`, ending at a line break when
/// one is in the last quarter, and never inside a character.
fn head(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let cut = &text[..end];
    match cut.rfind('\n') {
        Some(i) if i >= end - end / 4 => &cut[..i],
        _ => cut,
    }
}

/// The prompt section, user-level first. Empty when nothing was loaded.
pub fn instructions_section(files: &[Instructions]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n## Instruction files\n\nThe user and this project's maintainers wrote these for agents working here: build and test commands, conventions, things to avoid. Follow them. Where one conflicts with how chains work, the chain rules above win; the project file wins over the user file.\n",
    );
    for f in files {
        let whose = match f.file.scope {
            Scope::User => "every project",
            Scope::Project => "this project",
        };
        out.push_str(&format!("\n### `{}` ({whose})\n\n{}\n", f.file.label, f.text));
        if f.truncated {
            out.push_str(&format!(
                "\n[Cut here: only the first {} of {} bytes fit. The rest is in `{}`; `read` it when you need it.]\n",
                f.text.len(),
                f.file.bytes,
                read_path(&f.file),
            ));
        }
    }
    out
}

/// A path the model can `read`: relative for project files, absolute for
/// the user file.
fn read_path(f: &InstructionFile) -> String {
    match f.scope {
        Scope::Project => f.label.clone(),
        Scope::User => f.path.display().to_string(),
    }
}

fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

/// `~/.prometheus/AGENTS.md` for a path under the home directory.
fn tilde(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        let parts: Vec<String> = rest
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        return format!("~/{}", parts.join("/"));
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn project_agents_md_is_found_and_included() {
        let ws = tempfile::tempdir().unwrap();
        write(ws.path(), "AGENTS.md", "Run `make check` before finishing.\r\n");
        let got = load_instructions(None, ws.path(), MAX_INSTRUCTION_BYTES);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].file.scope, Scope::Project);
        assert_eq!(got[0].file.label, "AGENTS.md");
        assert_eq!(got[0].text, "Run `make check` before finishing.");
        assert!(!got[0].truncated);
        let s = instructions_section(&got);
        assert!(s.starts_with("\n## Instruction files\n"), "{s}");
        assert!(s.contains("### `AGENTS.md` (this project)\n\nRun `make check` before finishing.\n"), "{s}");
        assert!(!s.contains("Cut here"), "{s}");
    }

    #[test]
    fn agents_md_wins_over_claude_md_and_claude_md_is_the_fallback() {
        let ws = tempfile::tempdir().unwrap();
        write(ws.path(), "CLAUDE.md", "from claude");
        let got = find_instruction_files(None, ws.path());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].label, "CLAUDE.md");

        write(ws.path(), "AGENTS.md", "from agents");
        let got = load_instructions(None, ws.path(), MAX_INSTRUCTION_BYTES);
        assert_eq!(got.len(), 1, "one project file, not both");
        assert_eq!(got[0].file.label, "AGENTS.md");
        assert_eq!(got[0].text, "from agents");
    }

    #[test]
    fn user_file_comes_first() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        write(home.path(), "AGENTS.md", "user rules");
        write(ws.path(), "CLAUDE.md", "project rules");
        let got = load_instructions(Some(home.path()), ws.path(), MAX_INSTRUCTION_BYTES);
        let scopes: Vec<Scope> = got.iter().map(|g| g.file.scope).collect();
        assert_eq!(scopes, vec![Scope::User, Scope::Project]);
        let s = instructions_section(&got);
        let (u, p) = (s.find("user rules").unwrap(), s.find("project rules").unwrap());
        assert!(u < p, "{s}");
        assert!(s.contains("(every project)") && s.contains("### `CLAUDE.md` (this project)"), "{s}");
    }

    #[test]
    fn no_file_no_section() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        assert!(find_instruction_files(Some(home.path()), ws.path()).is_empty());
        assert!(load_instructions(Some(home.path()), ws.path(), MAX_INSTRUCTION_BYTES).is_empty());
        assert_eq!(instructions_section(&[]), "");
        // A blank file is found but adds nothing to the prompt.
        write(ws.path(), "AGENTS.md", "  \n\n");
        assert_eq!(find_instruction_files(None, ws.path()).len(), 1);
        assert!(load_instructions(None, ws.path(), MAX_INSTRUCTION_BYTES).is_empty());
        // A directory with the name is not a file.
        let ws2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(ws2.path().join("AGENTS.md")).unwrap();
        write(ws2.path(), "CLAUDE.md", "x");
        assert_eq!(find_instruction_files(None, ws2.path())[0].label, "CLAUDE.md");
    }

    #[test]
    fn over_the_cap_keeps_the_head_and_says_where_the_rest_is() {
        let ws = tempfile::tempdir().unwrap();
        let body: String = (0..100).map(|i| format!("rule {i:03}: é keep it tidy\n")).collect();
        write(ws.path(), "AGENTS.md", &body);
        let got = load_instructions(None, ws.path(), 500);
        assert!(got[0].truncated);
        assert!(got[0].text.len() <= 500);
        assert!(body.starts_with(&got[0].text));
        assert!(got[0].text.ends_with("keep it tidy"), "cut at a line end: {:?}", got[0].text);
        let s = instructions_section(&got);
        assert!(
            s.contains(&format!("only the first {} of {} bytes fit. The rest is in `AGENTS.md`", got[0].text.len(), body.len())),
            "{s}"
        );
    }

    #[test]
    fn the_cap_is_shared_and_a_small_file_leaves_room_for_a_big_one() {
        assert_eq!(split_budget(&[100, 50], 1000), vec![100, 50]);
        assert_eq!(split_budget(&[100, 5000], 1000), vec![100, 900]);
        assert_eq!(split_budget(&[5000, 5000], 1000), vec![500, 500]);
        assert_eq!(split_budget(&[], 1000), Vec::<usize>::new());

        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        write(home.path(), "AGENTS.md", &"u".repeat(5000));
        write(ws.path(), "AGENTS.md", &"p".repeat(5000));
        let got = load_instructions(Some(home.path()), ws.path(), 1000);
        assert_eq!(got.iter().map(|g| g.text.len()).sum::<usize>(), 1000);
        assert!(got.iter().all(|g| g.truncated));
        let s = instructions_section(&got);
        assert!(s.contains(&format!("The rest is in `{}`", home.path().join("AGENTS.md").display())), "{s}");
    }

    #[test]
    fn head_never_splits_a_character() {
        assert_eq!(head("ééé", 3), "é");
        assert_eq!(head("abc", 10), "abc");
        assert_eq!(head("aaaa\nbbbbbbbbbbbbbbbbbbbbbbbb", 20), "aaaa\nbbbbbbbbbbbbbbb", "no line break near the end");
    }
}
