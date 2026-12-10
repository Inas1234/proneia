//! Side-effect classification of steps.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use prometheus_protocol::config::SafetyConfig;
use prometheus_protocol::{Action, Classifier, SideEffect, Step, ToolSpec};

use crate::paths::{is_within, resolve};

/// Shell builtins and utilities with no side effects beyond the shell's own
/// state (checked after the configured patterns, so `sed -i` stays
/// reversible).
const SHELL_BUILTINS_READ_ONLY: &[&str] = &[
    "cd",
    "pushd",
    "popd",
    "true",
    "false",
    ":",
    "export",
    "set",
    "unset",
    "exit",
    "return",
    "test",
    "[",
    "[[",
    "sleep",
    "which",
    "type",
    "dirname",
    "basename",
    "date",
    "seq",
    "printf",
    "sort",
    "uniq",
    "cut",
    "tr",
    "nl",
    "diff",
    "cmp",
    "stat",
    "file",
    "du",
    "df",
    "whoami",
    "uname",
    "hostname",
    "sed",
    "awk",
    "jq",
    "realpath",
    "readlink",
    "read",
    "local",
    "declare",
    "shift",
    "wait",
    "Get-ChildItem",
    "Get-Content",
    "Select-String",
    "Write-Output",
    "Write-Host",
];

/// Shell keywords: `done`/`fi`/`esac` end a block; `do`/`then`/`else` and
/// `if`/`while`/`until`/`elif` prefix a command; `for`/`case`/`select` heads
/// contain only words.
const KEYWORDS_ALONE: &[&str] = &[
    "done", "fi", "esac", "{", "}", "for", "case", "select", "function",
];
const KEYWORDS_PREFIX: &[&str] = &["do", "then", "else", "if", "elif", "while", "until", "!"];

/// Markers of a command that runs another command line, which segment
/// matching cannot see into.
const NESTED_EXEC: &[&str] = &[
    "$(",
    "`",
    "bash -c",
    "sh -c",
    "zsh -c",
    "eval ",
    "xargs ",
    "powershell",
    "pwsh",
    "cmd /c",
    "cmd.exe",
];

/// Classifies steps from `config.safety` glob patterns plus extension tool
/// specs.
///
/// - `read`, `finish`: read-only. `edit`, `write`: reversible, or
///   irreversible when the path resolves outside the workspace (checkpoints
///   cannot undo it), if a workspace was given.
/// - `shell`: the command is split on `&&`, `||`, `;`, `|`, `&` and newlines
///   (quote-aware) and each segment is matched in the order irreversible,
///   read-only, reversible; unmatched segments are compensable. The command's
///   class is its most severe segment's. An output redirection to a file
///   makes a segment at least reversible. A command that nests another
///   command line (`$(...)`, `bash -c`, `xargs`, ...) is also checked as a
///   whole against `*<irreversible pattern>`.
///   A `background` shell step is classified by its command the same way;
///   git checkpoints do not stop the process it starts.
/// - `logs` and `stop` (background processes): read-only.
/// - custom tools: their `ToolSpec.side_effect`; unknown tools compensable.
pub struct GlobClassifier {
    irreversible: GlobSet,
    irreversible_anywhere: GlobSet,
    read_only: GlobSet,
    reversible: GlobSet,
    tools: HashMap<String, SideEffect>,
    workspace: Option<PathBuf>,
}

impl GlobClassifier {
    pub fn new(safety: &SafetyConfig, tools: &[ToolSpec]) -> Result<Self, globset::Error> {
        let anywhere: Vec<String> = safety
            .irreversible
            .iter()
            .map(|p| format!("*{p}"))
            .collect();
        Ok(Self {
            irreversible: build(&safety.irreversible)?,
            irreversible_anywhere: build(&anywhere)?,
            read_only: build(&safety.read_only)?,
            reversible: build(&safety.reversible)?,
            tools: tools
                .iter()
                .map(|t| (t.name.clone(), t.side_effect))
                .collect(),
            workspace: None,
        })
    }

    /// Classify edits/writes outside `workspace` as irreversible.
    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn classify_command(&self, cmd: &str) -> SideEffect {
        let normalized = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.is_empty() {
            return SideEffect::ReadOnly;
        }
        if NESTED_EXEC.iter().any(|m| normalized.contains(m))
            && self.irreversible_anywhere.is_match(&normalized)
        {
            return SideEffect::Irreversible;
        }
        let (outer, inner) = extract_substitutions(cmd);
        let inner_class = inner
            .iter()
            .map(|c| self.classify_command(c))
            .max()
            .unwrap_or(SideEffect::ReadOnly);
        let outer_class = split_segments(&outer)
            .iter()
            .map(|seg| self.classify_segment(seg))
            .max()
            .unwrap_or(SideEffect::ReadOnly);
        inner_class.max(outer_class)
    }

    fn classify_segment(&self, seg: &Segment) -> SideEffect {
        let text = strip_prefixes(&seg.text);
        let first = text.split_whitespace().next().unwrap_or("");
        if text.is_empty() || KEYWORDS_ALONE.contains(&first) {
            return if seg.writes_file {
                SideEffect::Reversible
            } else {
                SideEffect::ReadOnly
            };
        }
        let base = if self.irreversible.is_match(text) {
            SideEffect::Irreversible
        } else if self.read_only.is_match(text) {
            SideEffect::ReadOnly
        } else if self.reversible.is_match(text) {
            SideEffect::Reversible
        } else if SHELL_BUILTINS_READ_ONLY.contains(&text.split_whitespace().next().unwrap_or("")) {
            SideEffect::ReadOnly
        } else {
            SideEffect::Compensable
        };
        if seg.writes_file {
            base.max(SideEffect::Reversible)
        } else {
            base
        }
    }

    fn path_class(&self, path: &str) -> SideEffect {
        match &self.workspace {
            Some(ws) if !is_within(ws, &resolve(ws, path)) => SideEffect::Irreversible,
            _ => SideEffect::Reversible,
        }
    }

    pub fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }
}

impl Classifier for GlobClassifier {
    fn classify(&self, step: &Step) -> SideEffect {
        match &step.action {
            Action::Read { .. } | Action::Finish { .. } => SideEffect::ReadOnly,
            Action::Edit { path, .. }
            | Action::MultiEdit { path, .. }
            | Action::Write { path, .. } => self.path_class(path),
            Action::Shell { cmd, .. } => self.classify_command(cmd),
            Action::Custom { tool, .. }
                if tool == crate::procs::LOGS_TOOL || tool == crate::procs::STOP_TOOL =>
            {
                SideEffect::ReadOnly
            }
            Action::Custom { tool, .. } => self
                .tools
                .get(tool)
                .copied()
                .unwrap_or(SideEffect::Compensable),
        }
    }
}

fn build(patterns: &[String]) -> Result<GlobSet, globset::Error> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(
            GlobBuilder::new(p.trim())
                .literal_separator(false)
                .backslash_escape(false)
                .build()?,
        );
    }
    b.build()
}

#[derive(Debug, Default, PartialEq)]
struct Segment {
    text: String,
    writes_file: bool,
}

/// Split a command line into simple commands, respecting quotes, and note
/// output redirections to real files.
fn split_segments(cmd: &str) -> Vec<Segment> {
    let mut segs = Vec::new();
    let mut cur = Segment::default();
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let (mut single, mut double) = (false, false);
    let push = |segs: &mut Vec<Segment>, cur: &mut Segment| {
        let t = cur
            .text
            .trim()
            .trim_start_matches(['(', '{'])
            .trim_end_matches([')', '}'])
            .trim()
            .to_owned();
        if !t.is_empty() {
            segs.push(Segment {
                text: t,
                writes_file: cur.writes_file,
            });
        }
        *cur = Segment::default();
    };
    while i < chars.len() {
        let c = chars[i];
        if single {
            single = c != '\'';
            cur.text.push(c);
        } else if double {
            if c == '\\' && i + 1 < chars.len() {
                cur.text.push(c);
                cur.text.push(chars[i + 1]);
                i += 1;
            } else {
                double = c != '"';
                cur.text.push(c);
            }
        } else {
            match c {
                '\'' => {
                    single = true;
                    cur.text.push(c);
                }
                '"' => {
                    double = true;
                    cur.text.push(c);
                }
                '\\' if i + 1 < chars.len() => {
                    cur.text.push(c);
                    cur.text.push(chars[i + 1]);
                    i += 1;
                }
                ';' | '\n' | '|' => push(&mut segs, &mut cur),
                '&' => {
                    // `&&`, background `&`; but not `2>&1` / `&>`.
                    let prev = cur.text.chars().last();
                    if prev == Some('>') || chars.get(i + 1) == Some(&'>') {
                        cur.text.push(c);
                    } else {
                        if chars.get(i + 1) == Some(&'&') {
                            i += 1;
                        }
                        push(&mut segs, &mut cur);
                    }
                }
                '>' => {
                    cur.text.push(c);
                    let mut j = i + 1;
                    if chars.get(j) == Some(&'>') {
                        cur.text.push('>');
                        j += 1;
                    }
                    if chars.get(j) == Some(&'&') || chars.get(j) == Some(&'|') {
                        // `>&2`, `>|`: fd duplication / clobber of an fd.
                    } else {
                        let rest: String = chars[j..].iter().collect();
                        let target = rest
                            .trim_start()
                            .split(|c: char| c.is_whitespace() || ";|&)".contains(c))
                            .next()
                            .unwrap_or("");
                        let null = matches!(
                            target.trim_matches(['"', '\'']),
                            "/dev/null" | "NUL" | "nul" | "$null" | "/dev/stderr" | "/dev/stdout"
                        );
                        if !target.is_empty() && !null {
                            cur.writes_file = true;
                        }
                    }
                    i = j - 1;
                }
                _ => cur.text.push(c),
            }
        }
        i += 1;
    }
    push(&mut segs, &mut cur);
    segs
}

/// Pull `$(...)` and backtick command substitutions out of a command line
/// (outside single quotes), returning the outer line with each replaced by
/// a placeholder word, and the substituted command lines.
fn extract_substitutions(cmd: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = cmd.chars().collect();
    let mut outer = String::new();
    let mut inner = Vec::new();
    let mut i = 0;
    let mut single = false;
    while i < chars.len() {
        let c = chars[i];
        if single {
            single = c != '\'';
            outer.push(c);
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            outer.push(c);
            outer.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '\'' {
            single = true;
            outer.push(c);
            i += 1;
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) != Some(&'(') {
            let mut depth = 1;
            let mut j = i + 2;
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            let end = if depth == 0 { j - 1 } else { j };
            inner.push(chars[i + 2..end].iter().collect());
            outer.push_str("SUBST");
            i = j;
            continue;
        }
        if c == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '`' {
                j += 1;
            }
            inner.push(chars[i + 1..j.min(chars.len())].iter().collect());
            outer.push_str("SUBST");
            i = j + 1;
            continue;
        }
        outer.push(c);
        i += 1;
    }
    (outer, inner)
}

/// Drop leading `VAR=value` assignments and `time`/`nohup`/`command` wrappers.
fn strip_prefixes(seg: &str) -> &str {
    let mut s = seg.trim();
    loop {
        let first = s.split_whitespace().next().unwrap_or("");
        let is_assign = first.contains('=')
            && first.split('=').next().is_some_and(|n| {
                !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
        if is_assign
            || matches!(first, "time" | "nohup" | "command" | "exec" | "env")
            || KEYWORDS_PREFIX.contains(&first)
        {
            s = s[first.len()..].trim_start();
            if s.is_empty() {
                return s;
            }
        } else {
            return s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c() -> GlobClassifier {
        GlobClassifier::new(&SafetyConfig::default(), &[]).unwrap()
    }

    #[test]
    fn classifies_commands() {
        let c = c();
        assert_eq!(c.classify_command("pytest -q"), SideEffect::ReadOnly);
        assert_eq!(
            c.classify_command("cargo test 2>&1 | tail -20"),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify_command("git push origin main"),
            SideEffect::Irreversible
        );
        assert_eq!(
            c.classify_command("cargo test && git push"),
            SideEffect::Irreversible
        );
        assert_eq!(c.classify_command("rm -rf build"), SideEffect::Reversible);
        assert_eq!(c.classify_command("python fix.py"), SideEffect::Compensable);
        assert_eq!(
            c.classify_command("echo hi > out.txt"),
            SideEffect::Reversible
        );
        assert_eq!(
            c.classify_command("echo hi > /dev/null"),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify_command("cd sub && RUST_LOG=debug cargo test"),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify_command("echo 'a && git push'"),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify_command("bash -c 'git push'"),
            SideEffect::Irreversible
        );
        assert_eq!(
            c.classify_command("ls; npm install"),
            SideEffect::Compensable
        );
        assert_eq!(
            c.classify_command("for i in $(seq 1 3); do echo $i; done"),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify_command("echo $(rm -rf x)"),
            SideEffect::Reversible
        );
        assert_eq!(
            c.classify_command("if test -f x; then cat x; else echo none; fi"),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify_command("while true; do npm install; done"),
            SideEffect::Compensable
        );
        assert_eq!(
            c.classify_command("echo \"$(git push)\""),
            SideEffect::Irreversible
        );
    }

    #[test]
    fn classifies_steps_and_tools() {
        let tools = vec![ToolSpec {
            name: "deploy".into(),
            description: String::new(),
            args_schema: serde_json::Value::Null,
            side_effect: SideEffect::Irreversible,
            observe: false,
        }];
        let ws = std::env::temp_dir().join("ws");
        let c = GlobClassifier::new(&SafetyConfig::default(), &tools)
            .unwrap()
            .with_workspace(&ws);
        let step = |json: &str| -> Step { serde_json::from_str(json).unwrap() };
        assert_eq!(
            c.classify(&step(r#"{"id":"a","do":"read","path":"x"}"#)),
            SideEffect::ReadOnly
        );
        assert_eq!(
            c.classify(&step(
                r#"{"id":"a","do":"edit","path":"x","find":"a","replace":"b"}"#
            )),
            SideEffect::Reversible
        );
        assert_eq!(
            c.classify(&step(
                r#"{"id":"a","do":"write","path":"../x","content":""}"#
            )),
            SideEffect::Irreversible
        );
        assert_eq!(
            c.classify(&step(r#"{"id":"a","do":"deploy"}"#)),
            SideEffect::Irreversible
        );
        assert_eq!(
            c.classify(&step(r#"{"id":"a","do":"other"}"#)),
            SideEffect::Compensable
        );
        assert_eq!(
            c.classify(&step(r#"{"id":"a","do":"finish","summary":""}"#)),
            SideEffect::ReadOnly
        );
    }
}
