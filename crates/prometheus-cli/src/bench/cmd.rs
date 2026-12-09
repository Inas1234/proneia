//! The `bench` subcommand: select tasks, run each arm, print and save results.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use prometheus_core::Settings;
use prometheus_models::build_adapter;

use super::report::{render, verdict};
use super::run::{Arm, Limits, RunResult, bench_chain, bench_settings, run_one};
use super::tasks::{find_python, select};

pub async fn bench_cmd(
    settings: Settings,
    workspace: &Path,
    tasks: Option<&str>,
    only: Option<&str>,
    limits: Limits,
) -> Result<()> {
    let selected = select(tasks)?;
    let spec = settings.config.model.clone();
    // The adapter sees the same trimmed config the runs use (model,
    // thinking and providers only).
    let model_config = bench_settings(&settings, Arm::RunAhead, &limits).config;
    let make = || build_adapter(&spec, &model_config);
    make().map_err(|e| {
        anyhow!("bench needs a working model: {e:#}\nrun `prometheus login` or pass --model")
    })?;
    let python = find_python()?;

    let arms: Vec<Arm> = match only {
        Some("run-ahead") => vec![Arm::RunAhead],
        Some("baseline") => vec![Arm::Baseline],
        _ => vec![Arm::RunAhead, Arm::Baseline],
    };
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let total = selected.len() * arms.len();
    let mut results = Vec::with_capacity(total);
    for task in &selected {
        for &arm in &arms {
            let model = make()?;
            let r = run_one(task, arm, &settings, &limits, &python, model).await;
            let arm_name = match arm {
                Arm::RunAhead => "run-ahead",
                Arm::Baseline => "baseline",
            };
            println!(
                "[{}/{}] {} · {} … {} ({} calls, {}s)",
                results.len() + 1,
                total,
                task.name,
                arm_name,
                verdict(&r),
                r.calls,
                r.wall_ms / 1000
            );
            results.push(r);
        }
    }
    println!("\n{}", render(&results));

    let dir = workspace.join(".prometheus").join("bench");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{started}.json"));
    let doc = results_doc(&spec, started, &limits, &results);
    std::fs::write(&path, serde_json::to_string_pretty(&doc)?)
        .with_context(|| format!("writing {}", path.display()))?;
    println!("results: {}", path.display());
    Ok(())
}

/// The saved results file: the runs plus what they ran under.
fn results_doc(spec: &str, started: u64, limits: &Limits, results: &[RunResult]) -> serde_json::Value {
    serde_json::json!({
        "model": spec,
        "prometheus_version": env!("CARGO_PKG_VERSION"),
        "started_unix": started,
        "limits": { "timeout_secs": limits.timeout.as_secs(), "max_calls": limits.max_calls },
        "chain": bench_chain(limits),
        "results": results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Cmd};
    use clap::Parser;
    use std::time::Duration;

    #[test]
    fn cli_parses_bench_flags() {
        let cli = Cli::try_parse_from([
            "prometheus", "bench", "--tasks", "snake,csv", "--only", "baseline", "--max-calls", "5",
        ])
        .unwrap();
        match cli.command {
            Some(Cmd::Bench { tasks, only, timeout, max_calls }) => {
                assert_eq!(tasks.as_deref(), Some("snake,csv"));
                assert_eq!(only.as_deref(), Some("baseline"));
                assert_eq!(timeout, 300);
                assert_eq!(max_calls, 5);
            }
            other => panic!("expected bench, got {other:?}"),
        }
    }

    #[test]
    fn cli_rejects_bad_only() {
        assert!(Cli::try_parse_from(["prometheus", "bench", "--only", "sideways"]).is_err());
    }

    #[test]
    fn cli_rejects_zero_limits() {
        assert!(Cli::try_parse_from(["prometheus", "bench", "--timeout", "0"]).is_err());
        assert!(Cli::try_parse_from(["prometheus", "bench", "--max-calls", "0"]).is_err());
        assert!(Cli::try_parse_from(["prometheus", "bench", "--timeout", "1", "--max-calls", "1"]).is_ok());
    }

    #[test]
    fn results_doc_records_chain_and_version() {
        let limits = Limits { timeout: Duration::from_secs(120), max_calls: 9 };
        let doc = results_doc("x:y", 42, &limits, &[]);
        assert_eq!(doc["prometheus_version"], env!("CARGO_PKG_VERSION"));
        let mut chain = prometheus_protocol::Config::default().chain;
        chain.timeout_secs = 120;
        assert_eq!(doc["chain"], serde_json::to_value(&chain).unwrap());
        assert_eq!(doc["limits"]["max_calls"], 9);
        assert_eq!(doc["model"], "x:y");
    }

    #[tokio::test]
    async fn bench_fails_fast_without_model() {
        let ws = tempfile::tempdir().unwrap();
        let mut settings = prometheus_core::load_settings(ws.path()).unwrap();
        settings.config.model = "not-a-spec".into();
        let limits = Limits { timeout: Duration::from_secs(5), max_calls: 2 };
        let err = bench_cmd(settings, ws.path(), None, None, limits).await.unwrap_err();
        assert!(format!("{err:#}").contains("bench needs a working model"), "{err:#}");
        assert!(!ws.path().join(".prometheus").join("bench").exists());
    }
}
