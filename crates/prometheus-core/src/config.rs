//! Config loading: `~/.prometheus/config.toml` merged with
//! `<workspace>/.prometheus/config.toml`. Project values win; tables merge
//! deeply; `[[plugins]]` merge by `name`; other arrays are replaced whole.
//! `system_prompt_append = "@path"` is replaced by the file's content, with
//! the path resolved against the directory of the config file that set it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use prometheus_protocol::Config;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

/// Options that only the agent loop reads. They live in the same TOML files
/// but are not part of the shared protocol `Config`:
///
/// ```toml
/// [chain]
/// baseline = true        # force one step per chain (compare with a standard loop)
///
/// [agent]
/// max_turns = 100        # model calls per `run` before giving control back
/// max_output_tokens = 32000  # default: the model's own (64000 for current Claude)
/// generate = false       # offer the parallel `generate` step (when the model supports it)
/// project_instructions = true  # read AGENTS.md (or CLAUDE.md) and ~/.prometheus/AGENTS.md
/// skills = true         # offer skills (`skill` step, `/skills`); see crate::skills
///
/// [web]                  # the built-in `fetch` and `search` steps
/// enabled = true
/// search = "claude"      # claude | brave | tavily | searxng | off; default: claude's own
///                        # web search on Claude models, else whichever key is set
/// api_key_env = "MY_KEY" # default BRAVE_API_KEY / TAVILY_API_KEY
/// searxng_url = "http://localhost:8888"
/// timeout_secs = 30
/// max_kb = 5120          # response bytes read at most
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentOptions {
    pub baseline: bool,
    pub max_turns: u32,
    /// Output token limit per model call. `None` uses the model's default
    /// and lets a call cut off at that limit retry once at the model's max;
    /// a set value is a hard cap.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Offer the parallel `generate` step (see [`crate::GenerateTool`]).
    /// Off by default: on the reference task the model did not use it, and
    /// its prompt section made run-ahead split one chain into two.
    #[serde(default = "yes")]
    pub generate: bool,
    /// Put the instruction files in the system prompt (see
    /// [`crate::instructions`]). On by default.
    #[serde(default = "yes")]
    pub project_instructions: bool,
    /// Offer skills: the `skill` step, their list in the system prompt and
    /// `/skills` (see [`crate::skills`]). On by default.
    #[serde(default = "yes")]
    pub skills: bool,
    /// The `[web]` table: the built-in `fetch` and `search` steps.
    #[serde(default)]
    pub web: WebOptions,
}

/// `[web]`: the built-in `fetch` and `search` steps. Search keys come from
/// the environment, never from the config file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebOptions {
    /// Offer `fetch` and `search` at all.
    pub enabled: bool,
    /// `claude`, `brave`, `tavily`, `searxng` or `off`. Unset (or `claude`):
    /// Claude models search on their own; the `search` step uses SearXNG
    /// when `searxng_url` is set, else Brave or Tavily by which key is set.
    /// Naming a provider or `off` turns Claude's own search off.
    pub search: Option<String>,
    /// Env var holding the search API key.
    pub api_key_env: Option<String>,
    /// A SearXNG instance (JSON format enabled).
    pub searxng_url: Option<String>,
    pub timeout_secs: u64,
    /// Response bytes read at most, in KiB.
    pub max_kb: u64,
}

impl WebOptions {
    /// Whether models may use their own server-side web search.
    pub fn native_search(&self) -> bool {
        self.enabled
            && self
                .search
                .as_deref()
                .map(|p| p.trim().to_ascii_lowercase())
                .is_none_or(|p| matches!(p.as_str(), "claude" | "native" | "auto"))
    }
}

impl Default for WebOptions {
    fn default() -> Self {
        Self { enabled: true, search: None, api_key_env: None, searxng_url: None, timeout_secs: 30, max_kb: 5120 }
    }
}

fn yes() -> bool {
    true
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            baseline: false,
            max_turns: 100,
            max_output_tokens: None,
            generate: false,
            project_instructions: true,
            skills: true,
            web: WebOptions::default(),
        }
    }
}

/// Everything loaded from the config files.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub config: Config,
    pub agent: AgentOptions,
    /// A config file set `model`. When false, `config.model` is only the
    /// built-in default, and the CLI may use the last model used instead.
    pub model_set: bool,
}

/// `$PROMETHEUS_HOME`, or `~/.prometheus`.
pub fn prometheus_home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("PROMETHEUS_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h));
    }
    dirs::home_dir().map(|h| h.join(".prometheus"))
}

/// Load and merge the global and project config for `workspace`.
pub fn load_config(workspace: &Path) -> Result<Config> {
    Ok(load_settings(workspace)?.config)
}

/// Like [`load_config`], plus the agent-only options.
pub fn load_settings(workspace: &Path) -> Result<Settings> {
    load_settings_from(prometheus_home().as_deref(), workspace)
}

/// Load with an explicit global directory (the one holding `config.toml`);
/// `None` skips the global layer.
pub fn load_settings_from(home: Option<&Path>, workspace: &Path) -> Result<Settings> {
    let mut merged = Table::new();
    if let Some(home) = home
        && let Some(t) = read_layer(&home.join("config.toml"))?
    {
        merge_tables(&mut merged, t);
    }
    if let Some(t) = read_layer(&workspace.join(".prometheus").join("config.toml"))? {
        merge_tables(&mut merged, t);
    }
    settings_from_table(merged)
}

/// Build settings from an already merged table.
pub fn settings_from_table(merged: Table) -> Result<Settings> {
    let agent = agent_options(&merged)?;
    let model_set = merged.contains_key("model");
    let config: Config = Value::Table(merged).try_into().context("invalid config")?;
    Ok(Settings { config, agent, model_set })
}

fn agent_options(t: &Table) -> Result<AgentOptions> {
    let mut o = AgentOptions::default();
    if let Some(web) = t.get("web") {
        o.web = web.clone().try_into().context("invalid [web] section")?;
    }
    if let Some(v) = t.get("chain").and_then(|c| c.get("baseline")) {
        o.baseline = v
            .as_bool()
            .context("chain.baseline must be true or false")?;
    }
    if let Some(agent) = t.get("agent") {
        if let Some(v) = agent.get("max_turns") {
            let n = v
                .as_integer()
                .context("agent.max_turns must be an integer")?;
            o.max_turns = u32::try_from(n)
                .ok()
                .filter(|n| *n > 0)
                .context("agent.max_turns must be positive")?;
        }
        if let Some(v) = agent.get("max_output_tokens") {
            let n = v
                .as_integer()
                .context("agent.max_output_tokens must be an integer")?;
            o.max_output_tokens = Some(
                u32::try_from(n)
                    .ok()
                    .filter(|n| *n > 0)
                    .context("agent.max_output_tokens must be positive")?,
            );
        }
        if let Some(v) = agent.get("generate") {
            o.generate = v
                .as_bool()
                .context("agent.generate must be true or false")?;
        }
        if let Some(v) = agent.get("project_instructions") {
            o.project_instructions = v
                .as_bool()
                .context("agent.project_instructions must be true or false")?;
        }
        if let Some(v) = agent.get("skills") {
            o.skills = v.as_bool().context("agent.skills must be true or false")?;
        }
    }
    Ok(o)
}

/// Parse one config file, resolving `@path` includes. A missing file is `None`.
fn read_layer(path: &Path) -> Result<Option<Table>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut table: Table = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let base = path.parent().unwrap_or(Path::new("."));
    if let Some(v) = table.get_mut("system_prompt_append") {
        let Some(s) = v.as_str() else {
            bail!("{}: system_prompt_append must be a string", path.display())
        };
        if let Some(inc) = s.strip_prefix('@') {
            let file = resolve_include(base, inc.trim());
            let content = std::fs::read_to_string(&file)
                .with_context(|| format!("system_prompt_append: reading {}", file.display()))?;
            *v = Value::String(content);
        }
    }
    Ok(Some(table))
}

fn resolve_include(base: &Path, p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Deep-merge `over` into `base`: nested tables merge key by key, `plugins`
/// arrays merge by plugin `name`, and every other value is replaced.
pub fn merge_tables(base: &mut Table, over: Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => merge_tables(b, o),
            (Some(Value::Array(b)), Value::Array(o)) if k == "plugins" => merge_plugins(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

fn merge_plugins(base: &mut Vec<Value>, over: Vec<Value>) {
    for p in over {
        let name = p.get("name").and_then(Value::as_str).map(str::to_owned);
        let existing = name.as_deref().and_then(|n| {
            base.iter()
                .position(|b| b.get("name").and_then(Value::as_str) == Some(n))
        });
        match existing {
            Some(i) => base[i] = p,
            None => base.push(p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn no_files_gives_defaults() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let s = load_settings_from(Some(home.path()), ws.path()).unwrap();
        assert_eq!(s.config, Config::default());
        assert_eq!(s.agent, AgentOptions::default());
    }

    #[test]
    fn web_options_load_and_merge() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        assert_eq!(load_settings_from(Some(home.path()), ws.path()).unwrap().agent.web, WebOptions::default());
        write(&home.path().join("config.toml"), "[web]\nsearch = \"tavily\"\ntimeout_secs = 10\n");
        write(&ws.path().join(".prometheus").join("config.toml"), "[web]\nenabled = false\n");
        let s = load_settings_from(Some(home.path()), ws.path()).unwrap();
        assert_eq!(
            s.agent.web,
            WebOptions { enabled: false, search: Some("tavily".into()), timeout_secs: 10, ..WebOptions::default() }
        );
        // The protocol config ignores the table.
        assert_eq!(s.config, Config::default());
        write(&ws.path().join(".prometheus").join("config.toml"), "[web]\napi_key = \"sk-1\"\n");
        let e = load_settings_from(Some(home.path()), ws.path()).unwrap_err();
        assert!(format!("{e:#}").contains("invalid [web] section"), "{e:#}");
    }

    #[test]
    fn max_output_tokens_is_the_model_default_unless_set() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let s = load_settings_from(Some(home.path()), ws.path()).unwrap();
        assert_eq!(s.agent.max_output_tokens, None);
        write(&home.path().join("config.toml"), "[agent]\nmax_output_tokens = 32000\n");
        let s = load_settings_from(Some(home.path()), ws.path()).unwrap();
        assert_eq!(s.agent.max_output_tokens, Some(32_000));
        assert!(!s.model_set);
        write(&ws.path().join(".prometheus").join("config.toml"), "model = \"openai:gpt-5\"\n");
        assert!(load_settings_from(Some(home.path()), ws.path()).unwrap().model_set);
    }

    #[test]
    fn project_wins_and_tables_merge_deeply() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        write(
            &home.path().join("config.toml"),
            r#"
model = "anthropic:claude-opus-5-5"
final_checks = ["make test"]
[chain]
max_steps = 10
window = 7
[providers.anthropic]
api_key_env = "MY_KEY"
price_input = 5.0
[[plugins]]
name = "lint"
command = "lint-global"
[[plugins]]
name = "deploy"
command = "deploy"
"#,
        );
        write(
            &ws.path().join(".prometheus/config.toml"),
            r#"
final_checks = ["cargo test"]
[chain]
window = 3
baseline = true
[providers.anthropic]
price_input = 3.0
[agent]
max_turns = 7
[[plugins]]
name = "lint"
command = "lint-project"
"#,
        );
        let s = load_settings_from(Some(home.path()), ws.path()).unwrap();
        let c = &s.config;
        assert_eq!(c.model, "anthropic:claude-opus-5-5");
        assert_eq!(c.final_checks, vec!["cargo test".to_string()]);
        assert_eq!(c.chain.max_steps, 10);
        assert_eq!(c.chain.window, 3);
        assert_eq!(c.chain.initial_max, 8, "untouched defaults survive");
        let a = &c.providers["anthropic"];
        assert_eq!(a.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(a.price_input, Some(3.0));
        assert_eq!(c.plugins.len(), 2);
        assert_eq!(c.plugins[0].command, "lint-project");
        assert_eq!(c.plugins[1].name, "deploy");
        assert!(s.agent.baseline);
        assert_eq!(s.agent.max_turns, 7);
    }

    #[test]
    fn system_prompt_append_include_resolves_against_its_file() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        write(&ws.path().join(".prometheus/extra.md"), "Always use tabs.");
        write(
            &ws.path().join(".prometheus/config.toml"),
            "system_prompt_append = \"@extra.md\"\n",
        );
        let c = load_settings_from(Some(home.path()), ws.path())
            .unwrap()
            .config;
        assert_eq!(c.system_prompt_append.as_deref(), Some("Always use tabs."));

        write(
            &ws.path().join(".prometheus/config.toml"),
            "system_prompt_append = \"plain text\"\n",
        );
        let c = load_settings_from(Some(home.path()), ws.path())
            .unwrap()
            .config;
        assert_eq!(c.system_prompt_append.as_deref(), Some("plain text"));

        write(
            &ws.path().join(".prometheus/config.toml"),
            "system_prompt_append = \"@missing.md\"\n",
        );
        let err = load_settings_from(Some(home.path()), ws.path()).unwrap_err();
        assert!(format!("{err:#}").contains("missing.md"));
    }

    #[test]
    fn generate_is_off_by_default_and_can_be_turned_on() {
        let ws = tempfile::tempdir().unwrap();
        assert!(!load_settings_from(None, ws.path()).unwrap().agent.generate);
        write(&ws.path().join(".prometheus/config.toml"), "[agent]
generate = true
");
        assert!(load_settings_from(None, ws.path()).unwrap().agent.generate);
        write(&ws.path().join(".prometheus/config.toml"), "[agent]
generate = 1
");
        let err = load_settings_from(None, ws.path()).unwrap_err();
        assert!(format!("{err:#}").contains("agent.generate"));
    }

    #[test]
    fn project_instructions_are_on_by_default_and_can_be_turned_off() {
        let ws = tempfile::tempdir().unwrap();
        assert!(load_settings_from(None, ws.path()).unwrap().agent.project_instructions);
        write(&ws.path().join(".prometheus/config.toml"), "[agent]\nproject_instructions = false\n");
        assert!(!load_settings_from(None, ws.path()).unwrap().agent.project_instructions);
        write(&ws.path().join(".prometheus/config.toml"), "[agent]\nproject_instructions = \"no\"\n");
        let err = load_settings_from(None, ws.path()).unwrap_err();
        assert!(format!("{err:#}").contains("agent.project_instructions"));
    }

    #[test]
    fn bad_toml_is_an_error_with_the_path() {
        let ws = tempfile::tempdir().unwrap();
        write(&ws.path().join(".prometheus/config.toml"), "model = ");
        let err = load_settings_from(None, ws.path()).unwrap_err();
        assert!(format!("{err:#}").contains("config.toml"));
    }
}
