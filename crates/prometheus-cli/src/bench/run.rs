//! Run one bench task under one arm, isolated in a temp workspace and home.

use std::sync::Arc;
use std::time::{Duration, Instant};

use prometheus_core::{AgentOptions, RunOutcome, Settings};
use prometheus_protocol::config::{ChainConfig, PermissionMode, SafetyConfig};
use prometheus_protocol::{AutoApprove, Cancel, Config, Event, EventSink, ModelAdapter};
use serde::Serialize;

use super::tasks::{BenchTask, restore_check, run_check, write_files};

#[derive(Clone, Copy, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Arm {
    RunAhead,
    Baseline,
}

pub struct Limits {
    pub timeout: Duration,
    pub max_calls: u32,
}

#[derive(Serialize, Clone, Debug)]
pub struct RunResult {
    pub task: String,
    pub arm: Arm,
    pub passed: bool,
    pub outcome: String,
    pub calls: u32,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub wall_ms: u64,
}

/// How long a timed-out run gets, after it is cancelled, to kill its processes
/// and return.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// The chain settings every bench run uses: the defaults, with the per-chain
/// wall-clock limit clamped to the run timeout (in whole seconds, at least 1).
pub fn bench_chain(limits: &Limits) -> ChainConfig {
    let mut chain = Config::default().chain;
    let run_secs = (limits.timeout.as_millis().div_ceil(1000) as u64).max(1);
    chain.timeout_secs = chain.timeout_secs.min(run_secs);
    chain
}

/// The settings one bench run uses. Everything starts from the defaults so the
/// caller's `final_checks`, `[chain]`, `context.*`, prompt additions and agent
/// options cannot skew the comparison; only the model choice (`model`,
/// `thinking`, `providers`) is kept from `loaded`.
pub fn bench_settings(loaded: &Settings, arm: Arm, limits: &Limits) -> Settings {
    let config = Config {
        model: loaded.config.model.clone(),
        thinking: loaded.config.thinking,
        providers: loaded.config.providers.clone(),
        chain: bench_chain(limits),
        safety: SafetyConfig { mode: PermissionMode::Autonomous, ..SafetyConfig::default() },
        ..Config::default()
    };
    let agent = AgentOptions {
        baseline: arm == Arm::Baseline,
        max_turns: limits.max_calls,
        generate: loaded.agent.generate,
        // A user-level AGENTS.md would differ between machines.
        project_instructions: false,
        ..AgentOptions::default()
    };
    Settings { config, agent, model_set: true }
}

struct Silent;
impl EventSink for Silent {
    fn emit(&self, _: Event) {}
}

/// Run `task` under `arm`. Never panics or errors: setup failures are
/// recorded as `error: <msg>` so the bench keeps going. The task's `check.py`
/// always decides `passed`, whatever the model said, and is restored from the
/// embedded fixture first so the model cannot have edited it.
pub async fn run_one(
    task: &BenchTask,
    arm: Arm,
    settings: &Settings,
    limits: &Limits,
    python: &str,
    model: Arc<dyn ModelAdapter>,
) -> RunResult {
    let mut result = RunResult {
        task: task.name.to_string(),
        arm,
        passed: false,
        outcome: String::new(),
        calls: 0,
        input_tokens: 0,
        cached_input_tokens: 0,
        output_tokens: 0,
        cost_usd: None,
        wall_ms: 0,
    };
    result.outcome = match drive(task, arm, settings, limits, python, model, &mut result).await {
        Ok(outcome) => outcome,
        Err(e) => format!("error: {e:#}"),
    };
    result
}

async fn drive(
    task: &BenchTask,
    arm: Arm,
    settings: &Settings,
    limits: &Limits,
    python: &str,
    model: Arc<dyn ModelAdapter>,
    result: &mut RunResult,
) -> anyhow::Result<String> {
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    write_files(task.files, ws.path())?;

    let settings = bench_settings(settings, arm, limits);
    let parts = crate::build_parts(
        &settings,
        ws.path(),
        Vec::new(),
        prometheus_protocol::ModeCell::new(settings.config.safety.mode),
    )?;
    let mut agent = crate::agent_builder(&settings, model, &parts, ws.path())
        .home(Some(home.path().to_path_buf()))
        .persist(false)
        .build()?;

    let cancel = Cancel::new();
    let started = Instant::now();
    let ran = {
        let run = agent.run(task.prompt, &Silent, &AutoApprove, &cancel);
        tokio::pin!(run);
        match tokio::time::timeout(limits.timeout, &mut run).await {
            Ok(ran) => Some(ran),
            Err(_) => {
                // Cancel instead of dropping the run, so the executor kills the
                // whole process tree of any shell step still running.
                cancel.cancel();
                let _ = tokio::time::timeout(CANCEL_GRACE, &mut run).await;
                None
            }
        }
    };
    result.wall_ms = started.elapsed().as_millis() as u64;
    let outcome = match ran {
        None => "timeout".to_string(),
        Some(Err(e)) => format!("error: {e:#}"),
        Some(Ok(RunOutcome::Finished { .. })) => "finished".into(),
        Some(Ok(RunOutcome::Reply { .. })) => "reply".into(),
        Some(Ok(RunOutcome::MaxTurns { .. })) => "max-calls".into(),
        Some(Ok(RunOutcome::Declined { .. })) => "declined".into(),
        Some(Ok(RunOutcome::Cancelled)) => "cancelled".into(),
        Some(Ok(RunOutcome::Unparseable { .. })) => "unparseable".into(),
    };
    let stats = agent.stats();
    result.calls = stats.turns;
    result.input_tokens = stats.input_tokens;
    result.cached_input_tokens = stats.cached_input_tokens;
    result.output_tokens = stats.output_tokens;
    result.cost_usd = stats.cost_usd;
    let _ = agent.end_session().await;

    let checked = restore_check(task, ws.path()).and_then(|()| run_check(python, ws.path()));
    match checked {
        Ok(passed) => {
            result.passed = passed;
            Ok(outcome)
        }
        Err(e) => Ok(format!("error: check failed to run: {e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::tasks::{find_python, select};
    use async_trait::async_trait;
    use prometheus_protocol::{
        ModelError, ModelOutput, ModelRequest, ModelResponse, StreamSink, Tier, Usage,
    };
    use serde_json::{Value, json};
    use std::sync::Mutex;

    struct Scripted {
        replies: Mutex<Vec<ModelOutput>>,
    }

    #[async_trait]
    impl ModelAdapter for Scripted {
        fn id(&self) -> String {
            "scripted:bench".into()
        }
        fn tier(&self) -> Tier {
            Tier::Tool
        }
        fn supports_prompt_cache(&self) -> bool {
            false
        }
        fn context_window(&self) -> u32 {
            200_000
        }
        async fn complete(&self, _: ModelRequest<'_>, _: &dyn StreamSink) -> Result<ModelResponse, ModelError> {
            let mut r = self.replies.lock().unwrap();
            assert!(!r.is_empty(), "model called more often than scripted");
            Ok(ModelResponse {
                output: r.remove(0),
                usage: Usage { input_tokens: 1000, output_tokens: 100, ..Usage::default() },
                stop_reason: None,
            })
        }
    }

    struct Sleepy;
    #[async_trait]
    impl ModelAdapter for Sleepy {
        fn id(&self) -> String {
            "sleepy".into()
        }
        fn tier(&self) -> Tier {
            Tier::Tool
        }
        fn supports_prompt_cache(&self) -> bool {
            false
        }
        fn context_window(&self) -> u32 {
            200_000
        }
        async fn complete(&self, _: ModelRequest<'_>, _: &dyn StreamSink) -> Result<ModelResponse, ModelError> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            unreachable!("the run times out first")
        }
    }

    fn fix_bug() -> &'static BenchTask {
        select(Some("fix-bug")).unwrap()[0]
    }

    fn write_fix_call(task: &BenchTask) -> ModelOutput {
        let (path, content) = task.solution.iter().find(|(p, _)| *p == "stats.py").expect("stats.py solution");
        let input: Value = json!({"steps": [
            {"id": "s1", "do": "write", "path": path, "content": content, "expect": {"file_exists": true}}
        ]});
        ModelOutput::ToolCall { call_id: "c1".into(), input }
    }

    fn finish_call() -> ModelOutput {
        ModelOutput::ToolCall {
            call_id: "c2".into(),
            input: json!({"steps": [{"id": "s1", "do": "finish", "summary": "fixed"}]}),
        }
    }

    fn settings() -> Settings {
        Settings { config: Default::default(), agent: Default::default(), model_set: false }
    }

    fn limits() -> Limits {
        Limits { timeout: Duration::from_secs(60), max_calls: 20 }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn scripted_fix_passes_and_counts_calls() {
        let task = fix_bug();
        let model = Arc::new(Scripted { replies: Mutex::new(vec![write_fix_call(task), finish_call()]) });
        let r = run_one(task, Arm::RunAhead, &settings(), &limits(), &find_python().unwrap(), model).await;
        assert!(r.passed, "{r:?}");
        assert_eq!(r.outcome, "finished", "{r:?}");
        assert!(r.calls >= 1, "{r:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn check_decides_pass_even_without_finish() {
        let task = fix_bug();
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![write_fix_call(task), ModelOutput::Text { text: "All done.".into() }]),
        });
        let r = run_one(task, Arm::Baseline, &settings(), &limits(), &find_python().unwrap(), model).await;
        assert!(r.passed, "{r:?}");
        assert_eq!(r.outcome, "reply", "{r:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeout_is_recorded_and_bench_continues() {
        let limits = Limits { timeout: Duration::from_millis(200), max_calls: 20 };
        let start = Instant::now();
        let r = run_one(fix_bug(), Arm::RunAhead, &settings(), &limits, &find_python().unwrap(), Arc::new(Sleepy)).await;
        assert_eq!(r.outcome, "timeout", "{r:?}");
        assert!(!r.passed);
        assert!(r.wall_ms >= 200 && r.wall_ms < 2000, "{r:?}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn max_calls_is_recorded() {
        let read = || ModelOutput::ToolCall {
            call_id: "c".into(),
            input: json!({"steps": [{"id": "s1", "do": "read", "path": "stats.py"}]}),
        };
        let model = Arc::new(Scripted { replies: Mutex::new(vec![read(), read()]) });
        let limits = Limits { timeout: Duration::from_secs(60), max_calls: 1 };
        let r = run_one(fix_bug(), Arm::RunAhead, &settings(), &limits, &find_python().unwrap(), model).await;
        assert_eq!(r.outcome, "max-calls", "{r:?}");
        assert!(!r.passed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tampered_check_is_restored_before_checking() {
        let task = fix_bug();
        let tamper = ModelOutput::ToolCall {
            call_id: "c1".into(),
            input: json!({"steps": [
                {"id": "s1", "do": "write", "path": "check.py", "content": "pass\n", "expect": {"file_exists": true}}
            ]}),
        };
        let model = Arc::new(Scripted { replies: Mutex::new(vec![tamper, finish_call()]) });
        let r = run_one(task, Arm::RunAhead, &settings(), &limits(), &find_python().unwrap(), model).await;
        assert_eq!(r.outcome, "finished", "{r:?}");
        assert!(!r.passed, "a rewritten check.py decided the run: {r:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeout_cancels_the_run_and_kills_its_processes() {
        let py = find_python().unwrap();
        let marks = tempfile::tempdir().unwrap();
        let path = |name: &str| marks.path().join(name).to_string_lossy().replace('\\', "/");
        let (started, late) = (path("started"), path("late"));
        // `; echo` keeps the shell from exec-ing python, so python is a grandchild.
        let cmd = format!(
            "{py} -c 'import pathlib, time; pathlib.Path(\"{started}\").write_text(\"x\"); \
             time.sleep(2.5); pathlib.Path(\"{late}\").write_text(\"x\")'; echo done"
        );
        let shell = ModelOutput::ToolCall {
            call_id: "c1".into(),
            input: json!({"steps": [{"id": "s1", "do": "shell", "cmd": cmd, "expect": {"exit": 0}}]}),
        };
        let model = Arc::new(Scripted { replies: Mutex::new(vec![shell]) });
        let limits = Limits { timeout: Duration::from_millis(1500), max_calls: 20 };
        let start = Instant::now();
        let r = run_one(fix_bug(), Arm::RunAhead, &settings(), &limits, &py, model).await;
        assert_eq!(r.outcome, "timeout", "{r:?}");
        assert!(marks.path().join("started").exists(), "the shell step never ran: {r:?}");
        tokio::time::sleep(Duration::from_millis(4500).saturating_sub(start.elapsed())).await;
        assert!(!marks.path().join("late").exists(), "the run's python outlived the timeout");
    }

    #[test]
    fn bench_settings_keep_only_model_thinking_and_providers() {
        use prometheus_protocol::config::{ProviderConfig, ThinkingEffort};
        let mut loaded = settings();
        loaded.config.model = "openai:gpt-5".into();
        loaded.config.thinking = ThinkingEffort::High;
        loaded.config.providers.insert("openai".into(), ProviderConfig { price_input: Some(1.0), ..Default::default() });
        loaded.config.final_checks = vec!["cargo test".into()];
        loaded.config.chain.initial_max = 3;
        loaded.config.system_prompt_append = Some("be terse".into());
        loaded.config.context.load_notes = false;
        loaded.agent.max_output_tokens = Some(123);
        loaded.agent.baseline = true;

        let limits = Limits { timeout: Duration::from_secs(300), max_calls: 7 };
        let s = bench_settings(&loaded, Arm::RunAhead, &limits);
        let mut want = prometheus_protocol::Config {
            model: loaded.config.model.clone(),
            thinking: ThinkingEffort::High,
            providers: loaded.config.providers.clone(),
            ..Default::default()
        };
        want.safety.mode = PermissionMode::Autonomous;
        want.chain.timeout_secs = 300;
        assert_eq!(s.config, want);
        assert_eq!(
            s.agent,
            prometheus_core::AgentOptions { baseline: false, max_turns: 7, project_instructions: false, ..Default::default() }
        );
        assert!(bench_settings(&loaded, Arm::Baseline, &limits).agent.baseline);
        let mut on = loaded.clone();
        on.agent.generate = true;
        assert!(bench_settings(&on, Arm::RunAhead, &limits).agent.generate);
    }

    #[test]
    fn bench_settings_clamp_chain_timeout_to_the_run_timeout() {
        let at = |timeout| bench_settings(&settings(), Arm::RunAhead, &Limits { timeout, max_calls: 5 });
        assert_eq!(at(Duration::from_secs(120)).config.chain.timeout_secs, 120);
        assert_eq!(at(Duration::from_millis(200)).config.chain.timeout_secs, 1);
        assert_eq!(at(Duration::from_secs(5000)).config.chain.timeout_secs, 600);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unrunnable_check_is_an_error_outcome() {
        let task = fix_bug();
        let model = Arc::new(Scripted { replies: Mutex::new(vec![write_fix_call(task), finish_call()]) });
        let r = run_one(task, Arm::RunAhead, &settings(), &limits(), "no-such-python-xyz", model).await;
        assert!(r.outcome.starts_with("error: check failed to run"), "{r:?}");
        assert!(!r.passed);
    }
}
