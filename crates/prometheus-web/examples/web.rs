//! Try the web steps by hand, outside an agent session:
//!
//! ```text
//! cargo run -p prometheus-web --example web -- fetch https://serde.rs/attributes.html [selector]
//! cargo run -p prometheus-web --example web -- search "serde flatten enum"
//! ```
//!
//! `search` uses the same environment as a session (BRAVE_API_KEY,
//! TAVILY_API_KEY). Saved pages go under `./.prometheus/logs/web/`.

use prometheus_protocol::Extension;
use prometheus_web::{SearchOptions, WebConfig, WebExtension, search};
use serde_json::{Map, Value};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (tool, rest) = args
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("usage: web fetch <url> [selector] | web search <query>"))?;
    let mut a = Map::new();
    match tool.as_str() {
        "fetch" => {
            a.insert(
                "url".into(),
                Value::from(rest.first().cloned().unwrap_or_default()),
            );
            if let Some(s) = rest.get(1) {
                a.insert("selector".into(), Value::from(s.clone()));
            }
        }
        _ => {
            a.insert("query".into(), Value::from(rest.join(" ")));
        }
    }
    let cfg = WebConfig {
        search: search::resolve(&SearchOptions::default(), &|k| std::env::var(k).ok()),
        ..WebConfig::default()
    };
    let web = WebExtension::new(cfg)?;
    let out = web.run_tool(tool, &a, &std::env::current_dir()?).await?;
    println!("{}", out.output);
    Ok(())
}
