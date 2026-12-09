//! Plays the scripted demo through the real renderer.
//!
//! ```text
//! cargo run -p prometheus-tui --example demo [-- --theme ash|mono|path.toml] [--speed 2] [--ascii]
//! ```

use prometheus_protocol::config::UiConfig;
use prometheus_tui::{Theme, Tui, TuiOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut ui = UiConfig::default();
    let mut speed = 1.0f32;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--theme" => ui.theme = args.next().unwrap_or_else(|| "ember".into()),
            "--speed" => speed = args.next().and_then(|s| s.parse().ok()).unwrap_or(1.0),
            "--ascii" => ui.unicode = false,
            "--thinking" => ui.show_thinking = true,
            other => anyhow::bail!("unknown argument {other}; try --theme ash, --speed 2, --ascii"),
        }
    }
    let tui = Tui::new(Theme::from_config(&ui)?, TuiOptions::from_config(&ui))?;
    prometheus_tui::demo::run(&tui, speed).await?;
    tui.shutdown();
    Ok(())
}
