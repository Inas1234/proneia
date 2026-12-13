//! Resolves a `provider:model` spec to an adapter.

use std::sync::Arc;

use proneia_protocol::ModelAdapter;
use proneia_protocol::config::{Config, ProviderConfig};

/// `spec` is `provider:model`, e.g. `claude-code:opus`, `anthropic:claude-opus-5-5`,
/// `openai:gpt-5`, `openrouter:qwen/qwen3-coder`, `gemini:gemini-3-pro`, `ollama:qwen3:8b`.
/// The provider name is looked up in `config.providers`; its `kind` (or the
/// name itself) picks the adapter family.
pub fn build_adapter(spec: &str, config: &Config) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    let (provider, model) = spec
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("model must look like provider:model, got `{spec}`"))?;
    let mut cfg = config.providers.get(provider).cloned().unwrap_or_default();
    // A provider entry may override the session-wide thinking effort; otherwise
    // inherit it.
    cfg.thinking = cfg.thinking.or(Some(config.thinking));
    let kind = cfg.kind.clone().unwrap_or_else(|| default_kind(provider).to_string());
    build_kind(&kind, provider, model, &cfg)
}

pub(crate) fn default_kind(provider: &str) -> &str {
    match provider {
        "anthropic" => "anthropic",
        "claude-oauth" => "claude-oauth",
        "claude-code" | "claude" | "subscription" => "claude-code",
        "gemini" | "google" => "gemini",
        // openai, openrouter, vllm, sglang, ollama, llamacpp, lmstudio, ...
        _ => "openai",
    }
}

fn build_kind(kind: &str, provider: &str, model: &str, cfg: &ProviderConfig) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    match kind {
        "anthropic" => crate::anthropic::build(model, cfg),
        "claude-oauth" => crate::anthropic::build_oauth(model, cfg),
        "claude-code" => crate::claude_code::build(model, cfg),
        "gemini" => crate::gemini::build(model, cfg),
        "openai" => crate::openai::build(provider, model, cfg),
        other => anyhow::bail!("unknown provider kind `{other}`"),
    }
}
