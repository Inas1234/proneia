//! Usage limits providers report with a reply: a Claude subscription's
//! 5-hour and weekly windows (`anthropic-ratelimit-unified-*` headers, or the
//! `claude` CLI's `rate_limit_event`), and the per-minute request and token
//! limits of an API key (Anthropic `anthropic-ratelimit-*`, OpenAI-style
//! `x-ratelimit-*`). Gemini reports none.

use proneia_protocol::UsageLimit;
use reqwest::header::HeaderMap;
use serde_json::Value;

fn pct(fraction: f64) -> f32 {
    (fraction * 100.0).max(0.0) as f32
}

fn window_label(key: &str) -> Option<&'static str> {
    match key {
        "5h" | "five_hour" => Some("5h"),
        "7d" | "seven_day" => Some("week"),
        _ => None,
    }
}

/// The limits in a response's headers; empty when it has none.
pub(crate) fn from_headers(h: &HeaderMap) -> Vec<UsageLimit> {
    let num = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().replace(',', "").parse::<f64>().ok())
    };
    let mut out = Vec::new();
    for key in ["5h", "7d"] {
        if let Some(u) = num(&format!("anthropic-ratelimit-unified-{key}-utilization")) {
            out.push(UsageLimit {
                label: window_label(key).unwrap_or(key).into(),
                used_pct: pct(u),
                resets_at: num(&format!("anthropic-ratelimit-unified-{key}-reset")).map(|r| r as i64),
            });
        }
    }
    if !out.is_empty() {
        return out;
    }
    for (label, limit, remaining) in [
        ("rpm", "anthropic-ratelimit-requests-limit", "anthropic-ratelimit-requests-remaining"),
        ("tpm", "anthropic-ratelimit-tokens-limit", "anthropic-ratelimit-tokens-remaining"),
        ("rpm", "x-ratelimit-limit-requests", "x-ratelimit-remaining-requests"),
        ("tpm", "x-ratelimit-limit-tokens", "x-ratelimit-remaining-tokens"),
    ] {
        if out.iter().any(|l: &UsageLimit| l.label == label) {
            continue;
        }
        if let (Some(l), Some(r)) = (num(limit), num(remaining))
            && l > 0.0
        {
            out.push(UsageLimit {
                label: label.into(),
                used_pct: ((1.0 - r / l) * 100.0).clamp(0.0, 100.0) as f32,
                resets_at: None,
            });
        }
    }
    out
}

/// The windows in the `claude` CLI's `rate_limit_event` (`rate_limit_info`):
/// every one in `unifiedWindows`, else the one `rateLimitType` names. The
/// CLI leaves `utilization` out below a warning level; then nothing.
pub(crate) fn from_rate_limit_event(info: &Value) -> Vec<UsageLimit> {
    let reset = |v: &Value| v.as_f64().map(|r| (if r > 1e12 { r / 1000.0 } else { r }) as i64);
    let mut out = Vec::new();
    if let Some(windows) = info["unifiedWindows"].as_object() {
        for key in ["five_hour", "seven_day"] {
            if let Some(w) = windows.get(key)
                && let Some(u) = w["utilization"].as_f64()
            {
                out.push(UsageLimit {
                    label: window_label(key).unwrap_or(key).into(),
                    used_pct: pct(u),
                    resets_at: reset(&w["resetsAt"]),
                });
            }
        }
    }
    if out.is_empty()
        && let Some(label) = info["rateLimitType"].as_str().and_then(window_label)
        && let Some(u) = info["utilization"].as_f64()
    {
        out.push(UsageLimit { label: label.into(), used_pct: pct(u), resets_at: reset(&info["resetsAt"]) });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn subscription_windows_from_headers() {
        let l = from_headers(&headers(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.54"),
            ("anthropic-ratelimit-unified-5h-reset", "1794249600"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.08"),
        ]));
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].label.as_str(), l[0].used_pct.round(), l[0].resets_at), ("5h", 54.0, Some(1794249600)));
        assert_eq!((l[1].label.as_str(), l[1].used_pct.round()), ("week", 8.0));
    }

    #[test]
    fn api_rate_limits_from_headers() {
        let l = from_headers(&headers(&[
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "48"),
            ("x-ratelimit-limit-tokens", "30000"),
            ("x-ratelimit-remaining-tokens", "27000"),
        ]));
        let got: Vec<(&str, f32)> = l.iter().map(|l| (l.label.as_str(), l.used_pct.round())).collect();
        assert_eq!(got, vec![("rpm", 4.0), ("tpm", 10.0)]);
        assert!(from_headers(&HeaderMap::new()).is_empty());
    }

    #[test]
    fn cli_rate_limit_event() {
        let both = json!({"status": "allowed", "rateLimitType": "five_hour",
            "unifiedWindows": {"five_hour": {"utilization": 0.12, "resetsAt": 1795325400},
                               "seven_day": {"utilization": 0.03, "resetsAt": 1795705200}}});
        let l = from_rate_limit_event(&both);
        assert_eq!(l.iter().map(|l| l.label.as_str()).collect::<Vec<_>>(), vec!["5h", "week"]);
        assert_eq!(l[1].resets_at, Some(1795705200));
        let one = json!({"status": "allowed_warning", "rateLimitType": "seven_day", "utilization": 0.8, "resetsAt": 1700000000000u64});
        let l = from_rate_limit_event(&one);
        assert_eq!((l[0].label.as_str(), l[0].used_pct.round(), l[0].resets_at), ("week", 80.0, Some(1700000000)));
        assert!(from_rate_limit_event(&json!({"status": "allowed", "rateLimitType": "five_hour"})).is_empty());
    }
}
