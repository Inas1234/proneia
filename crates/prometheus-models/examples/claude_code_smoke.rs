//! Sends two tiny requests through the `claude-code` adapter (your Claude
//! subscription via the signed-in Claude Code CLI) and prints what came back:
//! first a one-step chain, then a prose question, both in one CLI session.
//!
//! ```text
//! cargo run -p prometheus-models --example claude_code_smoke -- [model]   # default: haiku
//! ```

use std::io::Write;
use std::time::Instant;

use prometheus_models::{auth, claude_code, parse};
use prometheus_protocol::config::ProviderConfig;
use prometheus_protocol::schema::chain_schema;
use prometheus_protocol::{Message, MessageContent, ModelOutput, ModelRequest, Role, StreamSink};

struct Print;

impl StreamSink for Print {
    fn text_delta(&self, text: &str) {
        print!("{text}");
        let _ = std::io::stdout().flush();
    }
}

const SYSTEM: &str = "You are Prometheus, a coding agent. You act by sending a chain of steps; each step has an id \
and a `do` verb (read, shell, edit, write, finish). Keep every answer as short as possible.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "haiku".to_string());
    let cfg = ProviderConfig::default();
    let status = auth::claude_code_status(cfg.command.as_deref()).await;
    println!(
        "{} [{}]",
        status.summary(),
        status.version.as_deref().unwrap_or("?")
    );

    let adapter = claude_code::build(&model, &cfg)?;
    let schema = chain_schema(&[]);
    let mut log = vec![Message::user(
        "Send a chain with exactly one step: read README.md, step id s1.",
    )];

    for turn in 1..=2 {
        println!("\n--- turn {turn} ({}) ---", adapter.id());
        let started = Instant::now();
        let req = ModelRequest {
            system: SYSTEM,
            log: &log,
            chain_schema: &schema,
            max_output_tokens: 2000,
        };
        let resp = adapter.complete(req, &Print).await?;
        let elapsed = started.elapsed();
        println!();
        let ModelOutput::Text { text } = &resp.output else {
            anyhow::bail!("unexpected output {:?}", resp.output)
        };
        match parse::extract_chain_json(text) {
            Ok(chain) => println!("chain: {}", serde_json::to_string_pretty(&chain)?),
            Err(_) => println!("prose: {text}"),
        }
        println!(
            "usage: {:?}  stop: {:?}  latency: {:.2}s",
            resp.usage,
            resp.stop_reason,
            elapsed.as_secs_f64()
        );

        log.push(Message::assistant(text.clone()));
        log.push(Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: None,
                text: "chain c1: s1 passed. README.md: \"# Prometheus\"".into(),
                is_error: false,
                images: Vec::new(),
            },
        });
        log.push(Message::user(
            "Now ask me one short question in prose instead of sending steps.",
        ));
    }
    Ok(())
}
