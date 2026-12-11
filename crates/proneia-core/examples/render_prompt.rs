//! Print the system prompt Proneia would send for a workspace.
//!
//! `cargo run -p proneia-core --example render_prompt -- [workspace] [tool|schema|text] [cap]`

use std::path::PathBuf;

use proneia_core::prompt::{
    PromptInputs, REPO_MAP_LINES, load_notes, render_system_prompt, repo_map,
};
use proneia_protocol::Tier;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let ws = std::path::absolute(PathBuf::from(args.next().unwrap_or_else(|| ".".into())))?;
    let tier = match args.next().as_deref() {
        Some("text") => Tier::Text,
        Some("schema") => Tier::Schema,
        _ => Tier::Tool,
    };
    let config = proneia_core::load_config(&ws)?;
    let cap = args
        .next()
        .and_then(|c| c.parse().ok())
        .unwrap_or(config.chain.initial_max);
    let map = repo_map(&ws, REPO_MAP_LINES);
    let notes = load_notes(&ws);
    let instructions = proneia_core::instructions::load_instructions(
        proneia_core::proneia_home().as_deref(),
        &ws,
        proneia_core::instructions::MAX_INSTRUCTION_BYTES,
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
