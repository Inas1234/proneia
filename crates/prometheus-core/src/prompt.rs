//! The stable system prefix: `prompts/system.md` rendered once per session
//! with the protocol, the current chain cap, extension tools/predicates, the
//! instruction files (`AGENTS.md`), the repo map and the workspace notes.
//! Rendered once and reused byte for byte,
//! so the provider's prefix cache hits on every turn.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use prometheus_protocol::{Config, PredicateSpec, SideEffect, Tier, ToolSpec};

use crate::instructions::{Instructions, instructions_section};

/// The template, embedded at compile time.
pub const SYSTEM_TEMPLATE: &str = include_str!("../prompts/system.md");

/// Lines of repo map kept in the prompt.
pub const REPO_MAP_LINES: usize = 200;
/// Most recent note lines kept in the prompt.
pub const NOTES_PROMPT_LINES: usize = 100;

/// Everything the template needs.
pub struct PromptInputs<'a> {
    pub workspace: &'a Path,
    pub config: &'a Config,
    pub tier: Tier,
    /// Steps per chain at session start.
    pub chain_cap: u32,
    pub tools: &'a [ToolSpec],
    pub predicates: &'a [PredicateSpec],
    /// `(extension name, system prompt text)`.
    pub extension_prompts: &'a [(String, String)],
    pub repo_map: Option<&'a str>,
    pub notes: Option<&'a str>,
    /// `AGENTS.md` / `CLAUDE.md`, user-level first; empty for none.
    pub instructions: &'a [Instructions],
    /// The model has its own web search tool (server-side, within a call).
    pub native_web_search: bool,
}

pub fn render_system_prompt(p: &PromptInputs<'_>) -> String {
    let vars: [(&str, String); 13] = [
        ("{{workspace}}", p.workspace.display().to_string()),
        ("{{os}}", os_name().to_string()),
        ("{{shell}}", shell_name().to_string()),
        ("{{chain_cap}}", p.chain_cap.to_string()),
        ("{{final_checks}}", final_checks(&p.config.final_checks)),
        ("{{delivery}}", delivery(p.tier, p.chain_cap)),
        ("{{tools_section}}", tools_section(p.tools, p.native_web_search)),
        ("{{predicates_section}}", predicates_section(p.predicates)),
        (
            "{{notes_section}}",
            section("Notes from earlier sessions", notes_intro(), p.notes),
        ),
        (
            "{{repo_map_section}}",
            section("Repository files", "", p.repo_map),
        ),
        (
            "{{extensions_section}}",
            extensions_section(p.extension_prompts),
        ),
        (
            "{{append_section}}",
            append_section(p.config.system_prompt_append.as_deref()),
        ),
        ("{{hard_max}}", p.config.chain.max_steps.to_string()),
    ];
    let mut out = SYSTEM_TEMPLATE.replace("\r\n", "\n");
    for (k, v) in &vars {
        out = out.replace(k, v);
    }
    // Last, so text in the files is never taken for a placeholder. It sits
    // after the fixed template, so the cached prefix is the same either way.
    out = out.replace(
        "{{instructions_section}}",
        &instructions_section(p.instructions),
    );
    let mut out = out.trim_end().to_string();
    out.push('\n');
    out
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

/// Mirrors the executor's rule: bash when on PATH, else PowerShell on
/// Windows, else sh.
fn shell_name() -> &'static str {
    if on_path("bash") {
        "bash (`bash -c`)"
    } else if cfg!(windows) {
        "PowerShell (`powershell -NoProfile -Command`)"
    } else {
        "sh (`sh -c`)"
    }
}

fn on_path(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{bin}.exe"), format!("{bin}.cmd")]
    } else {
        vec![bin.to_string()]
    };
    std::env::split_paths(&path).any(|dir| names.iter().any(|n| dir.join(n).is_file()))
}

fn final_checks(checks: &[String]) -> String {
    if checks.is_empty() {
        "none are configured, so run the relevant tests yourself in the chain before `finish`."
            .into()
    } else {
        let list: Vec<String> = checks.iter().map(|c| format!("`{c}`")).collect();
        format!(
            "{}. Run the quicker targeted checks yourself first.",
            list.join(", ")
        )
    }
}

fn delivery(tier: Tier, cap: u32) -> String {
    let how = match tier {
        Tier::Tool => {
            "Act by calling the `run_chain` tool, once per reply, with one chain as its input. Don't write the chain as text."
        }
        Tier::Schema => {
            "Act by replying with one chain as a single JSON object that follows the chain schema."
        }
        Tier::Text => {
            "Act by replying with exactly one fenced ```json block holding one chain. Nothing may follow the block; one short line before it is fine."
        }
    };
    if cap <= 1 {
        format!(
            "{how}\n\nThe cap is currently 1, so send exactly one step per chain. The worked examples below show longer chains only to teach the format."
        )
    } else {
        how.to_string()
    }
}

fn side_effect_text(s: SideEffect) -> &'static str {
    match s {
        SideEffect::ReadOnly => "no",
        SideEffect::Reversible => "yes",
        SideEffect::Compensable => "yes (not undoable)",
        SideEffect::Irreversible => "irreversible: send alone",
    }
}

fn tools_section(tools: &[ToolSpec], native_web_search: bool) -> String {
    let mut out = String::new();
    for t in tools {
        let fields = schema_fields(&t.args_schema);
        let expect = if t.observe {
            "optional; the output comes back to you"
        } else if t.side_effect.is_mutating() {
            "required"
        } else {
            "optional"
        };
        out.push_str(&format!(
            "| `{}` | {} | {} | {} |\n",
            t.name,
            if fields.is_empty() {
                "see description".to_string()
            } else {
                fields
            },
            side_effect_text(t.side_effect),
            expect
        ));
    }
    if tools.is_empty() {
        out.push_str(&web_guidance(tools, native_web_search));
        return out;
    }
    out.push_str("\nExtension steps:\n");
    for t in tools {
        out.push_str(&format!("- `{}`: {}\n", t.name, one_line(&t.description)));
    }
    out.push_str(&web_guidance(tools, native_web_search));
    out
}

/// How to use the built-in web steps (`prometheus-web`) and the model's own
/// web search, when offered.
fn web_guidance(tools: &[ToolSpec], native_web_search: bool) -> String {
    let has = |name: &str| tools.iter().any(|t| t.name == name);
    let (fetch, search) = (has("fetch"), has("search"));
    if !fetch && !search && !native_web_search {
        return String::new();
    }
    let mut out = String::from("\nWeb access:\n");
    if native_web_search {
        out.push_str(
            "- You have a `web_search` tool of your own, next to `run_chain`. Use it in this same reply, before \
             you write the chain, when the task needs facts you do not have: current versions, API details, \
             error messages, documentation. Its results come back to you right away, so the chain can use \
             them without ending early. Prefer official sources: the project's own documentation and \
             repository, the language or package registry docs, release notes and changelogs, over blogs, \
             forums and copies. Do not search for what the workspace already tells you.\n",
        );
    }
    if search {
        out.push_str(
            "- To look something up, `search` first, then `fetch` the best result. Prefer official sources: \
             the project's own documentation and repository, the language or package registry docs (docs.rs, \
             pkg.go.dev, MDN, ...), release notes and changelogs, over blogs, forums and copies.\n",
        );
    }
    if fetch {
        out.push_str(
            "- `fetch` returns a page as markdown, and JSON or plain text as it is. A long page shows its first \
             lines and saves the whole text under `.prometheus/logs/web/`: `read` that file with `lines`, or \
             `fetch` again with `lines` or a CSS `selector`, for the rest. Use `fetch`, not `curl`, to read web \
             pages and APIs.\n",
        );
    }
    if fetch || search {
        out.push_str(
            "- Web steps change nothing, but you see their output only when the chain ends. End the chain after \
             them when the next steps depend on what they find.\n",
        );
    }
    out
}

/// `a`, `b`, optional `c` from a JSON schema's properties.
fn schema_fields(schema: &serde_json::Value) -> String {
    let Some(props) = schema.get("properties").and_then(|p| p.as_object()) else {
        return String::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut names: Vec<&String> = props.keys().collect();
    names.sort_by_key(|n| (!required.contains(&n.as_str()), n.to_string()));
    names
        .iter()
        .map(|n| {
            if required.contains(&n.as_str()) {
                format!("`{n}`")
            } else {
                format!("optional `{n}`")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn predicates_section(preds: &[PredicateSpec]) -> String {
    let mut out = String::new();
    for p in preds {
        let on = if p.applies_to.is_empty() {
            "any".to_string()
        } else {
            p.applies_to
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "| `\"{}\": ...` | {} | {} |\n",
            p.name,
            on,
            one_line(&p.description)
        ));
    }
    out
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn notes_intro() -> &'static str {
    "Each line records something that surprised an earlier run in this repository: `step: expected X, got Y`. Don't repeat those guesses."
}

fn section(title: &str, intro: &str, body: Option<&str>) -> String {
    let Some(body) = body.map(str::trim).filter(|b| !b.is_empty()) else {
        return String::new();
    };
    let mut out = format!("\n## {title}\n\n");
    if !intro.is_empty() {
        out.push_str(intro);
        out.push_str("\n\n");
    }
    out.push_str(body);
    out.push('\n');
    out
}

fn extensions_section(prompts: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, text) in prompts {
        let text = text.trim();
        if !text.is_empty() {
            out.push_str(&format!("\n## From extension `{name}`\n\n{text}\n"));
        }
    }
    out
}

fn append_section(text: Option<&str>) -> String {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("\n## Project instructions\n\n{t}\n"),
        None => String::new(),
    }
}

// --- notes -----------------------------------------------------------------

/// The last [`NOTES_PROMPT_LINES`] non-empty lines of `<ws>/.prometheus/notes.md`.
pub fn load_notes(workspace: &Path) -> Option<String> {
    let text = std::fs::read_to_string(crate::notes::notes_path(workspace)).ok()?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(NOTES_PROMPT_LINES);
    Some(lines[start..].join("\n"))
}

// --- repo map --------------------------------------------------------------

/// Files in the workspace (`git ls-files`, or a walk honoring `.gitignore`),
/// collapsed to at most `max_lines` lines.
pub fn repo_map(workspace: &Path, max_lines: usize) -> Option<String> {
    let mut files = git_files(workspace).unwrap_or_else(|| walk_files(workspace));
    if files.is_empty() {
        return None;
    }
    files.sort();
    files.dedup();
    Some(render_map(&files, max_lines))
}

fn git_files(ws: &Path) -> Option<Vec<String>> {
    let out = Command::new("git")
        .args([
            "-c",
            "core.quotepath=off",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(ws)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let files: Vec<String> = text
        .split('\0')
        .filter(|s| !s.is_empty())
        // Deleted-but-tracked files still show up in --cached.
        .filter(|s| ws.join(s).exists())
        .map(str::to_owned)
        .collect();
    Some(files)
}

const ALWAYS_SKIP: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".prometheus",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    ".next",
    ".turbo",
    "dist",
    "build",
    ".idea",
    ".vscode",
    ".DS_Store",
];

/// Minimal `.gitignore` support for non-git workspaces: plain names, `dir/`,
/// `*.ext` and leading-`/` anchors, from the top-level file only.
struct Ignore {
    names: Vec<String>,
    dirs: Vec<String>,
    suffixes: Vec<String>,
    anchored: Vec<String>,
}

impl Ignore {
    fn load(ws: &Path) -> Ignore {
        let mut ig = Ignore {
            names: vec![],
            dirs: vec![],
            suffixes: vec![],
            anchored: vec![],
        };
        let Ok(text) = std::fs::read_to_string(ws.join(".gitignore")) else {
            return ig;
        };
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with('!') {
                continue;
            }
            if let Some(a) = l.strip_prefix('/') {
                ig.anchored.push(a.trim_end_matches('/').to_string());
            } else if let Some(ext) = l.strip_prefix("*.") {
                if !ext.contains(['*', '/', '?', '[']) {
                    ig.suffixes.push(format!(".{ext}"));
                }
            } else if let Some(d) = l.strip_suffix('/') {
                if !d.contains(['*', '?', '[']) {
                    ig.dirs.push(d.to_string());
                }
            } else if !l.contains(['*', '?', '[']) {
                ig.names.push(l.to_string());
            }
        }
        ig
    }

    fn skip(&self, rel: &str, name: &str, is_dir: bool) -> bool {
        ALWAYS_SKIP.contains(&name)
            || self.names.iter().any(|n| n == name || n == rel)
            || (is_dir && self.dirs.iter().any(|d| d == name || d == rel))
            || self.anchored.iter().any(|a| a == rel)
            || (!is_dir && self.suffixes.iter().any(|s| name.ends_with(s.as_str())))
    }
}

fn walk_files(ws: &Path) -> Vec<String> {
    const LIMIT: usize = 20_000;
    let ig = Ignore::load(ws);
    let mut out = Vec::new();
    let mut stack = vec![(ws.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ig.skip(&child_rel, &name, ft.is_dir()) {
                continue;
            }
            if ft.is_dir() {
                stack.push((e.path(), child_rel));
            } else {
                out.push(child_rel);
                if out.len() >= LIMIT {
                    return out;
                }
            }
        }
    }
    out
}

/// Render sorted paths, listing files up to the deepest directory level that
/// fits in `max_lines`; deeper directories collapse to `dir/ (N files)`.
pub fn render_map(files: &[String], max_lines: usize) -> String {
    let max_lines = max_lines.max(2);
    let depth = files
        .iter()
        .map(|f| f.split('/').count())
        .max()
        .unwrap_or(1);
    let header = format!("{} files", files.len());
    for d in (1..=depth).rev() {
        let lines = map_at_depth(files, d);
        if lines.len() < max_lines {
            return format!("{header}\n{}", lines.join("\n"));
        }
    }
    let lines = map_at_depth(files, 1);
    let keep = max_lines - 2;
    format!(
        "{header}\n{}\n... ({} more entries)",
        lines[..keep].join("\n"),
        lines.len() - keep
    )
}

fn map_at_depth(files: &[String], depth: usize) -> Vec<String> {
    let mut entries: BTreeMap<String, usize> = BTreeMap::new();
    for f in files {
        let parts: Vec<&str> = f.split('/').collect();
        if parts.len() <= depth {
            entries.insert(f.clone(), 0);
        } else {
            let dir = format!("{}/", parts[..depth].join("/"));
            *entries.entry(dir).or_insert(0) += 1;
        }
    }
    entries
        .into_iter()
        .map(|(k, n)| match n {
            0 => k,
            1 => format!("{k} (1 file)"),
            n => format!("{k} ({n} files)"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_protocol::{Chain, StepKind};
    use serde_json::json;

    fn inputs<'a>(ws: &'a Path, config: &'a Config, tier: Tier, cap: u32) -> PromptInputs<'a> {
        PromptInputs {
            workspace: ws,
            config,
            tier,
            chain_cap: cap,
            tools: &[],
            predicates: &[],
            extension_prompts: &[],
            repo_map: None,
            notes: None,
            instructions: &[],
            native_web_search: false,
        }
    }

    #[test]
    fn predicate_lists_per_step_kind_match_the_validator() {
        use prometheus_protocol::StepKind;
        use prometheus_protocol::expect::predicate_kind_error;
        let config = Config::default();
        let p = render_system_prompt(&inputs(Path::new("/ws"), &config, Tier::Tool, 8));
        let all = [
            "exit",
            "exit_nonzero",
            "contains",
            "not_contains",
            "matches",
            "tests",
            "applied",
            "file_exists",
            "max_lines_changed",
        ];
        for kind in [StepKind::Write, StepKind::Edit, StepKind::Shell, StepKind::Read] {
            let head = format!("- `{}`: ", kind.as_str());
            let line = p
                .lines()
                .find(|l| l.starts_with(&head))
                .unwrap_or_else(|| panic!("no predicate list for {kind:?}"));
            let listed: Vec<&str> = line[head.len()..]
                .trim_end_matches('.')
                .split(", ")
                .map(|n| n.trim_matches('`'))
                .collect();
            let fits: Vec<&str> = all
                .iter()
                .copied()
                .filter(|n| predicate_kind_error(n, kind).is_none())
                .collect();
            assert_eq!(listed, fits, "{kind:?}");
        }
        assert!(p.contains("`node -e \"...\" || echo NO_NODE`"));
    }

    #[test]
    fn every_placeholder_is_filled_and_examples_parse_as_chains() {
        let config = Config::default();
        for tier in [Tier::Tool, Tier::Schema, Tier::Text] {
            let p = render_system_prompt(&inputs(Path::new("/ws"), &config, tier, 8));
            assert!(!p.contains("{{"), "unfilled placeholder in {tier:?} prompt");
            assert!(p.contains("at most **8**"));
        }
        let p = render_system_prompt(&inputs(Path::new("/ws"), &config, Tier::Tool, 8));
        // Every ```json block that holds steps must be a valid chain.
        let mut n = 0;
        for block in p.split("```json\n").skip(1) {
            let body = block.split("```").next().unwrap();
            let v: serde_json::Value =
                serde_json::from_str(body).unwrap_or_else(|e| panic!("bad json {e}: {body}"));
            if v["steps"][0]
                .get("expect")
                .is_some_and(|e| e.as_object().unwrap().is_empty())
            {
                continue; // the format skeleton
            }
            Chain::from_value(v).unwrap_or_else(|e| panic!("bad chain {e}: {body}"));
            n += 1;
        }
        assert_eq!(
            n, 5,
            "multi-edit, background server chain, observe chain, surprise chain, and the clean follow-up chain"
        );
        // Background processes: the step shape and the rollback caveat.
        assert!(p.contains(r#""background": "web""#));
        assert!(p.contains("Restoring the workspace does not stop background processes"));
    }

    #[test]
    fn rendering_is_deterministic_and_includes_sections() {
        let config = Config {
            final_checks: vec!["cargo test".into()],
            system_prompt_append: Some("Use tabs.".into()),
            ..Config::default()
        };
        let tools = vec![ToolSpec {
            name: "http_get".into(),
            description: "Fetch a URL.\nReturns the body.".into(),
            args_schema: json!({"type":"object","properties":{"url":{"type":"string"},"headers":{"type":"object"}},"required":["url"]}),
            side_effect: SideEffect::ReadOnly,
            observe: true,
        }];
        let preds = vec![PredicateSpec {
            name: "json_path".into(),
            description: "JSON value at a path".into(),
            applies_to: vec![StepKind::Shell],
        }];
        let ext = vec![(
            "deploy".to_string(),
            "Deploys go through `deploy`.".to_string(),
        )];
        let p = PromptInputs {
            tools: &tools,
            predicates: &preds,
            extension_prompts: &ext,
            repo_map: Some("2 files\na.rs\nb.rs"),
            notes: Some("- shell cargo test: expected exit 0, got exit 101"),
            ..inputs(Path::new("/ws"), &config, Tier::Text, 1)
        };
        let a = render_system_prompt(&p);
        let b = render_system_prompt(&p);
        assert_eq!(a, b);
        assert!(a.contains("`cargo test`"));
        assert!(a.contains("| `http_get` | `url`, optional `headers` | no | optional; the output comes back to you |"));
        assert!(a.contains("- `http_get`: Fetch a URL. Returns the body."));
        assert!(a.contains("| `\"json_path\": ...` | shell | JSON value at a path |"));
        assert!(a.contains("## From extension `deploy`"));
        assert!(a.contains("## Project instructions\n\nUse tabs."));
        assert!(a.contains("## Repository files\n\n2 files\na.rs"));
        assert!(a.contains("got exit 101"));
        assert!(a.contains("exactly one step per chain"));
        assert!(a.contains("```json block"));
    }

    #[test]
    fn instruction_files_go_after_the_fixed_template_and_before_the_notes() {
        use crate::instructions::{InstructionFile, Scope};
        let config = Config::default();
        let ins = vec![Instructions {
            file: InstructionFile {
                scope: Scope::Project,
                path: "/ws/AGENTS.md".into(),
                label: "AGENTS.md".into(),
                bytes: 30,
            },
            text: "Build with `just build`. {{workspace}}".into(),
            truncated: false,
        }];
        let base = inputs(Path::new("/ws"), &config, Tier::Tool, 8);
        let without = render_system_prompt(&PromptInputs {
            notes: Some("- an old surprise"),
            ..base
        });
        let with = render_system_prompt(&PromptInputs {
            notes: Some("- an old surprise"),
            instructions: &ins,
            ..inputs(Path::new("/ws"), &config, Tier::Tool, 8)
        });
        assert!(!without.contains("## Instruction files"));
        let at = with.find("\n## Instruction files").expect("section");
        assert_eq!(&with[..at], &without[..at], "the fixed part is unchanged");
        assert!(at < with.find("## Notes from earlier sessions").unwrap());
        assert!(with.contains("### `AGENTS.md` (this project)\n\nBuild with `just build`. {{workspace}}"), "file text is not templated");
    }

    #[test]
    fn web_steps_get_guidance_only_when_offered() {
        let ws = tempfile::tempdir().unwrap();
        let config = Config::default();
        let spec = |name: &str| ToolSpec {
            name: name.into(),
            description: "d".into(),
            args_schema: serde_json::Value::Null,
            side_effect: SideEffect::ReadOnly,
            observe: true,
        };
        let render = |tools: &[ToolSpec]| render_system_prompt(&PromptInputs { tools, ..inputs(ws.path(), &config, Tier::Tool, 8) });
        let none = render(&[]);
        assert!(!none.contains("Web access:"));
        let both = render(&[spec("fetch"), spec("search")]);
        assert!(both.contains("\nWeb access:\n- To look something up, `search` first, then `fetch` the best result."));
        assert!(both.contains("saves the whole text under `.prometheus/logs/web/`"));
        assert!(both.contains("Prefer official sources"));
        let fetch_only = render(&[spec("fetch")]);
        assert!(fetch_only.contains("Web access:") && !fetch_only.contains("`search` first"));

        // The model's own search: guidance even with no web steps at all.
        let native = |tools: &[ToolSpec]| {
            render_system_prompt(&PromptInputs {
                tools,
                native_web_search: true,
                ..inputs(ws.path(), &config, Tier::Tool, 8)
            })
        };
        let alone = native(&[]);
        assert!(alone.contains("\nWeb access:\n- You have a `web_search` tool of your own"), "{alone}");
        assert!(!alone.contains("Web steps change nothing"));
        let with_fetch = native(&[spec("fetch")]);
        assert!(with_fetch.contains("`web_search` tool of your own") && with_fetch.contains("`fetch` returns a page"));
    }

    #[test]
    fn map_collapses_deep_directories() {
        let mut files: Vec<String> = (0..50).map(|i| format!("src/deep/mod{i:02}.rs")).collect();
        files.push("README.md".into());
        files.push("src/lib.rs".into());
        files.sort();
        let full = render_map(&files, 200);
        assert_eq!(full.lines().count(), 53);
        let small = render_map(&files, 10);
        assert_eq!(
            small,
            "52 files\nREADME.md\nsrc/deep/ (50 files)\nsrc/lib.rs"
        );
        let tiny = render_map(&files, 2);
        assert!(tiny.starts_with("52 files\n"));
        assert!(tiny.lines().count() <= 3);
    }

    #[test]
    fn walk_honors_gitignore() {
        let ws = tempfile::tempdir().unwrap();
        let w = |p: &str| {
            let p = ws.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        };
        std::fs::write(ws.path().join(".gitignore"), "*.log\nout/\nsecret.txt\n").unwrap();
        w("src/main.rs");
        w("debug.log");
        w("out/a.txt");
        w("secret.txt");
        w("node_modules/x/index.js");
        let mut files = walk_files(ws.path());
        files.sort();
        assert_eq!(
            files,
            vec![".gitignore".to_string(), "src/main.rs".to_string()]
        );
    }
}
