//! Configuration, loaded from `~/.proneia/config.toml` and then
//! `<workspace>/.proneia/config.toml` (project wins). Every field has a
//! default so an empty file is valid.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// `provider:model`, e.g. `claude-code:opus` or `anthropic:claude-opus-5-5`.
    pub model: String,
    /// How hard the model should think, where the provider supports it. A
    /// provider entry can override this.
    pub thinking: ThinkingEffort,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub chain: ChainConfig,
    pub output: OutputConfig,
    pub context: ContextConfig,
    pub safety: SafetyConfig,
    pub ui: UiConfig,
    pub plugins: Vec<PluginConfig>,
    /// Commands `finish` runs as the task's final checks, e.g. `["cargo test"]`.
    pub final_checks: Vec<String>,
    /// Extra system prompt text (or `@path/to/file.md`).
    pub system_prompt_append: Option<String>,
    /// The headless browser behind the `screenshot` step.
    pub browser: BrowserConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: "claude-code:opus".into(),
            thinking: ThinkingEffort::Auto,
            providers: BTreeMap::new(),
            chain: ChainConfig::default(),
            output: OutputConfig::default(),
            context: ContextConfig::default(),
            safety: SafetyConfig::default(),
            ui: UiConfig::default(),
            plugins: Vec::new(),
            final_checks: Vec::new(),
            system_prompt_append: None,
            browser: BrowserConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// `anthropic`, `claude-code`, `openai`, `gemini`; defaults to the table key.
    pub kind: Option<String>,
    pub base_url: Option<String>,
    /// Name of the env var holding the key, e.g. `OPENROUTER_API_KEY`.
    pub api_key_env: Option<String>,
    /// Force a delivery tier: `tool`, `schema` or `text`.
    pub tier: Option<String>,
    pub context_window: Option<u32>,
    /// Per-million-token prices for cost tracking.
    pub price_input: Option<f64>,
    pub price_cached_input: Option<f64>,
    pub price_output: Option<f64>,
    /// Extra HTTP headers.
    pub headers: BTreeMap<String, String>,
    /// Path to the binary for CLI-backed providers (`claude-code`).
    pub command: Option<String>,
    /// Overrides [`Config::thinking`] for this provider.
    pub thinking: Option<ThinkingEffort>,
    /// Send images (screenshots) to the model. `None` means yes where the
    /// API takes them; set `false` for a text-only model behind an
    /// OpenAI-compatible server, and a note with the saved path is sent
    /// instead.
    pub images: Option<bool>,
    /// Let the model search the web itself where the API has a server-side
    /// search tool (Claude). `None` means yes where available.
    pub web_search: Option<bool>,
}

/// How much extended thinking to ask the model for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingEffort {
    /// Let the model decide — adaptive thinking where the model supports it.
    #[default]
    Auto,
    /// No extended thinking (OpenAI calls it `none`).
    Off,
    /// The least thinking short of off (OpenAI and Gemini `minimal`).
    Minimal,
    Low,
    Medium,
    High,
    /// Beyond high (Claude and OpenAI `xhigh`).
    #[serde(rename = "xhigh")]
    XHigh,
    /// As much as the model can (`max`).
    Max,
}

impl ThinkingEffort {
    /// Parse a user-typed level (`off`/`none`, `minimal`, `low`, `medium`/`med`,
    /// `high`, `xhigh`, `max`, `auto`/`default`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "adaptive" | "default" => Some(Self::Auto),
            "off" | "none" | "0" => Some(Self::Off),
            "minimal" | "min" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" | "med" | "mid" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x-high" | "extra-high" | "extra" => Some(Self::XHigh),
            "max" | "maximum" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChainConfig {
    /// Hard cap on steps per chain.
    pub max_steps: u32,
    /// Starting cap for a model with no learned setting.
    pub initial_max: u32,
    /// Wall-clock limit per chain; a timeout counts as a surprise.
    pub timeout_secs: u64,
    pub adaptive: bool,
    /// Re-evaluate the cap after this many chains.
    pub window: u32,
    pub grow_above: f32,
    pub grow_by: u32,
    pub shrink_below: f32,
}

impl Default for ChainConfig {
    fn default() -> Self {
        Self { max_steps: 12, initial_max: 8, timeout_secs: 600, adaptive: true, window: 5, grow_above: 0.7, grow_by: 2, shrink_below: 0.4 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub head_lines: usize,
    pub tail_lines: usize,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self { head_lines: 20, tail_lines: 40 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    /// Mask old observe outputs past this share of the context window.
    pub mask_threshold: f32,
    pub load_notes: bool,
    pub repo_map: bool,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self { mask_threshold: 0.6, load_notes: true, repo_map: true }
    }
}

/// `[browser]`: the Chromium-based browser the `screenshot` step drives
/// headless. Without `path`, Chrome, Chromium, Edge or Brave is looked up in
/// the usual install locations and on `PATH`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// Offer the `screenshot` step.
    pub screenshot: bool,
    /// Path to the browser binary, e.g. `C:/Program Files/Google/Chrome/Application/chrome.exe`.
    pub path: Option<String>,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self { screenshot: true, path: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Ask before every chain that mutates anything.
    #[serde(alias = "ask")]
    AskMutating,
    /// Ask only for irreversible steps (default).
    #[serde(alias = "auto")]
    AskIrreversible,
    /// Never ask (use inside a sandbox).
    #[serde(alias = "bypass")]
    Autonomous,
}

impl PermissionMode {
    /// Short name shown in the UI: `ask`, `auto` or `bypass`.
    pub fn ui_name(self) -> &'static str {
        match self {
            PermissionMode::AskMutating => "ask",
            PermissionMode::AskIrreversible => "auto",
            PermissionMode::Autonomous => "bypass",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            PermissionMode::AskMutating => "Asks before any chain that changes files or runs a command with effects.",
            PermissionMode::AskIrreversible => "Runs what it can undo. Asks only before steps that cannot be rolled back.",
            PermissionMode::Autonomous => "Never asks, even for steps that cannot be undone.",
        }
    }

    /// Cycle order: ask, auto, bypass, back to ask.
    pub fn next(self) -> PermissionMode {
        match self {
            PermissionMode::AskMutating => PermissionMode::AskIrreversible,
            PermissionMode::AskIrreversible => PermissionMode::Autonomous,
            PermissionMode::Autonomous => PermissionMode::AskMutating,
        }
    }

    /// Accepts UI names and the kebab-case config names.
    pub fn from_ui_name(s: &str) -> Option<PermissionMode> {
        match s {
            "ask" | "ask-mutating" => Some(PermissionMode::AskMutating),
            "auto" | "ask-irreversible" => Some(PermissionMode::AskIrreversible),
            "bypass" | "autonomous" => Some(PermissionMode::Autonomous),
            _ => None,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            PermissionMode::AskMutating => 0,
            PermissionMode::AskIrreversible => 1,
            PermissionMode::Autonomous => 2,
        }
    }

    fn from_u8(v: u8) -> PermissionMode {
        match v {
            0 => PermissionMode::AskMutating,
            2 => PermissionMode::Autonomous,
            _ => PermissionMode::AskIrreversible,
        }
    }
}

/// A shared, live-switchable permission mode.
#[derive(Clone, Debug)]
pub struct ModeCell(Arc<AtomicU8>);

impl ModeCell {
    pub fn new(m: PermissionMode) -> Self {
        Self(Arc::new(AtomicU8::new(m.to_u8())))
    }

    pub fn get(&self) -> PermissionMode {
        PermissionMode::from_u8(self.0.load(Ordering::Relaxed))
    }

    pub fn set(&self, m: PermissionMode) {
        self.0.store(m.to_u8(), Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    pub mode: PermissionMode,
    /// Glob patterns for shell commands; first match wins, checked in the
    /// order irreversible, read_only, reversible. Unmatched = compensable.
    pub read_only: Vec<String>,
    pub reversible: Vec<String>,
    pub irreversible: Vec<String>,
    pub network: bool,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect();
        Self {
            mode: PermissionMode::AskIrreversible,
            read_only: s(&[
                "ls*", "cat *", "head *", "tail *", "grep *", "rg *", "find *", "wc *", "pwd", "echo *",
                "git status*", "git diff*", "git log*", "git show*", "pytest*", "python -m pytest*",
                "cargo test*", "cargo check*", "cargo build*", "cargo clippy*", "go test*", "go build*",
                "go vet*", "npm test*", "npx jest*", "npx vitest*", "bun test*", "jest*", "vitest*",
                "make test*", "tsc*", "ruff check*", "mypy*",
            ]),
            reversible: s(&["mv *", "cp *", "rm *", "mkdir *", "touch *", "sed -i*", "cargo fmt*", "ruff format*", "prettier --write*", "gofmt*"]),
            irreversible: s(&[
                "git push*", "git reset --hard*", "npm publish*", "cargo publish*", "curl * -X POST*",
                "curl * --data*", "kubectl *", "terraform apply*", "docker push*", "gh pr merge*", "ssh *", "scp *",
            ]),
            network: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Built-in `starlight` (default), `ember`, `ash`, `mono`, or a path to a theme TOML.
    pub theme: String,
    pub show_thinking: bool,
    /// Show the predicate column on the chain rail.
    pub show_predicates: bool,
    /// Live tail of shell output under a running step, in lines (0 = off).
    pub live_output_lines: u16,
    pub unicode: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { theme: "starlight".into(), show_thinking: false, show_predicates: true, live_output_lines: 4, unicode: true }
    }
}

/// An out-of-process plugin speaking JSON-RPC 2.0 over stdio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_is_valid() {
        let c: Config = toml_like_empty();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn mode_names_round_trip() {
        for m in [PermissionMode::AskMutating, PermissionMode::AskIrreversible, PermissionMode::Autonomous] {
            assert_eq!(PermissionMode::from_ui_name(m.ui_name()), Some(m));
        }
        assert_eq!(PermissionMode::from_ui_name("ask-irreversible"), Some(PermissionMode::AskIrreversible));
        assert_eq!(PermissionMode::from_ui_name("plan"), None);
    }

    #[test]
    fn mode_descriptions_exact() {
        assert_eq!(
            PermissionMode::AskMutating.description(),
            "Asks before any chain that changes files or runs a command with effects."
        );
        assert_eq!(
            PermissionMode::AskIrreversible.description(),
            "Runs what it can undo. Asks only before steps that cannot be rolled back."
        );
        assert_eq!(
            PermissionMode::Autonomous.description(),
            "Never asks, even for steps that cannot be undone."
        );
    }

    #[test]
    fn mode_cycle() {
        let m = PermissionMode::AskMutating;
        assert_eq!(m.next(), PermissionMode::AskIrreversible);
        assert_eq!(m.next().next(), PermissionMode::Autonomous);
        assert_eq!(m.next().next().next(), PermissionMode::AskMutating);
    }

    #[test]
    fn mode_cell_is_shared() {
        let a = ModeCell::new(PermissionMode::AskIrreversible);
        let b = a.clone();
        b.set(PermissionMode::Autonomous);
        assert_eq!(a.get(), PermissionMode::Autonomous);
    }

    #[test]
    fn toml_accepts_mode_aliases() {
        let c: Config = toml::from_str("[safety]\nmode = \"bypass\"\n").unwrap();
        assert_eq!(c.safety.mode, PermissionMode::Autonomous);
        let c: Config = toml::from_str("[safety]\nmode = \"ask-mutating\"\n").unwrap();
        assert_eq!(c.safety.mode, PermissionMode::AskMutating);
    }

    fn toml_like_empty() -> Config {
        serde_json::from_str("{}").unwrap()
    }
}
