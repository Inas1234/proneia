//! Human-friendly model names and routing labels for the UI.

use crate::anthropic::resolve_alias;

/// `claude-opus-5-5` -> `Opus 5.5`; `opus` -> `Opus 5.5`; anything else
/// (including old-style ids such as `claude-3-5-sonnet-20241022`) is
/// returned unchanged.
pub fn display_name(id: &str) -> String {
    let id = resolve_alias(id).unwrap_or(id);
    let Some(rest) = id.strip_prefix("claude-") else {
        return id.to_string();
    };
    let mut parts = rest.split('-');
    // Old-style ids (`claude-3-5-sonnet-20241022`) lead with the version.
    let word = |f: &str| !f.is_empty() && f.bytes().all(|b| b.is_ascii_alphabetic());
    let Some(family) = parts.next().filter(|f| word(f)) else {
        return id.to_string();
    };
    let is_ver = |p: &str| !p.is_empty() && p.len() <= 2 && p.bytes().all(|b| b.is_ascii_digit());
    let Some(major) = parts.next().filter(|p| is_ver(p)) else {
        return id.to_string();
    };
    let minor = parts.next().filter(|p| is_ver(p));
    let mut chars = family.chars();
    let family = chars
        .next()
        .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default();
    match minor {
        Some(m) => format!("{family} {major}.{m}"),
        None => format!("{family} {major}"),
    }
}

/// Splits `provider:model` and says how the provider is billed.
pub fn route_label(spec: &str) -> (String, &'static str) {
    let provider = spec.split_once(':').map_or(spec, |(p, _)| p);
    let kind = match provider {
        "claude-code" | "claude" | "subscription" | "claude-oauth" => "subscription",
        "anthropic" | "openai" | "openrouter" | "gemini" | "google" => "api key",
        "ollama" | "llamacpp" | "lmstudio" | "vllm" | "sglang" => "local",
        _ => "api key",
    };
    (provider.to_string(), kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_ids_get_display_names() {
        for (id, want) in [
            ("claude-opus-5-5", "Opus 5.5"),
            ("claude-sonnet-5-5-20261201", "Sonnet 5.5"),
            ("claude-haiku-5-5", "Haiku 5.5"),
            ("claude-opus-4-8", "Opus 4.8"),
            ("claude-opus-5", "Opus 5"),
            ("opus", "Opus 5.5"),
        ] {
            assert_eq!(display_name(id), want, "{id}");
        }
    }

    #[test]
    fn other_ids_unchanged() {
        assert_eq!(display_name("gpt-5.1"), "gpt-5.1");
    }

    #[test]
    fn family_must_be_a_word() {
        // Old-style ids put the version first: no alphabetic family.
        assert_eq!(display_name("claude-3-5-sonnet-20241022"), "claude-3-5-sonnet-20241022");
        assert_eq!(display_name("claude-3-opus-20240229"), "claude-3-opus-20240229");
        assert_eq!(display_name("claude-opus"), "claude-opus");
        assert_eq!(display_name("fable"), "Fable 5.2");
        assert_eq!(display_name("claude-fable-5-1"), "Fable 5.1");
        assert_eq!(display_name("claude-sonnet-4-5-20250929"), "Sonnet 4.5");
        assert_eq!(display_name("claude-opus-4-20250514"), "Opus 4");
    }

    #[test]
    fn routes() {
        assert_eq!(route_label("claude-code:opus"), ("claude-code".to_string(), "subscription"));
        assert_eq!(route_label("anthropic:claude-opus-5-5"), ("anthropic".to_string(), "api key"));
        assert_eq!(route_label("ollama:qwen3"), ("ollama".to_string(), "local"));
        assert_eq!(route_label("claude:opus").1, "subscription");
        assert_eq!(route_label("subscription:opus").1, "subscription");
        assert_eq!(route_label("google:gemini-3").1, "api key");
    }
}
