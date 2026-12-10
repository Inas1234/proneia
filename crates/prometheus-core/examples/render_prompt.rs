//! Print the system prompt Prometheus would send for a workspace.
//!
//! `cargo run -p prometheus-core --example render_prompt -- [workspace] [tool|schema|text] [cap]`

use std::path::PathBuf;

use prometheus_core::prompt::{
    PromptInputs, REPO_MAP_LINES, load_notes, render_system_prompt, repo_map,
};
use prometheus_protocol::Tier;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let ws = std::path::absolute(PathBuf::from(args.next().unwrap_or_else(|| ".".into())))?;
    let tier = match args.next().as_deref() {
        Some("text") => Tier::Text,
        Some("schema") => Tier::Schema,
        _ => Tier::Tool,
    };
    let config = prometheus_core::load_config(&ws)?;
    let cap = args
        .next()
        .and_then(|c| c.parse().ok())
        .unwrap_or(config.chain.initial_max);
    let map = repo_map(&ws, REPO_MAP_LINES);
    let notes = load_notes(&ws);
    let instructions = prometheus_core::instructions::load_instructions(
        prometheus_core::prometheus_home().as_deref(),
        &ws,
        prometheus_core::instructions::MAX_INSTRUCTION_BYTES,
    );
    print!(
        "{}",
        render_system_prompt(&PromptInputs {
            workspace: &ws,
            config: &config,
            tier,
            chain_cap: cap,
            tools: &[],
            predicates: &[],
            extension_prompts: &[],
            repo_map: map.as_deref(),
            notes: notes.as_deref(),
            instructions: &instructions,
            native_web_search: false,
        })
    );
    Ok(())
}
