//! Web search through an API the user configured: Brave Search, Tavily or
//! a SearXNG instance. With none configured the step fails and says how to
//! set one up; search engines' HTML pages are never scraped.

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Url;
use serde_json::{Value, json};

use crate::html::collapse;

pub const BRAVE_KEY_ENV: &str = "BRAVE_API_KEY";
pub const TAVILY_KEY_ENV: &str = "TAVILY_API_KEY";

/// What the model sees when no backend is configured.
pub const HOW_TO_ENABLE: &str = "web search is not configured. To turn it on, set BRAVE_API_KEY \
(Brave Search API) or TAVILY_API_KEY (Tavily) in the environment before starting Prometheus, or set \
`[web] searxng_url` in ~/.prometheus/config.toml to a SearXNG instance with the JSON format enabled. \
Until then, `fetch` a URL you know (the project's official docs, docs.rs, the repository) instead.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Brave,
    Tavily,
    Searxng,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Provider::Brave => "Brave Search",
            Provider::Tavily => "Tavily",
            Provider::Searxng => "SearXNG",
        }
    }
}

/// A configured search backend.
#[derive(Clone, PartialEq, Eq)]
pub struct Backend {
    pub provider: Provider,
    /// API key (Brave, Tavily); never shown.
    pub key: Option<String>,
    /// Where requests go; the public API by default.
    pub base_url: Url,
    /// The env var the key came from, for error messages.
    pub key_env: Option<String>,
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend")
            .field("provider", &self.provider)
            .field("key", &self.key.as_ref().map(|_| "<set>"))
            .field("base_url", &self.base_url.as_str())
            .field("key_env", &self.key_env)
            .finish()
    }
}

/// The `[web]` settings that choose a backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchOptions {
    /// `brave`, `tavily`, `searxng` or `off`. Unset: SearXNG when
    /// `searxng_url` is set, else Brave, else Tavily, by which key is set.
    pub provider: Option<String>,
    /// Env var holding the key, instead of `BRAVE_API_KEY` / `TAVILY_API_KEY`.
    pub api_key_env: Option<String>,
    pub searxng_url: Option<String>,
}

/// Pick the backend from the options and the environment (`env` looks a
/// variable up; empty values count as unset). `Err` says why search is off
/// and how to turn it on.
pub fn resolve(
    opts: &SearchOptions,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Backend, String> {
    let lookup = |name: &str| {
        env(name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let keyed = |provider: Provider, default_env: &str, base: &str| -> Result<Backend, String> {
        let var = opts
            .api_key_env
            .clone()
            .unwrap_or_else(|| default_env.to_owned());
        match lookup(&var) {
            Some(key) => Ok(Backend {
                provider,
                key: Some(key),
                base_url: Url::parse(base).map_err(|e| e.to_string())?,
                key_env: Some(var),
            }),
            None => Err(format!(
                "web search is set to {} but {var} is not set; set it in the environment before starting Prometheus",
                provider.name()
            )),
        }
    };
    let searxng = |raw: &str| -> Result<Backend, String> {
        let mut url = Url::parse(raw.trim())
            .map_err(|e| format!("[web] searxng_url `{raw}` is not a URL: {e}"))?;
        if !url.path().ends_with('/') {
            let p = format!("{}/", url.path());
            url.set_path(&p);
        }
        Ok(Backend {
            provider: Provider::Searxng,
            key: None,
            base_url: url,
            key_env: None,
        })
    };
    const BRAVE: &str = "https://api.search.brave.com/";
    const TAVILY: &str = "https://api.tavily.com/";
    match opts
        .provider
        .as_deref()
        .map(|p| p.trim().to_ascii_lowercase())
        // `claude`: the model's own search where it has one; for the step,
        // the same as unset.
        .filter(|p| !matches!(p.as_str(), "claude" | "native" | "auto"))
    {
        Some(p) if p == "off" || p == "none" => {
            Err("web search is turned off ([web] search = \"off\")".into())
        }
        Some(p) if p == "brave" => keyed(Provider::Brave, BRAVE_KEY_ENV, BRAVE),
        Some(p) if p == "tavily" => keyed(Provider::Tavily, TAVILY_KEY_ENV, TAVILY),
        Some(p) if p == "searxng" => match &opts.searxng_url {
            Some(u) => searxng(u),
            None => Err("web search is set to SearXNG but [web] searxng_url is not set".into()),
        },
        Some(p) => Err(format!(
            "unknown search provider `{p}` in [web] search; use claude, brave, tavily, searxng or off"
        )),
        None => {
            if let Some(u) = &opts.searxng_url {
                searxng(u)
            } else if opts.api_key_env.is_some() {
                Err("[web] api_key_env needs [web] search = \"brave\" or \"tavily\" too".into())
            } else if lookup(BRAVE_KEY_ENV).is_some() {
                keyed(Provider::Brave, BRAVE_KEY_ENV, BRAVE)
            } else if lookup(TAVILY_KEY_ENV).is_some() {
                keyed(Provider::Tavily, TAVILY_KEY_ENV, TAVILY)
            } else {
                Err(HOW_TO_ENABLE.into())
            }
        }
    }
}

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Run a query and return at most `count` results.
pub async fn search(
    client: &reqwest::Client,
    b: &Backend,
    query: &str,
    count: usize,
) -> Result<Vec<Hit>> {
    let req = match b.provider {
        Provider::Brave => {
            let mut url = b.base_url.join("res/v1/web/search")?;
            url.query_pairs_mut()
                .append_pair("q", query)
                .append_pair("count", &count.to_string());
            client
                .get(url)
                .header("Accept", "application/json")
                .header("X-Subscription-Token", b.key.as_deref().unwrap_or_default())
        }
        Provider::Tavily => client
            .post(b.base_url.join("search")?)
            .bearer_auth(b.key.as_deref().unwrap_or_default())
            .json(&json!({"query": query, "max_results": count, "search_depth": "basic"})),
        Provider::Searxng => {
            let mut url = b.base_url.join("search")?;
            url.query_pairs_mut()
                .append_pair("q", query)
                .append_pair("format", "json");
            client.get(url).header("Accept", "application/json")
        }
    };
    let resp = req
        .send()
        .await
        .map_err(|e| anyhow!("{} request failed: {e}", b.provider.name()))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .with_context(|| format!("reading the {} response", b.provider.name()))?;
    if !status.is_success() {
        let detail: String = collapse(&body).chars().take(200).collect();
        let hint = match (status.as_u16(), b.provider) {
            (401 | 403, Provider::Searxng) => {
                " (is the JSON format enabled in the instance's settings.yml?)".to_owned()
            }
            (401 | 403, _) => format!(" (check {})", b.key_env.as_deref().unwrap_or("the API key")),
            (429, _) => " (rate limited; try again later)".to_owned(),
            _ => String::new(),
        };
        bail!(
            "{} returned HTTP {status}{hint}: {detail}",
            b.provider.name()
        );
    }
    let v: Value = serde_json::from_str(&body)
        .with_context(|| format!("{} sent a response that is not JSON", b.provider.name()))?;
    let mut hits = parse(b.provider, &v);
    hits.truncate(count);
    Ok(hits)
}

/// Results from a provider's JSON response.
pub fn parse(p: Provider, v: &Value) -> Vec<Hit> {
    let (list, snippet_key) = match p {
        Provider::Brave => (v.pointer("/web/results"), "description"),
        Provider::Tavily | Provider::Searxng => (v.get("results"), "content"),
    };
    let Some(list) = list.and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|r| {
            let url = r.get("url")?.as_str()?.trim().to_owned();
            if url.is_empty() {
                return None;
            }
            let text = |k: &str| {
                r.get(k)
                    .and_then(Value::as_str)
                    .map(plain)
                    .unwrap_or_default()
            };
            let mut snippet = text(snippet_key);
            if snippet.chars().count() > 300 {
                snippet = format!(
                    "{}…",
                    snippet.chars().take(299).collect::<String>().trim_end()
                );
            }
            Some(Hit {
                title: text("title"),
                url,
                snippet,
            })
        })
        .collect()
}

/// Snippets may carry markup (`<strong>`) and entities: plain text.
fn plain(s: &str) -> String {
    if !s.contains('<') && !s.contains('&') {
        return collapse(s);
    }
    let frag = scraper::Html::parse_fragment(s);
    collapse(&frag.root_element().text().collect::<String>())
}

/// The step's output.
pub fn render(query: &str, provider: Provider, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("search \"{query}\" ({}): no results", provider.name());
    }
    let mut out = format!(
        "search \"{query}\" ({}): {} results\n",
        provider.name(),
        hits.len()
    );
    for (i, h) in hits.iter().enumerate() {
        let title = if h.title.is_empty() {
            "(no title)"
        } else {
            &h.title
        };
        out.push_str(&format!("\n{}. {title}\n   {}\n", i + 1, h.url));
        if !h.snippet.is_empty() {
            out.push_str(&format!("   {}\n", h.snippet));
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn no_key_means_no_search_and_says_how_to_enable_it() {
        let e = resolve(&SearchOptions::default(), &env(&[])).unwrap_err();
        assert_eq!(e, HOW_TO_ENABLE);
        assert!(
            e.contains("BRAVE_API_KEY")
                && e.contains("TAVILY_API_KEY")
                && e.contains("searxng_url")
        );
        // Blank values do not count.
        assert_eq!(
            resolve(&SearchOptions::default(), &env(&[("BRAVE_API_KEY", " ")])).unwrap_err(),
            HOW_TO_ENABLE
        );
    }

    #[test]
    fn picks_a_backend_from_keys_and_options() {
        let b = resolve(
            &SearchOptions::default(),
            &env(&[("TAVILY_API_KEY", "t"), ("BRAVE_API_KEY", "b")]),
        )
        .unwrap();
        assert_eq!((b.provider, b.key.as_deref()), (Provider::Brave, Some("b")));
        assert_eq!(b.base_url.as_str(), "https://api.search.brave.com/");
        let b = resolve(&SearchOptions::default(), &env(&[("TAVILY_API_KEY", "t")])).unwrap();
        assert_eq!(b.provider, Provider::Tavily);
        let o = SearchOptions {
            provider: Some("Tavily".into()),
            api_key_env: Some("MY_KEY".into()),
            ..Default::default()
        };
        let b = resolve(&o, &env(&[("MY_KEY", "k"), ("BRAVE_API_KEY", "b")])).unwrap();
        assert_eq!(
            (b.provider, b.key.as_deref(), b.key_env.as_deref()),
            (Provider::Tavily, Some("k"), Some("MY_KEY"))
        );
        let o = SearchOptions {
            provider: Some("brave".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve(&o, &env(&[])).unwrap_err(),
            "web search is set to Brave Search but BRAVE_API_KEY is not set; set it in the environment before starting Prometheus"
        );
        let o = SearchOptions {
            searxng_url: Some("http://localhost:8888/searx".into()),
            ..Default::default()
        };
        let b = resolve(&o, &env(&[("BRAVE_API_KEY", "b")])).unwrap();
        assert_eq!(
            (b.provider, b.base_url.as_str()),
            (Provider::Searxng, "http://localhost:8888/searx/")
        );
        let o = SearchOptions {
            provider: Some("off".into()),
            ..Default::default()
        };
        assert!(
            resolve(&o, &env(&[("BRAVE_API_KEY", "b")]))
                .unwrap_err()
                .contains("turned off")
        );
        let o = SearchOptions {
            provider: Some("google".into()),
            ..Default::default()
        };
        assert!(
            resolve(&o, &env(&[]))
                .unwrap_err()
                .contains("unknown search provider `google`")
        );
    }

    #[test]
    fn debug_never_shows_the_key() {
        let b = resolve(
            &SearchOptions::default(),
            &env(&[("BRAVE_API_KEY", "secret-key")]),
        )
        .unwrap();
        assert!(!format!("{b:?}").contains("secret-key"));
    }

    #[test]
    fn parses_brave_results() {
        let v: Value = serde_json::from_str(
            r#"{"type":"search","query":{"original":"serde"},"web":{"type":"search","results":[
              {"title":"Serde","url":"https://serde.rs/","description":"Serde is a <strong>framework</strong> for serializing &amp; deserializing.","age":"x"},
              {"title":"serde - Rust","url":"https://docs.rs/serde","description":""},
              {"title":"no url"}]}}"#,
        )
        .unwrap();
        let hits = parse(Provider::Brave, &v);
        assert_eq!(
            hits,
            vec![
                Hit {
                    title: "Serde".into(),
                    url: "https://serde.rs/".into(),
                    snippet: "Serde is a framework for serializing & deserializing.".into()
                },
                Hit {
                    title: "serde - Rust".into(),
                    url: "https://docs.rs/serde".into(),
                    snippet: String::new()
                },
            ]
        );
        assert!(parse(Provider::Brave, &json!({"query": {}})).is_empty());
    }

    #[test]
    fn parses_tavily_and_searxng_results() {
        let v = json!({"query": "q", "results": [{"title": "T", "url": "https://t.dev/a", "content": "long ".repeat(100), "score": 0.9}]});
        let hits = parse(Provider::Tavily, &v);
        assert_eq!(hits[0].url, "https://t.dev/a");
        assert_eq!(hits[0].snippet.chars().count(), 300);
        assert!(hits[0].snippet.ends_with('…'));
        let v = json!({"query": "q", "number_of_results": 0, "results": [{"title": "S", "url": "https://s.org", "content": "c", "engine": "x"}]});
        assert_eq!(
            parse(Provider::Searxng, &v),
            vec![Hit {
                title: "S".into(),
                url: "https://s.org".into(),
                snippet: "c".into()
            }]
        );
    }

    #[test]
    fn renders_numbered_results() {
        let hits = vec![
            Hit {
                title: "A".into(),
                url: "https://a".into(),
                snippet: "about a".into(),
            },
            Hit {
                title: String::new(),
                url: "https://b".into(),
                snippet: String::new(),
            },
        ];
        assert_eq!(
            render("q", Provider::Brave, &hits),
            "search \"q\" (Brave Search): 2 results\n\n1. A\n   https://a\n   about a\n\n2. (no title)\n   https://b"
        );
        assert_eq!(
            render("q", Provider::Tavily, &[]),
            "search \"q\" (Tavily): no results"
        );
    }
}
