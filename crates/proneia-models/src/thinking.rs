//! Which thinking levels a model takes, and what its provider calls them.
//!
//! Providers name the dial differently: Claude has `output_config.effort`
//! (`low` .. `max`), OpenAI `reasoning_effort` (`none` .. `max`, a subset per
//! model), Gemini 3+ `thinkingLevel` (`minimal` .. `high`) and Gemini 2.5 a
//! token `thinkingBudget`. [`thinking_options`] lists what one model takes,
//! so `/think` offers only those under the provider's names, and the adapters
//! send only a level the model accepts ([`ThinkingOptions::resolve`]).

use proneia_protocol::config::{Config, ThinkingEffort};

/// The thinking levels one model takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingOptions {
    /// What the provider calls the setting, e.g. `effort` or `thinking level`.
    pub param: &'static str,
    /// The levels besides [`ThinkingEffort::Auto`], lightest first, each with
    /// the name the provider uses for it.
    pub levels: Vec<(ThinkingEffort, String)>,
    /// What the model does when the request leaves the level out, e.g. `medium`.
    pub default: String,
}

impl ThinkingOptions {
    fn fixed() -> Self {
        Self { param: "thinking", levels: Vec::new(), default: "set by the model".into() }
    }

    fn new(param: &'static str, default: &str, levels: &[ThinkingEffort], off: &str) -> Self {
        let levels = levels
            .iter()
            .map(|&e| (e, if e == ThinkingEffort::Off { off.to_string() } else { e.label().to_string() }))
            .collect();
        Self { param, levels, default: default.into() }
    }

    /// Whether a level can be chosen at all.
    pub fn configurable(&self) -> bool {
        !self.levels.is_empty()
    }

    /// Whether the model takes `e` as it is.
    pub fn takes(&self, e: ThinkingEffort) -> bool {
        e == ThinkingEffort::Auto || self.levels.iter().any(|(l, _)| *l == e)
    }

    /// The provider's name for `e`; `Auto` reads `default (medium)`.
    pub fn name(&self, e: ThinkingEffort) -> String {
        if e == ThinkingEffort::Auto {
            return format!("default ({})", self.default);
        }
        self.levels
            .iter()
            .find(|(l, _)| *l == e)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| e.label().to_string())
    }

    /// `e` if the model takes it, else the nearest level it does (the lighter
    /// one on a tie), or `Auto` when the level can't be set.
    pub fn resolve(&self, e: ThinkingEffort) -> ThinkingEffort {
        if self.takes(e) {
            return e;
        }
        self.levels
            .iter()
            .map(|(l, _)| *l)
            .min_by_key(|l| rank(*l).abs_diff(rank(e)))
            .unwrap_or(ThinkingEffort::Auto)
    }
}

fn rank(e: ThinkingEffort) -> u8 {
    use ThinkingEffort::*;
    match e {
        Off => 0,
        Minimal => 1,
        Low => 2,
        Medium | Auto => 3,
        High => 4,
        XHigh => 5,
        Max => 6,
    }
}

/// The levels `model` takes behind a provider of `kind` (`anthropic`,
/// `claude-oauth`, `claude-code`, `openai`, `gemini`).
pub fn thinking_options(kind: &str, model: &str) -> ThinkingOptions {
    let model = model.trim();
    match kind {
        "anthropic" | "claude-oauth" => claude(model, true),
        // The CLI has no switch to turn thinking off.
        "claude-code" => claude(model, false),
        "openai" => openai(model),
        "gemini" => gemini(model),
        _ => ThinkingOptions::fixed(),
    }
}

/// [`thinking_options`] for a `provider:model` spec, the provider's kind
/// looked up in `config` as [`crate::build_adapter`] does.
pub fn thinking_options_for(spec: &str, config: &Config) -> ThinkingOptions {
    let (provider, model) = spec.split_once(':').unwrap_or((spec, ""));
    let kind = config
        .providers
        .get(provider)
        .and_then(|p| p.kind.clone())
        .unwrap_or_else(|| crate::registry::default_kind(provider).to_string());
    thinking_options(&kind, model)
}

fn claude(model: &str, can_turn_off: bool) -> ThinkingOptions {
    use ThinkingEffort::*;
    let model = crate::anthropic::resolve_model_alias(model);
    if !crate::anthropic::supports_adaptive_thinking(model) {
        return ThinkingOptions::fixed();
    }
    let default = if ["opus-5-5", "haiku-5-5"].iter().any(|p| model.contains(p)) { "medium" } else { "high" };
    let levels: &[ThinkingEffort] =
        if can_turn_off { &[Off, Low, Medium, High, XHigh, Max] } else { &[Low, Medium, High, XHigh, Max] };
    ThinkingOptions::new("effort", default, levels, "off")
}

fn openai(model: &str) -> ThinkingOptions {
    use ThinkingEffort::*;
    let m = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    let opts = |default: &str, levels: &[ThinkingEffort]| ThinkingOptions::new("reasoning effort", default, levels, "none");
    if let Some(rest) = m.strip_prefix("gpt-") {
        let Some(v) = leading_version(rest) else {
            return ThinkingOptions::fixed();
        };
        return if v >= 6.0 {
            opts("medium", &[Low, Medium, High, XHigh, Max])
        } else if v >= 5.6 {
            opts("medium", &[Off, Low, Medium, High, XHigh, Max])
        } else if v >= 5.5 {
            opts("medium", &[Off, Minimal, Low, Medium, High, XHigh])
        } else if v >= 5.1 {
            opts(if v < 5.2 { "none" } else { "medium" }, &[Off, Low, Medium, High])
        } else if v >= 5.0 {
            opts("medium", &[Minimal, Low, Medium, High])
        } else {
            ThinkingOptions::fixed()
        };
    }
    let mut c = m.chars();
    if c.next() == Some('o') && c.next().is_some_and(|d| d.is_ascii_digit()) {
        return opts("medium", &[Low, Medium, High]);
    }
    ThinkingOptions::fixed()
}

fn gemini(model: &str) -> ThinkingOptions {
    use ThinkingEffort::*;
    let m = model.strip_prefix("models/").unwrap_or(model).to_ascii_lowercase();
    let Some(v) = crate::gemini::version(&m) else {
        return ThinkingOptions::fixed();
    };
    let pro = m.contains("pro");
    if v < 2.5 {
        return ThinkingOptions::fixed();
    }
    if v < 3.0 {
        let levels: &[ThinkingEffort] = if pro { &[Low, Medium, High] } else { &[Off, Low, Medium, High] };
        let mut o = ThinkingOptions::new("thinking budget", "dynamic", levels, "off");
        for (e, name) in &mut o.levels {
            if let Some(b) = gemini_budget(&m, *e).filter(|b| *b > 0) {
                *name = format!("{} ({b} tokens)", e.label());
            }
        }
        return o;
    }
    let lite = m.contains("lite");
    let default = if pro {
        "high"
    } else if lite {
        "minimal"
    } else if v >= 3.5 {
        "medium"
    } else {
        "high"
    };
    let levels: &[ThinkingEffort] = if pro { &[Low, Medium, High] } else { &[Minimal, Low, Medium, High] };
    ThinkingOptions::new("thinking level", default, levels, "off")
}

/// Gemini 2.5's `thinkingBudget` for `e`; `None` for the models that take a
/// `thinkingLevel` instead.
pub(crate) fn gemini_budget(model: &str, e: ThinkingEffort) -> Option<i64> {
    let v = crate::gemini::version(model)?;
    if !(2.5..3.0).contains(&v) {
        return None;
    }
    Some(match e {
        ThinkingEffort::Auto => -1,
        ThinkingEffort::Off => 0,
        ThinkingEffort::Minimal | ThinkingEffort::Low => 1_024,
        ThinkingEffort::Medium => 8_192,
        ThinkingEffort::High | ThinkingEffort::XHigh | ThinkingEffort::Max => {
            if model.contains("pro") { 32_768 } else { 24_576 }
        }
    })
}

fn leading_version(s: &str) -> Option<f32> {
    let v: String = s.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    v.trim_end_matches('.').parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ThinkingEffort::*;

    #[test]
    fn claude_uses_effort_names_and_its_default() {
        let o = thinking_options("anthropic", "claude-opus-5-5");
        assert_eq!(o.param, "effort");
        assert_eq!(o.name(Auto), "default (medium)");
        assert!(o.takes(XHigh) && o.takes(Max) && o.takes(Off));
        assert_eq!(thinking_options("anthropic", "claude-sonnet-5-5").default, "high");
        let cc = thinking_options("claude-code", "opus");
        assert_eq!(cc.default, "medium");
        assert!(!cc.takes(Off));
        assert_eq!(cc.resolve(Off), Low);
    }

    #[test]
    fn openai_names_off_none_and_limits_levels_per_model() {
        let o = thinking_options("openai", "gpt-5.5");
        assert_eq!(o.name(Off), "none");
        assert!(o.takes(Minimal));
        let six = thinking_options("openai", "gpt-6.1");
        assert!(!six.takes(Off) && six.takes(Max));
        assert_eq!(six.resolve(Off), Low);
        assert_eq!(thinking_options("openai", "o3").resolve(Max), High);
        assert!(!thinking_options("openai", "qwen3-coder").configurable());
    }

    #[test]
    fn gemini_levels_and_budgets() {
        let g3 = thinking_options("gemini", "gemini-3-pro-preview");
        assert_eq!(g3.param, "thinking level");
        assert!(!g3.takes(Minimal));
        assert_eq!(g3.resolve(Minimal), Low);
        let g25 = thinking_options("gemini", "gemini-2.5-flash");
        assert_eq!(g25.param, "thinking budget");
        assert_eq!(g25.name(Medium), "medium (8192 tokens)");
        assert_eq!(gemini_budget("gemini-2.5-flash", Off), Some(0));
        assert_eq!(gemini_budget("gemini-3-flash", Low), None);
    }

    #[test]
    fn spec_lookup_uses_the_provider_kind() {
        let c = Config::default();
        assert_eq!(thinking_options_for("claude-oauth:opus", &c).param, "effort");
        assert_eq!(thinking_options_for("openrouter:openai/gpt-5.5", &c).param, "reasoning effort");
    }
}
