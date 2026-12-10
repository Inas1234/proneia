//! Skills: folders of instructions the model loads when a task fits them.
//! The format is the one Claude Code uses: a directory holding a `SKILL.md`
//! whose YAML front matter gives `name` and `description`, then Markdown.
//!
//! Where they are found; a later one overrides an earlier one of the same name:
//! 1. built in: `skill-builder`, which teaches the model to write skills;
//! 2. `~/.prometheus/skills/<name>/SKILL.md` (every project);
//! 3. `<ws>/.claude/skills/<name>/SKILL.md`, then `<ws>/.prometheus/skills/<name>/SKILL.md`.
//!
//! Only names and descriptions go into the (cached) system prompt. The model
//! loads a skill's body with the read-only `skill` step when it needs it.
//! The `/skills` command lists, shows and scaffolds skills.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use async_trait::async_trait;
use prometheus_protocol::{Extension, SideEffect, ToolOutput, ToolSpec};
use serde_json::{Map, Value, json};

/// The step: `{"do": "skill", "name": "<name>"}`.
pub const TOOL: &str = "skill";
/// The slash command: `/skills [list | show <name> | new [--global] <name> [description]]`.
pub const COMMAND: &str = "skills";
pub const SKILL_FILE: &str = "SKILL.md";
pub const MAX_NAME: usize = 64;
pub const MAX_DESCRIPTION: usize = 1024;
/// Bytes of a skill's body returned by the `skill` step.
pub const MAX_SKILL_BYTES: usize = 64 * 1024;
const MAX_LISTED_FILES: usize = 50;

/// The built-in skill that teaches the model to write skills.
pub const BUILDER: &str = "skill-builder";
const BUILDER_TEXT: &str = include_str!("../prompts/skills/skill-builder.md");

const USAGE: &str = "usage: /skills [list | show <name> | new [--global] <name> [description]]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    Builtin,
    /// `~/.prometheus/skills`.
    User,
    /// `.prometheus/skills` or `.claude/skills` in the workspace.
    Project,
}

impl SkillScope {
    pub fn label(self) -> &'static str {
        match self {
            SkillScope::Builtin => "built in",
            SkillScope::User => "every project",
            SkillScope::Project => "this project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub scope: SkillScope,
    /// Its `SKILL.md`; `None` for a built-in skill.
    pub path: Option<PathBuf>,
}

/// The front matter fields Prometheus uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontMatter {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// `~/.prometheus/skills`.
pub fn user_dir(home: &Path) -> PathBuf {
    home.join("skills")
}

/// `<ws>/.prometheus/skills`, where new project skills go.
pub fn project_dir(workspace: &Path) -> PathBuf {
    workspace.join(".prometheus").join("skills")
}

/// Every skill, sorted by name. `home` is the Prometheus home
/// (`~/.prometheus`); `None` skips user skills.
pub fn discover(home: Option<&Path>, workspace: &Path) -> Vec<Skill> {
    let mut out = builtins();
    if let Some(home) = home {
        for s in scan(&user_dir(home), SkillScope::User) {
            upsert(&mut out, s);
        }
    }
    for dir in [workspace.join(".claude").join("skills"), project_dir(workspace)] {
        for s in scan(&dir, SkillScope::Project) {
            upsert(&mut out, s);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn upsert(out: &mut Vec<Skill>, s: Skill) {
    match out.iter_mut().find(|o| o.name == s.name) {
        Some(o) => *o = s,
        None => out.push(s),
    }
}

fn builtin_text(name: &str) -> Option<&'static str> {
    (name == BUILDER).then_some(BUILDER_TEXT)
}

fn builtins() -> Vec<Skill> {
    let (fm, _) = split_front_matter(BUILDER_TEXT);
    vec![Skill {
        name: BUILDER.into(),
        description: fm.description.unwrap_or_default(),
        scope: SkillScope::Builtin,
        path: None,
    }]
}

/// The skills in `dir/*/SKILL.md`. A folder without a valid name is skipped.
fn scan(dir: &Path, scope: SkillScope) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs.into_iter()
        .filter_map(|d| {
            let path = d.join(SKILL_FILE);
            let text = std::fs::read_to_string(&path).ok()?;
            let (fm, _) = split_front_matter(&text);
            let folder = d.file_name()?.to_string_lossy().into_owned();
            let name = fm.name.unwrap_or(folder);
            if !valid_name(&name) {
                return None;
            }
            let description = one_line(&fm.description.unwrap_or_default());
            Some(Skill {
                name,
                description: head(&description, MAX_DESCRIPTION).to_string(),
                scope,
                path: Some(path),
            })
        })
        .collect()
}

/// Lowercase letters, digits and single hyphens; at most [`MAX_NAME`].
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

/// Split `---` front matter from the body. Understands the simple YAML skills
/// use: `key: value`, quoted values, and values folded over indented lines.
/// Text without front matter is all body.
pub fn split_front_matter(text: &str) -> (FrontMatter, String) {
    let text = text.replace("\r\n", "\n");
    let text = text.trim_start_matches('\u{feff}');
    let Some(rest) = text.strip_prefix("---\n") else {
        return (FrontMatter::default(), text.to_string());
    };
    let mut head_lines = Vec::new();
    let mut body = None;
    let mut consumed = 0;
    for line in rest.split_inclusive('\n') {
        consumed += line.len();
        if line.trim_end() == "---" {
            body = Some(&rest[consumed..]);
            break;
        }
        head_lines.push(line.trim_end_matches('\n'));
    }
    let Some(body) = body else {
        return (FrontMatter::default(), text.to_string());
    };
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in head_lines {
        if line.starts_with([' ', '\t']) {
            if let Some(last) = fields.last_mut() {
                let t = line.trim();
                if !t.is_empty() {
                    if !last.1.is_empty() {
                        last.1.push(' ');
                    }
                    last.1.push_str(t);
                }
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim();
        let v = if matches!(v, ">" | "|" | ">-" | "|-" | ">+" | "|+") { "" } else { v };
        fields.push((k.trim().to_string(), v.to_string()));
    }
    let get = |key: &str| {
        fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| unquote(v))
            .filter(|v| !v.is_empty())
    };
    let fm = FrontMatter { name: get("name"), description: get("description") };
    (fm, body.trim_start_matches('\n').to_string())
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        return v[1..v.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    v.to_string()
}

/// A YAML scalar for `value`, double-quoted when plain text would not parse.
fn yaml_scalar(value: &str) -> String {
    let special = value.contains(": ")
        || value.contains(" #")
        || value.ends_with(':')
        || value.starts_with(['-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`']);
    if special {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `max` bytes from the start of `text`, never inside a character.
fn head(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What the `skill` step returns: a header, the skill's other files, the body.
pub fn skill_text(skill: &Skill) -> anyhow::Result<String> {
    let raw = match &skill.path {
        None => builtin_text(&skill.name)
            .with_context(|| format!("no built-in skill `{}`", skill.name))?
            .to_string(),
        Some(p) => std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
    };
    let (_, body) = split_front_matter(&raw);
    let mut out = format!("# Skill `{}` ({})\n", skill.name, skill.scope.label());
    if let Some(dir) = skill.path.as_deref().and_then(Path::parent) {
        out.push_str(&format!("Folder: {}\n", dir.display()));
        let files = folder_files(dir);
        if !files.is_empty() {
            out.push_str("Other files in the folder (paths in the skill are relative to it; `read` them with the folder in front):\n");
            for f in &files {
                out.push_str(&format!("- {f}\n"));
            }
        }
    }
    out.push('\n');
    let body = body.trim();
    if body.len() > MAX_SKILL_BYTES {
        out.push_str(head(body, MAX_SKILL_BYTES));
        let whole = skill.path.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
        out.push_str(&format!("\n\n[Cut here: only the first {MAX_SKILL_BYTES} bytes fit. `read` {whole} for the rest.]"));
    } else {
        out.push_str(body);
    }
    out.push('\n');
    Ok(out)
}

/// Files under a skill folder other than its `SKILL.md`, relative, sorted.
fn folder_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new(), 0usize)];
    while let Some((d, rel, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let Ok(ft) = e.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if depth < 4 {
                    stack.push((e.path(), r, depth + 1));
                }
            } else if ft.is_file() && r != SKILL_FILE {
                out.push(r);
            }
        }
    }
    out.sort();
    out.truncate(MAX_LISTED_FILES);
    out
}

/// Create `root/<name>/SKILL.md` from a template. Refuses bad names and
/// existing skills.
pub fn scaffold(root: &Path, name: &str, description: &str) -> anyhow::Result<PathBuf> {
    if !valid_name(name) {
        bail!(
            "`{name}` is not a valid skill name: use lowercase letters, digits and single hyphens, at most {MAX_NAME} characters (e.g. `release-crate`)"
        );
    }
    let dir = root.join(name);
    let path = dir.join(SKILL_FILE);
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let description = one_line(description);
    let description = if description.is_empty() {
        "TODO: what this skill does, and when to use it (the words a user would type).".to_string()
    } else {
        head(&description, MAX_DESCRIPTION).to_string()
    };
    let text = format!(
        "---\nname: {name}\ndescription: {}\n---\n\n# {name}\n\nWhen to use this skill, in a sentence or two.\n\n## Steps\n\n1. The first thing to do: the exact command or file, and what it prints.\n\n## Traps\n\n- What has gone wrong before, and how to notice it early.\n\n## Done when\n\n- The checks that prove the work is finished.\n",
        yaml_scalar(&description)
    );
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The system prompt section: how to use skills, then one line per skill.
pub fn skills_prompt(skills: &[Skill]) -> String {
    let mut out = String::from(
        "Skills are instructions for particular kinds of task, written by the user, by this project or built into Prometheus. \
         When a task fits one of the skills below, load it before you start on the task: \
         `{\"do\": \"skill\", \"name\": \"<name>\"}` as the last step of a chain, since you see its text only when the chain ends. \
         Then follow it; where it conflicts with the chain rules, the chain rules win. \
         Load only skills that fit the task, each at most once per session. \
         To create or improve a skill, load `skill-builder` first.\n\n",
    );
    for s in skills {
        let description = if s.description.is_empty() { "(no description)" } else { s.description.as_str() };
        out.push_str(&format!("- `{}` ({}): {}\n", s.name, s.scope.label(), description));
    }
    out
}

/// The skills as an [`Extension`]: the `skill` step, the prompt section and
/// the `/skills` command.
pub struct SkillsExtension {
    home: Option<PathBuf>,
    workspace: PathBuf,
    /// Found at session start; the prompt lists these and stays stable.
    listed: Vec<Skill>,
}

impl SkillsExtension {
    pub fn new(home: Option<PathBuf>, workspace: &Path) -> Self {
        let listed = discover(home.as_deref(), workspace);
        Self { home, workspace: workspace.to_path_buf(), listed }
    }

    /// The skills found at session start.
    pub fn skills(&self) -> &[Skill] {
        &self.listed
    }

    /// Skills as they are on disk now, so one built this session can be used.
    fn current(&self) -> Vec<Skill> {
        discover(self.home.as_deref(), &self.workspace)
    }

    /// The text of skill `name`.
    pub fn load(&self, name: &str) -> anyhow::Result<String> {
        let all = self.current();
        match all.iter().find(|s| s.name == name) {
            Some(s) => skill_text(s),
            None => {
                let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
                bail!("no skill named `{name}`; skills: {}", names.join(", "))
            }
        }
    }

    /// `/skills [list | show <name> | new [--global] <name> [description]]`.
    pub fn command(&self, args: &str) -> anyhow::Result<String> {
        let words: Vec<&str> = args.split_whitespace().collect();
        match words.split_first() {
            None | Some((&"list", [])) => Ok(self.list()),
            Some((&"show", [name])) => self.load(name),
            Some((&"new", rest)) => self.new_skill(rest),
            _ => bail!("{USAGE}"),
        }
    }

    fn list(&self) -> String {
        let mut out = String::new();
        for s in self.current() {
            let description = if s.description.is_empty() { "(no description)" } else { s.description.as_str() };
            out.push_str(&format!("{} ({})\n  {description}\n", s.name, s.scope.label()));
            if let Some(p) = &s.path {
                out.push_str(&format!("  {}\n", p.display()));
            }
        }
        let user = self
            .home
            .as_deref()
            .map(|h| user_dir(h).display().to_string())
            .unwrap_or_else(|| "~/.prometheus/skills".into());
        out.push_str(&format!(
            "\nNew skill: /skills new <name> [description] writes {}; add --global for {user}.\nOr ask Prometheus to build one: it uses the `{BUILDER}` skill.",
            project_dir(&self.workspace).display()
        ));
        out
    }

    fn new_skill(&self, rest: &[&str]) -> anyhow::Result<String> {
        let is_flag = |w: &str| matches!(w, "--global" | "--user" | "-g");
        let global = rest.iter().any(|w| is_flag(w));
        let words: Vec<&str> = rest.iter().copied().filter(|w| !is_flag(w)).collect();
        let Some((name, description)) = words.split_first() else {
            bail!("{USAGE}");
        };
        let root = if global {
            user_dir(self.home.as_deref().context("no home directory for user skills")?)
        } else {
            project_dir(&self.workspace)
        };
        let path = scaffold(&root, name, &description.join(" "))?;
        Ok(format!(
            "Created {}.\nFill it in yourself, or ask Prometheus to (\"fill in the {name} skill: ...\"); it uses the `{BUILDER}` skill.\nThe `skill` step can load it right away; new sessions also list it in the prompt.",
            path.display()
        ))
    }
}

#[async_trait]
impl Extension for SkillsExtension {
    fn name(&self) -> &str {
        COMMAND
    }

    fn system_prompt(&self) -> Option<String> {
        Some(skills_prompt(&self.listed))
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: TOOL.into(),
            description: "load a skill's instructions by `name` (the skills are listed below); end the chain after it".into(),
            args_schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string", "description": "the skill's name"}},
                "required": ["name"]
            }),
            side_effect: SideEffect::ReadOnly,
            observe: true,
        }]
    }

    fn commands(&self) -> Vec<String> {
        vec![COMMAND.into()]
    }

    fn rewrites_chains(&self) -> bool {
        false
    }

    async fn run_tool(&self, tool: &str, args: &Map<String, Value>, _workspace: &Path) -> anyhow::Result<ToolOutput> {
        if tool != TOOL {
            bail!("extension {COMMAND} has no tool {tool}");
        }
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .context("`skill` needs a `name`")?;
        Ok(ToolOutput::text(self.load(name)?))
    }

    async fn run_command(&self, name: &str, args: &str) -> anyhow::Result<String> {
        if name != COMMAND {
            bail!("extension {COMMAND} has no command {name}");
        }
        self.command(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(root: &Path, folder: &str, text: &str) {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SKILL_FILE), text).unwrap();
    }

    #[test]
    fn front_matter_parses_quotes_folding_and_crlf() {
        let (fm, body) = split_front_matter("---\r\nname: deploy\r\ndescription: \"Ship it: to prod\"\r\n---\r\n\r\n# Deploy\r\n");
        assert_eq!(fm.name.as_deref(), Some("deploy"));
        assert_eq!(fm.description.as_deref(), Some("Ship it: to prod"));
        assert_eq!(body, "# Deploy\n");
        let (fm, _) = split_front_matter("---\nname: x\ndescription: >\n  folded over\n  two lines\nlicense: MIT\n---\nbody");
        assert_eq!(fm.description.as_deref(), Some("folded over two lines"));
        let (fm, _) = split_front_matter("---\ndescription: 'it''s fine'\n---\n");
        assert_eq!(fm.description.as_deref(), Some("it's fine"));
        let (fm, body) = split_front_matter("# no front matter");
        assert_eq!(fm, FrontMatter::default());
        assert_eq!(body, "# no front matter");
        let (fm, _) = split_front_matter("---\nname: never closed\n");
        assert_eq!(fm, FrontMatter::default());
    }

    #[test]
    fn names_are_validated() {
        assert!(valid_name("release-crate") && valid_name("a1"));
        for bad in ["", "Bad", "a_b", "-a", "a-", "a--b", "a b", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn discovery_has_the_builder_and_project_overrides_user() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        skill(&user_dir(home.path()), "lint", "---\nname: lint\ndescription: user lint\n---\nuser body");
        skill(&user_dir(home.path()), "mine", "---\ndescription: mine only\n---\n");
        skill(&project_dir(ws.path()), "lint", "---\nname: lint\ndescription: project lint\n---\nproject body");
        skill(&ws.path().join(".claude").join("skills"), "from-claude", "---\nname: from-claude\ndescription: cc\n---\n");
        skill(&project_dir(ws.path()), "Bad_Name", "no front matter");
        std::fs::create_dir_all(project_dir(ws.path()).join("empty")).unwrap();
        let got = discover(Some(home.path()), ws.path());
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["from-claude", "lint", "mine", BUILDER]);
        let lint = got.iter().find(|s| s.name == "lint").unwrap();
        assert_eq!((lint.scope, lint.description.as_str()), (SkillScope::Project, "project lint"));
        assert_eq!(got.iter().find(|s| s.name == "mine").unwrap().scope, SkillScope::User);
        let builder = got.iter().find(|s| s.name == BUILDER).unwrap();
        assert!(builder.description.starts_with("Create a new skill"), "{builder:?}");
        assert!(discover(None, ws.path()).iter().all(|s| s.name != "mine"));
    }

    #[test]
    fn scaffold_writes_a_loadable_skill_and_refuses_duplicates() {
        let ws = tempfile::tempdir().unwrap();
        let root = project_dir(ws.path());
        let path = scaffold(&root, "db-migrate", "Add a migration: tables, columns").unwrap();
        assert_eq!(path, root.join("db-migrate").join(SKILL_FILE));
        std::fs::write(root.join("db-migrate").join("reference.md"), "ref").unwrap();
        let found = discover(None, ws.path());
        let s = found.iter().find(|s| s.name == "db-migrate").expect("found");
        assert_eq!(s.description, "Add a migration: tables, columns", "quoted and read back");
        let text = skill_text(s).unwrap();
        assert!(text.starts_with("# Skill `db-migrate` (this project)\nFolder: "), "{text}");
        assert!(text.contains("- reference.md\n") && text.contains("## Steps") && !text.contains("name: db-migrate"), "{text}");
        assert!(scaffold(&root, "db-migrate", "").unwrap_err().to_string().contains("already exists"));
        assert!(scaffold(&root, "Bad", "").unwrap_err().to_string().contains("not a valid skill name"));
        let p = scaffold(&root, "blank", "").unwrap();
        let (fm, _) = split_front_matter(&std::fs::read_to_string(p).unwrap());
        assert!(fm.description.unwrap().starts_with("TODO: "));
    }

    #[test]
    fn extension_lists_loads_and_scaffolds() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ext = SkillsExtension::new(Some(home.path().to_path_buf()), ws.path());
        let prompt = ext.system_prompt().unwrap();
        assert!(prompt.contains("`{\"do\": \"skill\", \"name\": \"<name>\"}`"), "{prompt}");
        assert!(prompt.contains("- `skill-builder` (built in): Create a new skill"), "{prompt}");
        assert_eq!(ext.tools()[0].name, TOOL);
        assert_eq!(ext.commands(), vec!["skills".to_string()]);

        let builder = ext.load(BUILDER).unwrap();
        assert!(builder.starts_with("# Skill `skill-builder` (built in)\n\n# Building a skill"), "{builder}");
        assert!(ext.load("nope").unwrap_err().to_string().contains("skills: skill-builder"));

        let out = ext.command("new release-crate Publish a crate").unwrap();
        assert!(out.starts_with("Created "), "{out}");
        assert!(ext.load("release-crate").unwrap().contains("# release-crate"), "usable the same session");
        ext.command("new --global personal").unwrap();
        assert!(user_dir(home.path()).join("personal").join(SKILL_FILE).is_file());
        let list = ext.command("").unwrap();
        assert!(list.contains("release-crate (this project)\n  Publish a crate\n") && list.contains("personal (every project)"), "{list}");
        assert!(ext.command("show release-crate").unwrap().contains("## Steps"));
        assert!(ext.command("frobnicate").unwrap_err().to_string().starts_with("usage: /skills"));
        assert_eq!(ext.skills().len(), 1, "the prompt list stays as it was at start");
    }
}
