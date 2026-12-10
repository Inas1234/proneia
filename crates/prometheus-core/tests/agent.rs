//! Agent loop tests against a scripted model and a scripted chain runner.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use prometheus_core::{Agent, AgentBuilder, ModelsStore, RetryPolicy, RunOutcome, read_events};
use prometheus_protocol::{
    Action, AutoApprove, Cancel, Chain, ChainOutcome, ChainReport, ChainRunner, CheckpointBackend,
    CheckpointId, Config, Event, EventSink, Extension, FeedItem, Image, Message, MessageContent,
    ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse, PredicateResult,
    RestoreSummary, Role, RunContext, SideEffect, Step, StepFeed, StepOutput, StepReport,
    StepStatus, StreamSink, StreamedRun, Tier, ToolSpec, Usage,
};
use serde_json::{Value, json};

// --- scripted model ----------------------------------------------------------

struct Seen {
    system: String,
    log: Vec<Message>,
    schema: Value,
    max_output_tokens: u32,
}

/// One piece of a scripted `run_chain` input stream.
#[derive(Clone)]
enum Chunk {
    /// A `tool_input_delta`.
    Json(String),
    /// Hold the stream until the condition holds (fails after 10s).
    Until(&'static str, Arc<dyn Fn() -> bool + Send + Sync>),
}

struct MockModel {
    tier: Tier,
    window: AtomicU32,
    delay: Duration,
    script: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
    /// Tool-input streams, one per call (calls past the end stream nothing).
    streams: Mutex<VecDeque<Vec<Chunk>>>,
    seen: Mutex<Vec<Seen>>,
    /// When `complete` was first called.
    first_call: Mutex<Option<Instant>>,
    /// When each `complete` returned.
    returned: Mutex<Vec<Instant>>,
    /// `(default, max)` output tokens, when not the trait's defaults.
    output_limits: Option<(u32, u32)>,
}

impl MockModel {
    fn new(tier: Tier, script: Vec<Result<ModelResponse, ModelError>>) -> Arc<Self> {
        Arc::new(Self {
            tier,
            window: AtomicU32::new(200_000),
            delay: Duration::ZERO,
            script: Mutex::new(script.into()),
            streams: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            first_call: Mutex::new(None),
            returned: Mutex::new(Vec::new()),
            output_limits: None,
        })
    }
    fn with_output_limits(tier: Tier, script: Vec<Result<ModelResponse, ModelError>>, default: u32, max: u32) -> Arc<Self> {
        let mut m = Arc::into_inner(Self::new(tier, script)).unwrap();
        m.output_limits = Some((default, max));
        Arc::new(m)
    }
    fn limits_seen(&self) -> Vec<u32> {
        self.seen.lock().unwrap().iter().map(|s| s.max_output_tokens).collect()
    }
    fn streaming(
        script: Vec<Result<ModelResponse, ModelError>>,
        streams: Vec<Vec<Chunk>>,
    ) -> Arc<Self> {
        let m = Self::new(Tier::Tool, script);
        *m.streams.lock().unwrap() = streams.into();
        m
    }
    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

#[async_trait]
impl ModelAdapter for MockModel {
    fn id(&self) -> String {
        "mock:m".into()
    }
    fn tier(&self) -> Tier {
        self.tier
    }
    fn supports_prompt_cache(&self) -> bool {
        true
    }
    fn context_window(&self) -> u32 {
        self.window.load(Ordering::SeqCst)
    }
    fn default_output_tokens(&self) -> u32 {
        self.output_limits.map_or(16_000, |l| l.0)
    }
    fn max_output_tokens(&self) -> u32 {
        self.output_limits.map_or(16_000, |l| l.1)
    }
    async fn complete(
        &self,
        req: ModelRequest<'_>,
        sink: &dyn StreamSink,
    ) -> Result<ModelResponse, ModelError> {
        self.first_call
            .lock()
            .unwrap()
            .get_or_insert_with(Instant::now);
        self.seen.lock().unwrap().push(Seen {
            system: req.system.to_string(),
            log: req.log.to_vec(),
            schema: req.chain_schema.clone(),
            max_output_tokens: req.max_output_tokens,
        });
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        sink.text_delta("…");
        let stream = self.streams.lock().unwrap().pop_front().unwrap_or_default();
        for c in stream {
            match c {
                Chunk::Json(j) => sink.tool_input_delta(&j),
                Chunk::Until(what, cond) => {
                    let t0 = Instant::now();
                    while !cond() {
                        assert!(t0.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
        }
        self.returned.lock().unwrap().push(Instant::now());
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(ModelError::Other("script exhausted".into())))
    }
}

fn usage() -> Usage {
    Usage {
        input_tokens: 100,
        cached_input_tokens: 80,
        cache_write_tokens: 0,
        output_tokens: 10,
        cost_usd: Some(0.01),
    }
}

fn tool(id: &str, input: Value) -> Result<ModelResponse, ModelError> {
    Ok(ModelResponse {
        output: ModelOutput::ToolCall {
            call_id: id.into(),
            input,
        },
        usage: usage(),
        stop_reason: Some("tool_use".into()),
    })
}

fn text(t: &str) -> Result<ModelResponse, ModelError> {
    Ok(ModelResponse {
        output: ModelOutput::Text { text: t.into() },
        usage: usage(),
        stop_reason: None,
    })
}

fn edit_test_finish() -> Value {
    json!({"note": "fix", "steps": [
        {"id": "s1", "do": "edit", "path": "a.py", "find": "x", "replace": "y", "expect": {"applied": 1}},
        {"id": "s2", "do": "shell", "cmd": "pytest -q", "expect": {"exit": 0, "contains": "passed"}},
        {"id": "s3", "do": "finish", "summary": "done"}
    ]})
}

fn reads() -> Value {
    json!({"note": "look", "steps": [
        {"id": "s1", "do": "read", "path": "a.py"},
        {"id": "s2", "do": "read", "path": "b.py"}
    ]})
}

fn finish_only() -> Value {
    json!({"steps": [{"id": "s1", "do": "finish", "summary": "done"}]})
}

// --- scripted runner ---------------------------------------------------------

#[derive(Clone, Copy)]
enum Run {
    /// Every step passes (a trailing finish passes its checks).
    Clean,
    /// The step at this index surprises.
    Surprise(usize),
    /// Final checks fail.
    FinishFails,
    Reject,
    Decline,
    /// Clean, then trips the cancel flag.
    CleanThenCancel,
}

struct MockRunner {
    script: Mutex<VecDeque<Run>>,
    seen: Mutex<Vec<(String, u32)>>,
    began: Mutex<Vec<String>>,
    /// Every chain the runner was given, in order.
    chains: Mutex<Vec<Chain>>,
    ended: AtomicU32,
    observe_chars: usize,
    emit_finished: bool,
}

impl MockRunner {
    fn new(script: Vec<Run>) -> Arc<Self> {
        Self::with(script, 40, false)
    }
    fn with(script: Vec<Run>, observe_chars: usize, emit_finished: bool) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            seen: Mutex::new(Vec::new()),
            began: Mutex::new(Vec::new()),
            chains: Mutex::new(Vec::new()),
            ended: AtomicU32::new(0),
            observe_chars,
            emit_finished,
        })
    }
    fn caps(&self) -> Vec<u32> {
        self.seen.lock().unwrap().iter().map(|s| s.1).collect()
    }
    fn ids(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.0.clone())
            .collect()
    }
}

fn step_report(chain_id: &str, s: &prometheus_protocol::Step, status: StepStatus) -> StepReport {
    let mutating = matches!(s.action, Action::Edit { .. } | Action::Write { .. });
    StepReport {
        id: s.id.clone(),
        kind: s.action.kind(),
        verb: s.action.verb().to_string(),
        summary: s.action.summary(),
        status,
        predicates: Vec::new(),
        duration_ms: 1,
        checkpoint: (mutating && status != StepStatus::Pending && status != StepStatus::Skipped)
            .then(|| CheckpointId(format!("{chain_id}-{}", s.id))),
        output: None,
    }
}

#[async_trait]
impl ChainRunner for MockRunner {
    async fn begin_task(&self, task_id: &str) -> anyhow::Result<()> {
        self.began.lock().unwrap().push(task_id.to_string());
        Ok(())
    }

    async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport {
        self.seen
            .lock()
            .unwrap()
            .push((cx.chain_id.to_string(), cx.max_steps));
        self.chains.lock().unwrap().push(chain.clone());
        let plan = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .expect("runner script exhausted");
        let id = cx.chain_id;
        let n = chain.steps.len();
        let mut steps = Vec::new();
        let (outcome, model_text) = match plan {
            Run::Clean | Run::CleanThenCancel => {
                let mut body = String::new();
                for s in &chain.steps {
                    let observe = s.action.is_observe();
                    let mut r = step_report(
                        id,
                        s,
                        if observe {
                            StepStatus::Observed
                        } else {
                            StepStatus::Passed
                        },
                    );
                    if observe {
                        let content = "x".repeat(self.observe_chars);
                        body.push_str(&format!(
                            "\n--- {} {} ---\n{}",
                            s.id,
                            s.action.summary(),
                            content
                        ));
                        r.output = Some(StepOutput {
                            shown: content,
                            total_lines: 1,
                            truncated: false,
                            log_path: None,
                            exit_code: None,
                            images: Vec::new(),
                        });
                    }
                    steps.push(r);
                }
                if plan == Run::CleanThenCancel {
                    cx.cancel.cancel();
                }
                let outcome = match &chain.steps.last().unwrap().action {
                    Action::Finish { summary } => ChainOutcome::Finished {
                        summary: summary.clone(),
                        checks_passed: true,
                    },
                    _ => ChainOutcome::Clean,
                };
                (
                    outcome,
                    format!("chain {id}: {n}/{n} steps as expected{body}"),
                )
            }
            Run::Surprise(at) => {
                for (i, s) in chain.steps.iter().enumerate() {
                    let status = match i.cmp(&at) {
                        std::cmp::Ordering::Less => StepStatus::Passed,
                        std::cmp::Ordering::Equal => StepStatus::Surprised,
                        std::cmp::Ordering::Greater => StepStatus::Skipped,
                    };
                    let mut r = step_report(id, s, status);
                    if status == StepStatus::Surprised {
                        r.predicates = vec![PredicateResult::fail("exit", "exit 0", "exit 1")];
                        r.output = Some(StepOutput {
                            shown: "collected 3 items\nE   ImportError: boom\n1 failed in 0.01s"
                                .into(),
                            total_lines: 3,
                            truncated: false,
                            log_path: None,
                            exit_code: Some(1),
                            images: Vec::new(),
                        });
                    }
                    steps.push(r);
                }
                let sid = chain.steps[at].id.clone();
                (
                    ChainOutcome::Surprise {
                        step_id: sid.clone(),
                        workspace: format!("restored to before {sid}"),
                    },
                    format!("SURPRISE in chain {id} at {sid}\nexpected: exit 0\ngot:      exit 1"),
                )
            }
            Run::FinishFails => {
                for s in &chain.steps {
                    let fin = matches!(s.action, Action::Finish { .. });
                    let mut r = step_report(
                        id,
                        s,
                        if fin {
                            StepStatus::Surprised
                        } else {
                            StepStatus::Passed
                        },
                    );
                    if fin {
                        r.predicates = vec![PredicateResult::fail("exit", "exit 0", "exit 101")];
                    }
                    steps.push(r);
                }
                (
                    ChainOutcome::Finished {
                        summary: "done".into(),
                        checks_passed: false,
                    },
                    format!("chain {id}: final checks failed\n`cargo test` exit 101"),
                )
            }
            Run::Reject => (
                ChainOutcome::Rejected {
                    errors: vec!["too long".into()],
                },
                format!("chain {id} rejected: too long"),
            ),
            Run::Decline => (
                ChainOutcome::Declined {
                    reason: "user said no".into(),
                },
                String::new(),
            ),
        };
        let report = ChainReport {
            chain_id: id.into(),
            note: chain.note.clone(),
            atomic: chain.atomic,
            steps,
            outcome,
            duration_ms: 3,
            model_text,
        };
        if self.emit_finished {
            cx.events.emit(Event::ChainFinished {
                report: report.clone(),
            });
        }
        report
    }

    async fn end_task(&self) -> anyhow::Result<()> {
        self.ended.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl PartialEq for Run {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

// --- helpers -------------------------------------------------------------------

#[derive(Default)]
struct Events(Mutex<Vec<Event>>);

impl EventSink for Events {
    fn emit(&self, e: Event) {
        self.0.lock().unwrap().push(e);
    }
}

impl Events {
    fn all(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }
    fn count(&self, f: impl Fn(&Event) -> bool) -> usize {
        self.all().iter().filter(|e| f(e)).count()
    }
}

struct Env {
    ws: tempfile::TempDir,
    home: tempfile::TempDir,
}

fn env() -> Env {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.py"), "x = 1\n").unwrap();
    Env {
        ws,
        home: tempfile::tempdir().unwrap(),
    }
}

fn builder(
    env: &Env,
    config: Config,
    model: &Arc<MockModel>,
    runner: &Arc<MockRunner>,
) -> AgentBuilder {
    Agent::builder(config, model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .retry(RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        })
}

async fn run(agent: &mut Agent, msg: &str, ev: &Events) -> anyhow::Result<RunOutcome> {
    agent.run(msg, ev, &AutoApprove, &Cancel::new()).await
}

fn result_text(m: &Message) -> (&Option<String>, &str, bool) {
    match &m.content {
        MessageContent::ChainResult {
            call_id,
            text,
            is_error,
            ..
        } => (call_id, text.as_str(), *is_error),
        other => panic!("expected a chain result, got {other:?}"),
    }
}

// --- tests -----------------------------------------------------------------------

#[tokio::test]
async fn clean_chain_finishes_in_one_turn() {
    let env = env();
    let model = MockModel::new(Tier::Tool, vec![tool("t1", edit_test_finish())]);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "fix it", &ev).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Finished {
            summary: "done".into()
        }
    );

    let s = agent.stats();
    assert_eq!(
        (s.turns, s.chains, s.clean_chains, s.surprise_chains),
        (1, 1, 1, 0)
    );
    assert_eq!((s.steps_run, s.turns_saved), (3, 2));
    assert_eq!(
        (s.input_tokens, s.cached_input_tokens, s.output_tokens),
        (100, 80, 10)
    );
    assert_eq!(s.cost_usd, Some(0.01));
    assert_eq!(s.max_chain_len, 8);

    assert_eq!(runner.ids(), vec!["c1"]);
    assert_eq!(runner.caps(), vec![8]);
    assert_eq!(
        *runner.began.lock().unwrap(),
        vec![agent.session_id().to_string()]
    );

    let log = agent.log();
    assert_eq!(log.len(), 3);
    assert_eq!(log[0], Message::user("fix it"));
    assert!(
        matches!(&log[1].content, MessageContent::ChainCall { call_id: Some(id), input } if id == "t1" && *input == edit_test_finish())
    );
    let (call_id, txt, is_error) = result_text(&log[2]);
    assert_eq!(call_id.as_deref(), Some("t1"));
    assert_eq!(txt, "chain c1: 3/3 steps as expected");
    assert!(!is_error);

    let names: Vec<&str> = ev
        .all()
        .iter()
        .map(|e| match e {
            Event::SessionStarted { .. } => "session",
            Event::UserMessage { .. } => "user",
            Event::TurnStarted { .. } => "turn",
            Event::ModelTextDelta { .. } => "delta",
            Event::TurnFinished { .. } => "turn_done",
            Event::ChainParsed { .. } => "parsed",
            Event::ChainFinished { .. } => "chain_done",
            Event::TaskFinished { .. } => "task_done",
            Event::StatsUpdated { .. } => "stats",
            _ => "other",
        })
        .filter(|n| *n != "stats")
        .collect();
    assert_eq!(
        names,
        vec![
            "session",
            "user",
            "turn",
            "delta",
            "turn_done",
            "parsed",
            "chain_done",
            "task_done"
        ]
    );
    assert!(matches!(ev.all().last(), Some(Event::StatsUpdated { .. })));

    agent.end_session().await.unwrap();
    assert_eq!(runner.ended.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn surprise_continues_the_loop_and_writes_one_deduped_note() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            tool("t1", edit_test_finish()),
            tool("t2", edit_test_finish()),
            tool("t3", edit_test_finish()),
        ],
    );
    let runner = MockRunner::new(vec![Run::Surprise(1), Run::Surprise(1), Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "fix it", &ev).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Finished {
            summary: "done".into()
        }
    );
    let s = agent.stats();
    assert_eq!(
        (s.turns, s.chains, s.clean_chains, s.surprise_chains),
        (3, 3, 1, 2)
    );
    assert_eq!(runner.ids(), vec!["c1", "c2", "c3"]);

    let (_, txt, is_error) = result_text(&agent.log()[2]);
    assert!(txt.starts_with("SURPRISE in chain c1 at s2"));
    assert!(is_error);

    let notes = std::fs::read_to_string(env.ws.path().join(".prometheus/notes.md")).unwrap();
    assert_eq!(
        notes,
        "- shell pytest -q: expected exit 0, got exit 1 (ImportError: boom)\n"
    );
    assert_eq!(
        ev.count(|e| matches!(e, Event::NoteAdded { .. })),
        1,
        "the repeat surprise is deduped"
    );

    // The next session loads the note into its stable prefix.
    let model2 = MockModel::new(Tier::Tool, vec![]);
    let agent2 = builder(&env, Config::default(), &model2, &runner)
        .build()
        .unwrap();
    assert!(
        agent2
            .system_prompt()
            .contains("## Notes from earlier sessions")
    );
    assert!(
        agent2
            .system_prompt()
            .contains("got exit 1 (ImportError: boom)")
    );
    assert!(!agent.system_prompt().contains("boom"), "never mid-session");
}

#[tokio::test]
async fn prose_returns_control_and_follow_ups_extend_the_same_log() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            text("Which file do you mean?"),
            tool("t1", reads()),
            tool("t2", edit_test_finish()),
        ],
    );
    let runner = MockRunner::new(vec![Run::Clean, Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "fix the bug", &ev).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Reply {
            text: "Which file do you mean?".into()
        }
    );
    assert_eq!(ev.count(|e| matches!(e, Event::AssistantText { .. })), 1);

    let out = run(&mut agent, "the parser", &ev).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Finished {
            summary: "done".into()
        }
    );
    assert_eq!(agent.stats().turns, 3);
    assert_eq!(ev.count(|e| matches!(e, Event::SessionStarted { .. })), 1);

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    // The prefix is byte-stable and the log is append-only: cache-friendly.
    for w in seen.windows(2) {
        assert_eq!(w[0].system, w[1].system);
        assert!(w[1].log.starts_with(&w[0].log));
    }
    assert_eq!(
        seen[1].log,
        vec![
            Message::user("fix the bug"),
            Message::assistant("Which file do you mean?"),
            Message::user("the parser")
        ]
    );
    assert_eq!(seen[0].system, agent.system_prompt());
}

#[tokio::test]
async fn text_tier_parse_failure_gets_exactly_one_repair() {
    let env = env();
    let good = format!("Reading first.\n```json\n{}\n```", reads());
    let model = MockModel::new(
        Tier::Text,
        vec![
            text("```json\n{\"steps\": [{\"id\": \"s1\" \"do\": \"read\"}]}\n```"),
            text(&good),
            text("Both files look fine."),
        ],
    );
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "check the files", &ev).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Reply {
            text: "Both files look fine.".into()
        }
    );
    assert_eq!(agent.stats().turns, 3, "the repair counts as a turn");
    assert_eq!(agent.stats().chains, 1);
    assert_eq!(runner.ids(), vec!["c2"], "c1 was the unparseable reply");

    let log = agent.log();
    assert_eq!(log.len(), 6);
    assert!(
        matches!(&log[1].content, MessageContent::Text { text } if text.contains("\"s1\" \"do\""))
    );
    assert!(
        matches!(&log[2], Message { role: Role::User, content: MessageContent::Text { text } } if text.starts_with("[harness] Your last reply could not be used as a chain") && text.contains("```json"))
    );
    assert!(
        matches!(&log[3].content, MessageContent::ChainCall { call_id: None, input } if *input == reads())
    );
    assert_eq!(result_text(&log[4]).0, &None);
    assert_eq!(
        ev.count(|e| matches!(e, Event::ChainRejected { chain_id, .. } if chain_id == "c1")),
        1
    );

    // Two bad replies in a row: one repair, then give up.
    let model = MockModel::new(
        Tier::Text,
        vec![text("```json\n{oops\n```"), text("{\"steps\": 5}")],
    );
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "go", &ev).await.unwrap();
    assert!(matches!(out, RunOutcome::Unparseable { .. }));
    assert_eq!(model.calls(), 2);
    assert_eq!(ev.count(|e| matches!(e, Event::Error { .. })), 1);
    assert_eq!(agent.log().len(), 4, "user, bad, repair, bad");
}

#[tokio::test]
async fn bad_tool_input_gets_an_error_result_for_its_call_id() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            tool("t1", json!({"steps": [{"id": "s1", "path": "a"}]})),
            tool("t2", finish_only()),
        ],
    );
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Finished {
            summary: "done".into()
        }
    );
    let (call_id, txt, is_error) = result_text(&agent.log()[2]);
    assert_eq!(call_id.as_deref(), Some("t1"));
    assert!(txt.contains("step s1 is missing `do`") && txt.contains("`run_chain` tool call"));
    assert!(is_error);
    assert_eq!(runner.ids(), vec!["c2"]);
}

#[tokio::test]
async fn retryable_errors_back_off_and_others_fail() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            Err(ModelError::RateLimited {
                retry_after_secs: Some(0),
            }),
            Err(ModelError::Overloaded("busy".into())),
            tool("t1", finish_only()),
        ],
    );
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    assert_eq!(
        run(&mut agent, "go", &ev).await.unwrap(),
        RunOutcome::Finished {
            summary: "done".into()
        }
    );
    assert_eq!(agent.stats().turns, 1, "failed attempts are not turns");
    assert_eq!(
        ev.count(|e| matches!(e, Event::Notice { message, .. } if message.contains("retrying"))),
        2
    );
    assert_eq!(ev.count(|e| matches!(e, Event::TurnStarted { .. })), 1);

    let model = MockModel::new(Tier::Tool, vec![Err(ModelError::Auth("sign in".into()))]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    let err = run(&mut agent, "go", &ev).await.unwrap_err();
    assert!(err.to_string().contains("not signed in"));
    assert_eq!(model.calls(), 1);
    assert_eq!(ev.count(|e| matches!(e, Event::Error { .. })), 1);

    let model = MockModel::new(
        Tier::Tool,
        (0..4)
            .map(|_| Err(ModelError::Network("down".into())))
            .collect(),
    );
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    assert!(run(&mut agent, "go", &Events::default()).await.is_err());
    assert_eq!(model.calls(), 4, "1 try + 3 retries");
}

/// A garbled or empty reply is asked for again, twice at most.
#[tokio::test]
async fn unusable_replies_are_asked_for_again() {
    let env = env();
    let bad = || Err(ModelError::BadResponse("empty response".into()));
    let model = MockModel::new(Tier::Tool, vec![bad(), bad(), tool("t1", finish_only())]);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner).build().unwrap();
    let ev = Events::default();
    assert_eq!(
        run(&mut agent, "go", &ev).await.unwrap(),
        RunOutcome::Finished { summary: "done".into() }
    );
    assert_eq!(
        ev.count(|e| matches!(e, Event::Notice { message, .. } if message.contains("asking again"))),
        2
    );

    let model = MockModel::new(Tier::Tool, vec![bad(), bad(), bad()]);
    let mut agent = builder(&env, Config::default(), &model, &runner).build().unwrap();
    let ev = Events::default();
    assert!(run(&mut agent, "go", &ev).await.is_err());
    assert_eq!(model.calls(), 3, "1 try + 2 more");
    assert_eq!(ev.count(|e| matches!(e, Event::Error { .. })), 1);
}

#[tokio::test]
async fn output_limit_uses_the_model_default_and_retries_once_at_its_max() {
    let env = env();
    let cut = || Err(ModelError::OutputLimit("cut off at 64000 tokens".into()));
    let model = MockModel::with_output_limits(Tier::Tool, vec![cut(), tool("t1", finish_only())], 64_000, 128_000);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner).build().unwrap();
    let ev = Events::default();
    assert_eq!(
        run(&mut agent, "go", &ev).await.unwrap(),
        RunOutcome::Finished { summary: "done".into() }
    );
    assert_eq!(model.limits_seen(), vec![64_000, 128_000], "default first, then the model's max");
    assert_eq!(ev.count(|e| matches!(e, Event::Notice { message, .. } if message.contains("128000"))), 1);
    assert_eq!(ev.count(|e| matches!(e, Event::Error { .. })), 0);

    // At the max already: no second try at the same size.
    let model = MockModel::with_output_limits(Tier::Tool, vec![cut(), cut()], 64_000, 128_000);
    let mut agent = builder(&env, Config::default(), &model, &runner).build().unwrap();
    let err = run(&mut agent, "go", &Events::default()).await.unwrap_err();
    assert!(err.to_string().contains("cut off"), "{err}");
    assert_eq!(model.limits_seen(), vec![64_000, 128_000]);

    // A limit set in config is the user's cap: it is used and never raised.
    let model = MockModel::with_output_limits(Tier::Tool, vec![cut()], 64_000, 128_000);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .options(prometheus_core::AgentOptions { max_output_tokens: Some(8_000), ..Default::default() })
        .build()
        .unwrap();
    assert!(run(&mut agent, "go", &Events::default()).await.is_err());
    assert_eq!(model.limits_seen(), vec![8_000]);
}

#[tokio::test]
async fn failed_final_checks_continue_and_declines_stop() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![tool("t1", finish_only()), tool("t2", finish_only())],
    );
    let runner = MockRunner::new(vec![Run::FinishFails, Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    assert_eq!(
        run(&mut agent, "go", &ev).await.unwrap(),
        RunOutcome::Finished {
            summary: "done".into()
        }
    );
    assert_eq!((agent.stats().turns, agent.stats().surprise_chains), (2, 1));
    assert_eq!(ev.count(|e| matches!(e, Event::TaskFinished { .. })), 1);
    assert!(result_text(&agent.log()[2]).2);

    let model = MockModel::new(Tier::Tool, vec![tool("t1", reads())]);
    let runner = MockRunner::new(vec![Run::Decline]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(
        out,
        RunOutcome::Declined {
            reason: "user said no".into()
        }
    );
    assert_eq!(agent.stats().chains, 0, "declined chains don't count");
    assert_eq!(
        result_text(&agent.log()[2]).1,
        "chain c1 was not run: user said no"
    );
}

#[tokio::test]
async fn rejected_chains_count_against_the_clean_rate() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![tool("t1", reads()), tool("t2", finish_only())],
    );
    let runner = MockRunner::new(vec![Run::Reject, Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!((agent.stats().chains, agent.stats().clean_chains), (2, 1));
    assert!(result_text(&agent.log()[2]).2);
}

#[tokio::test]
async fn max_turns_stops_the_run() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            tool("t1", reads()),
            tool("t2", reads()),
            tool("t3", reads()),
        ],
    );
    let runner = MockRunner::new(vec![Run::Clean, Run::Clean, Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .max_turns(2)
        .build()
        .unwrap();
    let ev = Events::default();
    assert_eq!(
        run(&mut agent, "go", &ev).await.unwrap(),
        RunOutcome::MaxTurns { turns: 2 }
    );
    assert_eq!(model.calls(), 2);
}

#[tokio::test]
async fn cancel_stops_after_the_chain_and_interrupts_model_calls() {
    let env = env();
    let model = MockModel::new(Tier::Tool, vec![tool("t1", reads()), tool("t2", reads())]);
    let runner = MockRunner::new(vec![Run::CleanThenCancel]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let cancel = Cancel::new();
    let out = agent
        .run("go", &Events::default(), &AutoApprove, &cancel)
        .await
        .unwrap();
    assert_eq!(out, RunOutcome::Cancelled);
    assert_eq!(model.calls(), 1);
    assert_eq!(agent.log().len(), 3, "the chain result is still logged");

    let slow = Arc::new(MockModel {
        tier: Tier::Tool,
        window: AtomicU32::new(200_000),
        delay: Duration::from_secs(30),
        script: Mutex::new(VecDeque::new()),
        streams: Mutex::new(VecDeque::new()),
        seen: Mutex::new(Vec::new()),
        first_call: Mutex::new(None),
        returned: Mutex::new(Vec::new()),
        output_limits: None,
    });
    let mut agent = builder(&env, Config::default(), &slow, &runner)
        .build()
        .unwrap();
    let cancel = Cancel::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c2.cancel();
    });
    let t = Instant::now();
    let out = agent
        .run("go", &Events::default(), &AutoApprove, &cancel)
        .await
        .unwrap();
    assert_eq!(out, RunOutcome::Cancelled);
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn chain_cap_adapts_persists_and_tells_the_model() {
    let env = env();
    let mut config = Config::default();
    config.chain.window = 2;
    let model = MockModel::new(
        Tier::Tool,
        vec![
            tool("t1", reads()),
            tool("t2", reads()),
            tool("t3", reads()),
            tool("t4", reads()),
            tool("t5", finish_only()),
        ],
    );
    let runner = MockRunner::new(vec![Run::Clean; 5]);
    let mut agent = builder(&env, config.clone(), &model, &runner)
        .build()
        .unwrap();
    assert!(agent.system_prompt().contains("at most **8**"));
    let ev = Events::default();
    run(&mut agent, "go", &ev).await.unwrap();
    assert_eq!(runner.caps(), vec![8, 8, 10, 10, 12]);
    let adjustments: Vec<(u32, u32)> = ev
        .all()
        .iter()
        .filter_map(|e| match e {
            Event::ChainLengthAdjusted { from, to, .. } => Some((*from, *to)),
            _ => None,
        })
        .collect();
    assert_eq!(adjustments, vec![(8, 10), (10, 12)]);
    assert!(
        result_text(&agent.log()[4])
            .1
            .ends_with("\n[harness] Max steps per chain is now 10.")
    );
    assert_eq!(agent.stats().max_chain_len, 12);
    assert_eq!(agent.chain_cap(), 12);

    let rec = ModelsStore::in_home(env.home.path())
        .load("mock:m")
        .unwrap();
    assert_eq!(rec.max_chain_len, 12);
    assert_eq!(rec.recent, vec![true]);

    let model2 = MockModel::new(Tier::Tool, vec![]);
    let agent2 = builder(&env, config, &model2, &runner).build().unwrap();
    assert_eq!(agent2.chain_cap(), 12);
    assert!(agent2.system_prompt().contains("at most **12**"));
}

#[tokio::test]
async fn manual_cap_reaches_the_runner_and_the_model() {
    let env = env();
    let model = MockModel::new(Tier::Tool, vec![tool("t1", finish_only())]);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    assert_eq!(agent.set_chain_cap(3), 3);
    assert_eq!(agent.set_chain_cap(99), 12, "clamped to max_steps");
    assert_eq!(agent.set_chain_cap(3), 3);
    let ev = Events::default();
    run(&mut agent, "go", &ev).await.unwrap();
    assert_eq!(runner.caps(), vec![3]);
    assert_eq!(
        ev.count(|e| matches!(e, Event::ChainLengthAdjusted { .. })),
        3
    );
    match &agent.log()[0].content {
        MessageContent::Text { text } => {
            assert!(
                text.ends_with("[harness] Max steps per chain is now 3.\n\ngo"),
                "{text}"
            )
        }
        _ => panic!(),
    }
}

#[tokio::test]
async fn baseline_forces_one_step_and_learns_nothing() {
    let env = env();
    let model = MockModel::new(
        Tier::Text,
        vec![text(&format!("```json\n{}\n```", finish_only()))],
    );
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .baseline(true)
        .build()
        .unwrap();
    assert!(agent.system_prompt().contains("at most **1**"));
    assert!(
        agent
            .system_prompt()
            .contains("send exactly one step per chain")
    );
    assert_eq!(agent.set_chain_cap(5), 1);
    run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(runner.caps(), vec![1]);
    assert_eq!(ModelsStore::in_home(env.home.path()).load("mock:m"), None);
}

#[tokio::test]
async fn old_observations_are_masked_past_the_threshold() {
    let env = env();
    let mut script: Vec<_> = (0..5).map(|i| tool(&format!("t{i}"), reads())).collect();
    script.push(tool("t9", finish_only()));
    let model = MockModel::new(Tier::Tool, script);
    let runner = MockRunner::with(vec![Run::Clean; 6], 4000, false);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    // Threshold (60% of the window) sits ~3.5 results above the system prompt.
    let sys_tokens = (agent.system_prompt().len() / 4) as f64;
    model
        .window
        .store(((sys_tokens + 7_000.0) / 0.6) as u32, Ordering::SeqCst);
    let ev = Events::default();
    run(&mut agent, "go", &ev).await.unwrap();
    let masked: Vec<(u32, u64)> = ev
        .all()
        .iter()
        .filter_map(|e| match e {
            Event::ContextMasked {
                entries,
                tokens_freed,
            } => Some((*entries, *tokens_freed)),
            _ => None,
        })
        .collect();
    assert!(!masked.is_empty());
    assert!(masked[0].1 > 1_500);
    let seen = model.seen.lock().unwrap();
    assert!(
        seen.windows(2).all(|w| w[0].system == w[1].system),
        "the prefix is never touched"
    );
    let last = &seen.last().unwrap().log;
    let (_, first_result, _) = result_text(&last[2]);
    assert!(
        first_result.starts_with("chain c1: 2/2 steps as expected\n[output masked:"),
        "{first_result}"
    );
    let (_, newest, _) = result_text(&last[last.len() - 1]);
    assert!(newest.len() > 8000, "recent results stay whole");
}

#[tokio::test]
async fn context_overflow_masks_and_retries_once() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            tool("t1", reads()),
            tool("t2", reads()),
            Err(ModelError::ContextOverflow("too long".into())),
            tool("t3", finish_only()),
        ],
    );
    let runner = MockRunner::with(vec![Run::Clean; 3], 2000, false);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let ev = Events::default();
    assert_eq!(
        run(&mut agent, "go", &ev).await.unwrap(),
        RunOutcome::Finished {
            summary: "done".into()
        }
    );
    assert_eq!(
        ev.count(|e| matches!(e, Event::ContextMasked { entries: 1, .. })),
        1
    );
    assert_eq!(agent.stats().turns, 3);
}

#[tokio::test]
async fn sessions_persist_and_resume_exactly() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![tool("t1", edit_test_finish()), text("Done. Anything else?")],
    );
    let runner = MockRunner::new(vec![Run::Surprise(2)]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let id = agent.session_id().to_string();
    let ev = Events::default();
    run(&mut agent, "fix it", &ev).await.unwrap();
    let (log, stats, system) = (
        agent.log().to_vec(),
        agent.stats().clone(),
        agent.system_prompt().to_string(),
    );
    drop(agent);

    let path = env
        .ws
        .path()
        .join(format!(".prometheus/sessions/{id}.jsonl"));
    let events = read_events(&path).unwrap();
    assert_eq!(
        events.len(),
        ev.all().len(),
        "every event is in the session log"
    );
    assert_eq!(
        prometheus_core::list_sessions(env.ws.path()),
        vec![id.clone()]
    );

    // The repo changes between sessions; the resumed prefix must not.
    std::fs::write(env.ws.path().join("new_file.rs"), "").unwrap();
    let model2 = MockModel::new(Tier::Tool, vec![tool("t2", finish_only())]);
    let runner2 = MockRunner::new(vec![Run::Clean]);
    let mut resumed = builder(&env, Config::default(), &model2, &runner2)
        .resume(&id)
        .unwrap();
    assert_eq!(resumed.session_id(), id);
    assert_eq!(resumed.log(), &log[..]);
    assert_eq!(resumed.stats(), &stats);
    assert_eq!(resumed.system_prompt(), system);

    let ev2 = Events::default();
    run(&mut resumed, "one more thing", &ev2).await.unwrap();
    assert_eq!(runner2.ids(), vec!["c2"], "chain numbering continues");
    assert_eq!(*runner2.began.lock().unwrap(), vec![id.clone()]);
    assert_eq!(resumed.stats().turns, stats.turns + 1);
    assert_eq!(ev2.count(|e| matches!(e, Event::SessionStarted { .. })), 0);
    assert_eq!(
        ev2.count(
            |e| matches!(e, Event::Notice { message, .. } if message.starts_with("resumed session"))
        ),
        1
    );
    let seen = model2.seen.lock().unwrap();
    assert_eq!(seen[0].system, system);
    assert!(seen[0].log.starts_with(&log));

    // A resumed session resumes again with everything.
    let log2 = resumed.log().to_vec();
    drop(resumed);
    let again = builder(&env, Config::default(), &model2, &runner2)
        .resume(&id)
        .unwrap();
    assert_eq!(again.log(), &log2[..]);
    assert!(
        builder(&env, Config::default(), &model2, &runner2)
            .resume("nope")
            .is_err()
    );
}

struct MockCheckpoints(Mutex<Vec<String>>);

#[async_trait]
impl CheckpointBackend for MockCheckpoints {
    async fn begin_task(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn snapshot(&self, label: &str) -> anyhow::Result<CheckpointId> {
        Ok(CheckpointId(label.into()))
    }
    async fn restore(&self, id: &CheckpointId) -> anyhow::Result<RestoreSummary> {
        self.0.lock().unwrap().push(id.0.clone());
        Ok(RestoreSummary {
            files_restored: 1,
            files_removed: 0,
        })
    }
    async fn end_task(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn undo_restores_the_last_chain_and_tells_the_model() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![tool("t1", edit_test_finish()), tool("t2", finish_only())],
    );
    let runner = MockRunner::new(vec![Run::Clean, Run::Clean]);
    let cps = Arc::new(MockCheckpoints(Mutex::new(Vec::new())));
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .checkpoints(cps.clone())
        .build()
        .unwrap();
    let ev = Events::default();
    run(&mut agent, "fix it", &ev).await.unwrap();

    let undo = agent.undo_last_chain(&ev).await.unwrap().unwrap();
    assert_eq!(undo.chain_id, "c1");
    assert_eq!(undo.restored_to, CheckpointId("c1-s1".into()));
    assert_eq!(*cps.0.lock().unwrap(), vec!["c1-s1"]);
    assert_eq!(
        ev.count(|e| matches!(e, Event::RolledBack { chain_id, .. } if chain_id == "c1")),
        1
    );
    assert_eq!(
        agent.undo_last_chain(&ev).await.unwrap(),
        None,
        "finish-only chains change nothing"
    );

    run(&mut agent, "now do it differently", &ev).await.unwrap();
    let MessageContent::Text { text } = &agent.log()[3].content else {
        panic!()
    };
    assert!(text.starts_with("[harness] The user undid chain c1"));
    assert!(text.ends_with("\n\nnow do it differently"));

    // Without a backend, undo reports which checkpoint to restore.
    let model = MockModel::new(Tier::Tool, vec![tool("t1", edit_test_finish())]);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    run(&mut agent, "fix it", &ev).await.unwrap();
    let err = agent.undo_last_chain(&ev).await.unwrap_err();
    assert!(err.to_string().contains("c1-s1"));
}

struct Ext {
    events: Mutex<Vec<Event>>,
}

#[async_trait]
impl Extension for Ext {
    fn name(&self) -> &str {
        "web"
    }
    fn system_prompt(&self) -> Option<String> {
        Some("Prefer http_get over curl.".into())
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "http_get".into(),
            description: "Fetch a URL".into(),
            args_schema: json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
            side_effect: SideEffect::ReadOnly,
            observe: true,
        }]
    }
    async fn on_event(&self, e: &Event) {
        self.events.lock().unwrap().push(e.clone());
    }
}

#[tokio::test]
async fn extensions_shape_the_prompt_and_schema_and_see_events() {
    let env = env();
    let model = MockModel::new(Tier::Tool, vec![tool("t1", finish_only())]);
    let runner = MockRunner::with(vec![Run::Clean], 10, true);
    let ext = Arc::new(Ext {
        events: Mutex::new(Vec::new()),
    });
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .extension(ext.clone())
        .build()
        .unwrap();
    assert!(
        agent
            .system_prompt()
            .contains("## From extension `web`\n\nPrefer http_get over curl.")
    );
    assert!(agent.system_prompt().contains("| `http_get` | `url` |"));
    let ev = Events::default();
    run(&mut agent, "go", &ev).await.unwrap();
    let schema = model.seen.lock().unwrap()[0].schema.clone();
    assert!(
        schema["properties"]["steps"]["items"]["properties"]["do"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("http_get"))
    );
    assert_eq!(
        ev.count(|e| matches!(e, Event::ChainFinished { .. })),
        1,
        "the runner's own ChainFinished isn't repeated"
    );
    for _ in 0..100 {
        if ext.events.lock().unwrap().len() == ev.all().len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*ext.events.lock().unwrap(), ev.all());
}

#[test]
fn run_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    #[allow(dead_code)]
    fn check(agent: &mut Agent, ev: &Events, cancel: &Cancel) {
        let fut = agent.run("x", ev, &AutoApprove, cancel);
        assert_send(&fut);
    }
    let _ = Path::new(".");
}

/// Seen live: a finish step sent without an `id` cost a model call on a
/// rejection. Missing ids are filled in (`s<n>`, skipping ids in use).
#[tokio::test]
async fn steps_without_ids_get_ids_instead_of_a_rejection() {
    let env = env();
    let chain = json!({"steps": [
        {"id": "s2", "do": "shell", "cmd": "pytest -q", "expect": {"exit": 0}},
        {"do": "finish", "summary": "done"}
    ]});
    let model = MockModel::new(Tier::Tool, vec![tool("t1", chain)]);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    assert_eq!(model.calls(), 1);
    let ran = runner.chains.lock().unwrap().clone();
    let ids: Vec<&str> = ran[0].steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["s2", "s3"]);
}

/// Seen live in baseline runs: the model sends 2-3 steps at cap 1, the chain
/// is rejected, and the model re-sends a whole file. A chain over the cap
/// runs its first `cap` steps instead, and the model hears which were left.
#[tokio::test]
async fn over_cap_chain_runs_its_first_steps_instead_of_being_rejected() {
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![tool("t1", edit_test_finish()), tool("t2", finish_only())],
    );
    let runner = MockRunner::new(vec![Run::Clean, Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .baseline(true)
        .build()
        .unwrap();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    let ran = runner.chains.lock().unwrap().clone();
    let ids: Vec<&str> = ran[0].steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["s1"]);
    let (call_id, txt, _) = result_text(&agent.log()[2]);
    assert_eq!(call_id.as_deref(), Some("t1"));
    assert!(
        txt.contains("not run: s2, s3 (over the limit of 1 step per chain)"),
        "{txt}"
    );
    assert_eq!(model.calls(), 2);
}

/// An atomic chain only makes sense whole, so it is still rejected.
#[tokio::test]
async fn over_cap_atomic_chain_is_not_cut_short() {
    let env = env();
    let mut atomic = edit_test_finish();
    atomic["atomic"] = json!(true);
    let model = MockModel::new(Tier::Tool, vec![tool("t1", atomic), tool("t2", finish_only())]);
    let runner = MockRunner::new(vec![Run::Reject, Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .baseline(true)
        .build()
        .unwrap();
    run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(runner.chains.lock().unwrap()[0].steps.len(), 3);
}

/// Seen live: a whole-file `write` sent without `expect` (its content was
/// checked by a following read step) was rejected, and the model re-sent the
/// file. `write` and `edit` steps without one get the standard predicate.
#[tokio::test]
async fn write_and_edit_without_expect_get_the_standard_predicate() {
    let env = env();
    let chain = json!({"steps": [
        {"id": "s1", "do": "write", "path": "index.html", "content": "<html>"},
        {"id": "s2", "do": "edit", "path": "a.py", "find": "x", "replace": "y", "expect": null},
        {"id": "s3", "do": "edit", "path": "a.py", "find": "y", "replace": "z", "expect": {"applied": 2}},
        {"id": "s4", "do": "shell", "cmd": "make"},
        {"id": "s5", "do": "finish", "summary": "done"}
    ]});
    let model = MockModel::new(Tier::Tool, vec![tool("t1", chain)]);
    let runner = MockRunner::new(vec![Run::Clean]);
    let mut agent = builder(&env, Config::default(), &model, &runner)
        .build()
        .unwrap();
    run(&mut agent, "go", &Events::default()).await.unwrap();
    let ran = runner.chains.lock().unwrap().clone();
    let expects: Vec<Option<Value>> = ran[0]
        .steps
        .iter()
        .map(|s| s.expect.as_ref().map(|e| serde_json::to_value(e).unwrap()))
        .collect();
    assert_eq!(
        expects,
        vec![
            Some(json!({"file_exists": true})),
            Some(json!({"applied": 1})),
            Some(json!({"applied": 2})),
            None,
            None
        ]
    );
}

/// The first model call does not wait for checkpoint setup (`begin_task`,
/// a shadow repo and a full `git add` on a fresh workspace); the setup only
/// has to be done before the first chain runs.
#[tokio::test]
async fn first_model_call_overlaps_checkpoint_setup() {
    struct SlowBegin {
        inner: Arc<MockRunner>,
        done: Mutex<Option<Instant>>,
    }
    #[async_trait]
    impl ChainRunner for SlowBegin {
        async fn begin_task(&self, id: &str) -> anyhow::Result<()> {
            tokio::time::sleep(Duration::from_millis(300)).await;
            *self.done.lock().unwrap() = Some(Instant::now());
            self.inner.begin_task(id).await
        }
        async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport {
            assert!(self.done.lock().unwrap().is_some(), "chain ran before begin_task finished");
            self.inner.run(chain, cx).await
        }
        async fn end_task(&self) -> anyhow::Result<()> {
            self.inner.end_task().await
        }
    }
    let env = env();
    let model = MockModel::new(Tier::Tool, vec![tool("t1", finish_only())]);
    let runner = Arc::new(SlowBegin {
        inner: MockRunner::new(vec![Run::Clean]),
        done: Mutex::new(None),
    });
    let mut agent = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .build()
        .unwrap();
    let t0 = Instant::now();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    assert_eq!(model.calls(), 1);
    assert_eq!(runner.inner.began.lock().unwrap().len(), 1);
    // The model was asked while setup was still running.
    let begun = runner.done.lock().unwrap().unwrap();
    assert!(begun - t0 >= Duration::from_millis(250));
    assert!(model.first_call.lock().unwrap().unwrap() < begun, "model waited for begin_task");
    agent.end_session().await.unwrap();
}


/// Model calls made inside a step (parallel generation) are recorded on the
/// shared meter and count as model calls, tokens and turn events.
#[tokio::test]
async fn side_calls_on_the_usage_meter_count_in_stats() {
    struct Metered {
        inner: Arc<MockRunner>,
        meter: Arc<prometheus_core::UsageMeter>,
    }
    #[async_trait]
    impl ChainRunner for Metered {
        async fn begin_task(&self, id: &str) -> anyhow::Result<()> {
            self.inner.begin_task(id).await
        }
        async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport {
            for part in ["css", "logic"] {
                self.meter.record(
                    Usage { input_tokens: 7, output_tokens: 500, ..Usage::default() },
                    1200,
                    format!("generate index.html ({part})"),
                );
            }
            self.inner.run(chain, cx).await
        }
        async fn end_task(&self) -> anyhow::Result<()> {
            self.inner.end_task().await
        }
    }
    let env = env();
    let meter = Arc::new(prometheus_core::UsageMeter::new());
    let model = MockModel::new(Tier::Tool, vec![tool("t1", finish_only())]);
    let runner = Arc::new(Metered { inner: MockRunner::new(vec![Run::Clean]), meter: meter.clone() });
    let mut agent = Agent::builder(Config::default(), model.clone(), runner)
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .usage_meter(meter.clone())
        .build()
        .unwrap();
    let ev = Events::default();
    run(&mut agent, "go", &ev).await.unwrap();
    let s = agent.stats();
    assert_eq!(s.turns, 3, "1 agent turn + 2 side calls");
    assert_eq!(s.output_tokens, 10 + 1000);
    assert_eq!(s.input_tokens, 100 + 14);
    let finished: Vec<u32> = ev
        .all()
        .iter()
        .filter_map(|e| match e {
            Event::TurnFinished { turn, .. } => Some(*turn),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec![1, 2, 3]);
    assert!(meter.drain().is_empty());
}

// --- streamed chains ---------------------------------------------------------

/// Records what arrives through `run_streamed`, then runs the whole chain
/// through the scripted runner.
struct FeedRecorder {
    inner: Arc<MockRunner>,
    begin_delay: Duration,
    begun: Mutex<Option<Instant>>,
    /// (chain id, step, when it arrived)
    fed: Mutex<Vec<(String, Step, Instant)>>,
    /// The end of each feed: the whole chain, or the error.
    done: Mutex<Vec<Result<Chain, String>>>,
}

impl FeedRecorder {
    fn new(inner: Arc<MockRunner>, begin_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner,
            begin_delay,
            begun: Mutex::new(None),
            fed: Mutex::new(Vec::new()),
            done: Mutex::new(Vec::new()),
        })
    }
    fn fed_ids(&self) -> Vec<String> {
        self.fed
            .lock()
            .unwrap()
            .iter()
            .map(|(c, s, _)| format!("{c}-{}", s.id))
            .collect()
    }
}

#[async_trait]
impl ChainRunner for FeedRecorder {
    async fn begin_task(&self, id: &str) -> anyhow::Result<()> {
        tokio::time::sleep(self.begin_delay).await;
        *self.begun.lock().unwrap() = Some(Instant::now());
        self.inner.begin_task(id).await
    }
    async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport {
        self.inner.run(chain, cx).await
    }
    async fn end_task(&self) -> anyhow::Result<()> {
        self.inner.end_task().await
    }
    async fn run_streamed(
        &self,
        feed: &mut dyn StepFeed,
        cx: RunContext<'_>,
    ) -> StreamedRun {
        loop {
            match feed.next().await {
                FeedItem::Step(step) => {
                    assert!(
                        self.begun.lock().unwrap().is_some(),
                        "a step was fed before begin_task finished"
                    );
                    self.fed
                        .lock()
                        .unwrap()
                        .push((cx.chain_id.to_string(), step, Instant::now()));
                }
                FeedItem::Done(Ok(chain)) => {
                    self.done.lock().unwrap().push(Ok(chain.clone()));
                    return StreamedRun::Chain(self.inner.run(chain, cx).await);
                }
                FeedItem::Done(Err(e)) => {
                    self.done.lock().unwrap().push(Err(e));
                    return StreamedRun::NoChain { report: None };
                }
            }
        }
    }
}

/// `value` as streamed JSON: everything up to the end of step `after`
/// (1-based), then a wait for `cond`, then the rest in small pieces.
fn stream_of(value: &Value, after: usize, what: &'static str, cond: Arc<dyn Fn() -> bool + Send + Sync>) -> Vec<Chunk> {
    let text = serde_json::to_string(value).unwrap();
    let mut cut = 0;
    for _ in 0..after {
        cut = text[cut..].find("},{").map(|i| cut + i + 1).unwrap_or(text.len());
    }
    let mut out = pieces(&text[..cut], 7);
    out.push(Chunk::Until(what, cond));
    out.extend(pieces(&text[cut..], 5));
    out
}

fn pieces(text: &str, n: usize) -> Vec<Chunk> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(n).map(|c| Chunk::Json(c.iter().collect())).collect()
}

fn fed_step(runner: &Arc<FeedRecorder>, id: &'static str) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let r = runner.clone();
    Arc::new(move || r.fed.lock().unwrap().iter().any(|(_, s, _)| s.id == id))
}

fn shells_then_finish() -> Value {
    json!({"note": "streamed", "steps": [
        {"id": "s1", "do": "shell", "cmd": "make", "expect": {"exit": 0}},
        {"do": "write", "path": "a.txt", "content": "{\"}\": \"]\"}"},
        {"id": "s3", "do": "shell", "cmd": "make test", "expect": {"exit": 0}},
        {"do": "finish", "summary": "done"}
    ]})
}

#[tokio::test]
async fn streamed_steps_reach_the_runner_before_the_model_returns() {
    let env = env();
    let chain = shells_then_finish();
    let runner = FeedRecorder::new(MockRunner::new(vec![Run::Clean]), Duration::ZERO);
    let model = MockModel::streaming(
        vec![tool("t1", chain.clone())],
        vec![stream_of(&chain, 1, "s1 to reach the runner", fed_step(&runner, "s1"))],
    );
    let mut agent = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "go", &ev).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });

    // Every step was fed, the first while the model was still writing.
    assert_eq!(runner.fed_ids(), vec!["c1-s1", "c1-s2", "c1-s3", "c1-s4"]);
    let first = runner.fed.lock().unwrap()[0].2;
    assert!(first < model.returned.lock().unwrap()[0], "s1 arrived only after the model returned");
    // Streamed steps are normalized exactly like the whole chain.
    let done = runner.done.lock().unwrap().clone();
    let whole = done[0].clone().unwrap();
    let fed: Vec<Step> = runner.fed.lock().unwrap().iter().map(|(_, s, _)| s.clone()).collect();
    assert_eq!(fed, whole.steps);
    assert_eq!(whole.steps[1].id, "s2");
    assert_eq!(serde_json::to_value(&whole.steps[1].expect).unwrap(), json!({"file_exists": true}));

    // The log is as without streaming.
    let log = agent.log();
    assert_eq!(log.len(), 3);
    let MessageContent::ChainCall { call_id, input } = &log[1].content else { panic!() };
    assert_eq!(call_id.as_deref(), Some("t1"));
    assert_eq!(input["steps"][1]["id"], "s2");
    let (_, txt, is_error) = result_text(&log[2]);
    assert_eq!(txt, "chain c1: 4/4 steps as expected");
    assert!(!is_error);

    // Events: each step as it arrived, then the whole chain.
    let all = ev.all();
    let parsed: Vec<String> = all
        .iter()
        .filter_map(|e| match e {
            Event::ChainStepParsed { chain_id, step } => Some(format!("{chain_id}-{}", step.id)),
            Event::ChainParsed { chain_id, chain } => Some(format!("{chain_id}:{}", chain.steps.len())),
            _ => None,
        })
        .collect();
    assert_eq!(parsed, vec!["c1-s1", "c1-s2", "c1-s3", "c1-s4", "c1:4"]);

    // The session log keeps them, and resumes.
    let path = agent.session_path();
    agent.end_session().await.unwrap();
    let kinds: Vec<String> = read_events(&path)
        .unwrap()
        .iter()
        .map(|e| serde_json::to_value(e).unwrap()["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds.iter().filter(|k| *k == "chain_step_parsed").count(), 4);
    let resumed = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .resume(agent.session_id())
        .unwrap();
    assert_eq!(resumed.log(), agent.log());
}

/// The over-cap cut applies to streamed chains: only the first `cap` steps
/// are fed, and the model hears which were left.
#[tokio::test]
async fn streamed_over_cap_chain_feeds_only_the_first_steps() {
    let env = env();
    let chain = shells_then_finish();
    let runner = FeedRecorder::new(MockRunner::new(vec![Run::Clean, Run::Clean]), Duration::ZERO);
    let text = serde_json::to_string(&chain).unwrap();
    let model = MockModel::streaming(
        vec![tool("t1", chain.clone()), tool("t2", finish_only())],
        vec![pieces(&text, 3)],
    );
    let mut agent = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .baseline(true)
        .build()
        .unwrap();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    assert_eq!(runner.fed_ids(), vec!["c1-s1"]);
    let done = runner.done.lock().unwrap().clone();
    assert_eq!(done[0].as_ref().unwrap().steps.len(), 1);
    let (_, txt, _) = result_text(&agent.log()[2]);
    assert!(
        txt.contains("not run: s2, s3, s4 (over the limit of 1 step per chain)"),
        "{txt}"
    );
}

/// Checkpoint setup still overlaps the first model call, and is finished
/// before the first streamed step reaches the runner (asserted there).
#[tokio::test]
async fn streamed_steps_wait_for_begin_task() {
    let env = env();
    let chain = shells_then_finish();
    let runner = FeedRecorder::new(MockRunner::new(vec![Run::Clean]), Duration::from_millis(300));
    let text = serde_json::to_string(&chain).unwrap();
    let model = MockModel::streaming(vec![tool("t1", chain.clone())], vec![pieces(&text, 50)]);
    let mut agent = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .build()
        .unwrap();
    let out = run(&mut agent, "go", &Events::default()).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    let begun = runner.begun.lock().unwrap().unwrap();
    assert!(model.first_call.lock().unwrap().unwrap() < begun, "model waited for begin_task");
    assert!(runner.fed.lock().unwrap()[0].2 >= begun);
    assert_eq!(runner.fed_ids().len(), 4);
}

/// A retryable model error after steps were fed ends that feed without a
/// chain (the runner undoes what it ran) and the call is retried as today.
#[tokio::test]
async fn model_error_mid_stream_ends_the_feed_and_retries() {
    let env = env();
    let chain = shells_then_finish();
    let runner = FeedRecorder::new(MockRunner::new(vec![Run::Clean]), Duration::ZERO);
    let text = serde_json::to_string(&chain).unwrap();
    let mut first = stream_of(&chain, 1, "s1 to reach the runner", fed_step(&runner, "s1"));
    first.truncate(first.len() - 3);
    let model = MockModel::streaming(
        vec![
            Err(ModelError::Overloaded("busy".into())),
            tool("t2", chain.clone()),
        ],
        vec![first, pieces(&text, 9)],
    );
    let mut agent = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .retry(RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        })
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "go", &ev).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    let done = runner.done.lock().unwrap().clone();
    assert!(matches!(&done[0], Err(e) if e.contains("busy")), "{done:?}");
    assert!(done[1].is_ok());
    let ids = runner.fed_ids();
    assert!(ids[0].starts_with("c1-") && ids.last().unwrap().starts_with("c2-"), "{ids:?}");
    let rejected: Vec<String> = ev
        .all()
        .iter()
        .filter_map(|e| match e {
            Event::ChainRejected { chain_id, .. } => Some(chain_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(rejected, vec!["c1"]);
    assert_eq!(agent.stats().chains, 1);
    assert_eq!(model.calls(), 2);
    // The log holds only the successful call.
    assert_eq!(agent.log().len(), 3);
}

/// Tool input that turns out not to be a chain after a step streamed: the
/// feed ends without a chain, and the repair request goes out as today,
/// under the streamed chain's id.
#[tokio::test]
async fn invalid_streamed_input_takes_the_repair_path() {
    let env = env();
    let bad = json!({"steps": [
        {"id": "s1", "do": "shell", "cmd": "make", "expect": {"exit": 0}},
        {"id": "s2", "cmd": "no verb"}
    ]});
    let runner = FeedRecorder::new(MockRunner::new(vec![Run::Clean]), Duration::ZERO);
    let model = MockModel::streaming(
        vec![tool("t1", bad.clone()), tool("t2", finish_only())],
        vec![pieces(&serde_json::to_string(&bad).unwrap(), 4)],
    );
    let mut agent = Agent::builder(Config::default(), model.clone(), runner.clone())
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .build()
        .unwrap();
    let ev = Events::default();
    let out = run(&mut agent, "go", &ev).await.unwrap();
    assert_eq!(out, RunOutcome::Finished { summary: "done".into() });
    assert_eq!(runner.fed_ids(), vec!["c1-s1"]);
    assert!(runner.done.lock().unwrap()[0].is_err());
    let rejected: Vec<String> = ev
        .all()
        .iter()
        .filter_map(|e| match e {
            Event::ChainRejected { chain_id, .. } => Some(chain_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(rejected, vec!["c1"]);
    let (call_id, txt, is_error) = result_text(&agent.log()[2]);
    assert_eq!(call_id.as_deref(), Some("t1"));
    assert!(txt.contains("could not be used as a chain") && is_error, "{txt}");
    assert_eq!(runner.inner.ids(), vec!["c2"]);
}

#[test]
fn instruction_files_are_in_the_prompt_unless_turned_off() {
    let env = env();
    std::fs::write(env.home.path().join("AGENTS.md"), "User: answer tersely.").unwrap();
    std::fs::write(env.ws.path().join("CLAUDE.md"), "Project: test with `pytest -q`.").unwrap();
    let model = MockModel::new(Tier::Tool, vec![]);
    let runner = MockRunner::new(vec![]);
    let agent = builder(&env, Config::default(), &model, &runner).build().unwrap();
    let p = agent.system_prompt();
    let (u, pr) = (p.find("User: answer tersely.").expect("user file"), p.find("Project: test with").expect("project file"));
    assert!(u < pr, "user-level first");
    assert!(p.contains("### `CLAUDE.md` (this project)"), "{p}");

    let off = builder(&env, Config::default(), &model, &runner)
        .options(prometheus_core::AgentOptions { project_instructions: false, ..Default::default() })
        .build()
        .unwrap();
    assert!(!off.system_prompt().contains("## Instruction files"));
    assert!(!off.system_prompt().contains("answer tersely"));
}

/// Images a step produced (a screenshot) go out with the chain result, and
/// once more than a handful are in the log the old ones are dropped, leaving
/// a note with the saved path, even far below the context threshold.
#[tokio::test]
async fn step_images_reach_the_model_and_old_ones_are_dropped() {
    struct Shooting {
        inner: Arc<MockRunner>,
        shots: AtomicU32,
    }
    #[async_trait]
    impl ChainRunner for Shooting {
        async fn begin_task(&self, id: &str) -> anyhow::Result<()> {
            self.inner.begin_task(id).await
        }
        async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport {
            let n = self.shots.fetch_add(1, Ordering::SeqCst);
            let mut r = self.inner.run(chain, cx).await;
            let img = Image {
                media_type: "image/jpeg".into(),
                data: format!("shot{n}"),
                width: 1280,
                height: 800,
                path: Some(format!(".prometheus/screenshots/shot-{n}.png")),
            };
            r.steps[0].output = Some(StepOutput {
                shown: "screenshot".into(),
                total_lines: 1,
                truncated: false,
                log_path: None,
                exit_code: Some(0),
                images: vec![img; 3],
            });
            r
        }
        async fn end_task(&self) -> anyhow::Result<()> {
            self.inner.end_task().await
        }
    }
    let env = env();
    let model = MockModel::new(
        Tier::Tool,
        vec![
            tool("t1", reads()),
            tool("t2", reads()),
            tool("t3", reads()),
            tool("t4", reads()),
            tool("t5", finish_only()),
        ],
    );
    let runner = Arc::new(Shooting {
        inner: MockRunner::new(vec![Run::Clean, Run::Clean, Run::Clean, Run::Clean, Run::Clean]),
        shots: AtomicU32::new(0),
    });
    let mut agent = Agent::builder(Config::default(), model.clone(), runner)
        .workspace(env.ws.path())
        .home(Some(env.home.path().to_path_buf()))
        .build()
        .unwrap();
    let ev = Events::default();
    run(&mut agent, "build the page", &ev).await.unwrap();

    let images_in = |log: &[Message]| -> Vec<usize> {
        log.iter()
            .filter_map(|m| match &m.content {
                MessageContent::ChainResult { images, .. } => Some(images.len()),
                _ => None,
            })
            .collect()
    };
    let seen = model.seen.lock().unwrap();
    // The second call sees the first chain's images.
    assert_eq!(images_in(&seen[1].log), vec![3]);
    let MessageContent::ChainResult { images, .. } = &seen[1].log[2].content else { panic!() };
    assert_eq!(images[0].data, "shot0");
    assert_eq!(images_in(&seen[3].log), vec![3, 3, 3], "9 live images, but all in the 3 results that are kept");
    // Fifth call: 12 images were live, so all but the last 3 results lost theirs.
    assert_eq!(images_in(&seen[4].log), vec![0, 3, 3, 3]);
    let MessageContent::ChainResult { text, .. } = &seen[4].log[2].content else { panic!() };
    assert!(
        text.ends_with("[3 images not shown (older images are dropped to save context); saved at .prometheus/screenshots/shot-0.png]"),
        "{text}"
    );
    assert!(ev.all().iter().any(|e| matches!(e, Event::ContextMasked { entries: 1, .. })));
}
