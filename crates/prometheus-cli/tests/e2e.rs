//! End to end through the real executor, git checkpoints, expectation
//! checker and agent loop, with a scripted model standing in for an LLM.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use prometheus_checkpoint::GitCheckpoints;
use prometheus_core::{AgentBuilder, GenerateTool, RunOutcome, SessionRecord, UsageMeter};
use prometheus_exec::Executor;
use prometheus_expect::BuiltinChecker;
use prometheus_protocol::config::PermissionMode;
use prometheus_protocol::{
    AutoApprove, Cancel, Config, Event, Extension, MessageContent, ModelAdapter, ModelError, ModelOutput, ModelRequest,
    ModelResponse, StreamSink, Tier, Usage,
};
use serde_json::{Value, json};

struct Scripted {
    replies: Mutex<Vec<Value>>,
    /// Chain results the harness sent back, in order.
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelAdapter for Scripted {
    fn id(&self) -> String {
        "scripted:e2e".into()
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
    async fn complete(&self, req: ModelRequest<'_>, _: &dyn StreamSink) -> Result<ModelResponse, ModelError> {
        if let Some(m) = req.log.last()
            && let MessageContent::ChainResult { text, .. } = &m.content
        {
            self.seen.lock().unwrap().push(text.clone());
        }
        let mut r = self.replies.lock().unwrap();
        assert!(!r.is_empty(), "model called more often than scripted");
        let input = r.remove(0);
        Ok(ModelResponse {
            output: ModelOutput::ToolCall { call_id: format!("call{}", 3 - r.len()), input },
            usage: Usage { input_tokens: 1000, output_tokens: 100, ..Usage::default() },
            stop_reason: Some("tool_use".into()),
        })
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(dir).output().expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn chain_surprise_rollback_and_finish() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    let home = tempfile::tempdir().unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["config", "user.email", "t@example.com"]);
    git(&ws, &["config", "user.name", "t"]);
    std::fs::write(ws.join("greet.txt"), "hello world\n").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-qm", "init"]);
    let head_before = git(&ws, &["rev-parse", "HEAD"]);

    let model = Arc::new(Scripted {
        replies: Mutex::new(vec![
            // Turn 1: clean 3-step chain ending at an observe step.
            json!({"note": "rename world", "steps": [
                {"id": "s1", "do": "edit", "path": "greet.txt", "find": "world", "replace": "prometheus", "expect": {"applied": 1}},
                {"id": "s2", "do": "shell", "cmd": "grep -c prometheus greet.txt", "expect": {"exit": 0, "contains": "1"}},
                {"id": "s3", "do": "read", "path": "greet.txt"}
            ]}),
            // Turn 2: an edit, then a wrong prediction: surprise at s2, s1 kept.
            json!({"note": "fire", "steps": [
                {"id": "s1", "do": "edit", "path": "greet.txt", "find": "prometheus", "replace": "fire", "expect": {"applied": 1}},
                {"id": "s2", "do": "shell", "cmd": "grep -c water greet.txt", "expect": {"exit": 0}},
                {"id": "s3", "do": "write", "path": "never.txt", "content": "x", "expect": {"file_exists": true}}
            ]}),
            // Turn 3: finish; final checks run.
            json!({"steps": [{"id": "s1", "do": "finish", "summary": "greeting now says fire"}]}),
        ]),
        seen: Mutex::new(Vec::new()),
    });

    let mut config = Config::default();
    config.safety.mode = PermissionMode::Autonomous;
    config.final_checks = vec!["grep -q fire greet.txt".into()];
    let checkpoints = Arc::new(GitCheckpoints::new(&ws));
    let executor = Arc::new(
        Executor::new(&ws, config.clone(), Arc::new(BuiltinChecker::new()), checkpoints.clone(), vec![]).unwrap(),
    );
    let mut agent = AgentBuilder::new(config, model.clone(), executor)
        .workspace(&ws)
        .checkpoints(checkpoints)
        .home(Some(home.path().to_path_buf()))
        .parser(prometheus_models::parse::extract_chain_json)
        .build()
        .unwrap();

    let events = Arc::new(Mutex::new(Vec::<Event>::new()));
    let sink = {
        let events = events.clone();
        move |e: Event| events.lock().unwrap().push(e)
    };
    let outcome = agent.run("change the greeting", &sink, &AutoApprove, &Cancel::new()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Finished { .. }), "{outcome:?}");

    // Workspace: s1 of chain 2 kept, s3 never ran.
    assert_eq!(std::fs::read_to_string(ws.join("greet.txt")).unwrap(), "hello fire\n");
    assert!(!ws.join("never.txt").exists());

    // What the model saw.
    let seen = model.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].contains("3/3"), "clean line: {}", seen[0]);
    assert!(seen[0].contains("hello prometheus"), "buffered read: {}", seen[0]);
    assert!(seen[1].contains("SURPRISE") && seen[1].contains("s2"), "surprise report: {}", seen[1]);

    // Stats: 3 model calls. Chain 1's edit + observed read saves one call;
    // the greps only re-check the file the chain just edited, so a one-step
    // loop would not have run them and they save nothing.
    let s = agent.stats().clone();
    assert_eq!(s.turns, 3);
    assert_eq!(s.turns_saved, 1, "{s:?}");
    assert_eq!(s.surprise_chains, 1);

    // A note was learned from the surprise.
    let notes = std::fs::read_to_string(ws.join(".prometheus/notes.md")).unwrap();
    assert!(notes.contains("grep -c water"), "{notes}");

    // Events tell the full story for the UI.
    {
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|e| matches!(e, Event::Surprise { step_id, .. } if step_id == "s2")));
        assert!(ev.iter().any(|e| matches!(e, Event::Checkpointed { .. })));
        assert!(ev.iter().any(|e| matches!(e, Event::TaskFinished { .. })));
    }

    // The user's git state is untouched and the hidden refs are gone.
    agent.end_session().await.unwrap();
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), head_before);
    assert!(git(&ws, &["for-each-ref", "refs/prometheus"]).trim().is_empty());
}

/// Multi-edit through the whole loop: a pair that misses changes nothing
/// and is reported; a large rewrite is called out to the model; a
/// multi-edit with no `expect` gets the standard one and applies.
#[tokio::test(flavor = "multi_thread")]
async fn multi_edit_and_large_rewrite_report() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    let home = tempfile::tempdir().unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["config", "user.email", "t@example.com"]);
    git(&ws, &["config", "user.name", "t"]);
    let page: String = (0..600).map(|i| format!("<p>item {i}</p>\n")).collect();
    std::fs::write(ws.join("index.html"), format!("<h1>Shop</h1>\n{page}")).unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-qm", "init"]);

    let model = Arc::new(Scripted {
        replies: Mutex::new(vec![
            json!({"steps": [
                {"id": "s1", "do": "edit", "path": "index.html", "edits": [
                    {"find": "<h1>Shop</h1>", "replace": "<h1>Store</h1>"},
                    {"find": "<p>item 9999</p>", "replace": ""}]},
                {"id": "s2", "do": "finish", "summary": "never"}
            ]}),
            json!({"steps": [
                {"id": "s1", "do": "write", "path": "index.html",
                 "content": format!("<h1>Store</h1>\n{page}")},
                {"id": "s2", "do": "edit", "path": "index.html", "edits": [
                    {"find": "<p>item 1</p>", "replace": "<p>first</p>"},
                    {"find": "</p>", "replace": "</p> ", "all": true}]},
                {"id": "s3", "do": "shell", "cmd": "grep -c first index.html", "expect": {"exit": 0, "contains": "1"}}
            ]}),
            json!({"steps": [{"id": "s1", "do": "finish", "summary": "renamed"}]}),
        ]),
        seen: Mutex::new(Vec::new()),
    });
    let mut config = Config::default();
    config.safety.mode = PermissionMode::Autonomous;
    let checkpoints = Arc::new(GitCheckpoints::new(&ws));
    let executor = Arc::new(
        Executor::new(&ws, config.clone(), Arc::new(BuiltinChecker::new()), checkpoints.clone(), vec![]).unwrap(),
    );
    let mut agent = AgentBuilder::new(config, model.clone(), executor)
        .workspace(&ws)
        .checkpoints(checkpoints)
        .home(Some(home.path().to_path_buf()))
        .parser(prometheus_models::parse::extract_chain_json)
        .build()
        .unwrap();
    let outcome = agent.run("rename the shop", &|_: Event| {}, &AutoApprove, &Cancel::new()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Finished { .. }), "{outcome:?}");

    let seen = model.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].contains("SURPRISE in chain") && seen[0].contains("(edit: index.html)"), "{}", seen[0]);
    assert!(seen[0].contains("expected: applied 2"), "{}", seen[0]);
    assert!(seen[0].contains("pair 2 of 2 (\"<p>item 9999</p>\") matched 0 times"), "{}", seen[0]);
    assert!(seen[1].contains("3/3 steps as expected"), "{}", seen[1]);
    assert!(seen[1].contains("note: s1 write rewrote index.html in full"), "{}", seen[1]);
    assert!(seen[1].contains("% of it was unchanged"), "{}", seen[1]);

    let text = std::fs::read_to_string(ws.join("index.html")).unwrap();
    assert!(text.starts_with("<h1>Store</h1>\n<p>item 0</p> \n<p>first</p> \n"), "{}", &text[..80]);
    agent.end_session().await.unwrap();
}

/// The comparison-run setup: the workspace is a plain folder inside an
/// enclosing git repository, sessions are persisted, and a surprise restores
/// the workspace. The restore must leave the open session log alone, so every
/// event after the header still reaches it.
#[tokio::test(flavor = "multi_thread")]
async fn session_log_survives_a_restore_in_a_repo_subdirectory() {
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().to_path_buf();
    let home = tempfile::tempdir().unwrap();
    git(&top, &["init", "-q", "-b", "main"]);
    git(&top, &["config", "user.email", "t@example.com"]);
    git(&top, &["config", "user.name", "t"]);
    std::fs::write(top.join("README.md"), "top\n").unwrap();
    git(&top, &["add", "."]);
    git(&top, &["commit", "-qm", "init"]);
    let ws = top.join("loop-compare").join("run-ahead");
    std::fs::create_dir_all(&ws).unwrap();

    let model = Arc::new(Scripted {
        replies: Mutex::new(vec![
            json!({"steps": [
                {"id": "s1", "do": "write", "path": "a.txt", "content": "one\n", "expect": {"file_exists": true}}
            ]}),
            // s1 writes, s2 is a wrong prediction: restore to before s2.
            json!({"steps": [
                {"id": "s1", "do": "write", "path": "index.html", "content": "<html>\n", "expect": {"file_exists": true}},
                {"id": "s2", "do": "shell", "cmd": "touch b.txt && grep -c restartBtn index.html", "expect": {"exit": 0}}
            ]}),
            json!({"steps": [{"id": "s1", "do": "finish", "summary": "done"}]}),
        ]),
        seen: Mutex::new(Vec::new()),
    });
    let mut config = Config::default();
    config.safety.mode = PermissionMode::Autonomous;
    let checkpoints = Arc::new(GitCheckpoints::new(&ws));
    let executor = Arc::new(
        Executor::new(&ws, config.clone(), Arc::new(BuiltinChecker::new()), checkpoints.clone(), vec![]).unwrap(),
    );
    let mut agent = AgentBuilder::new(config, model.clone(), executor)
        .workspace(&ws)
        .checkpoints(checkpoints)
        .home(Some(home.path().to_path_buf()))
        .persist(true)
        .parser(prometheus_models::parse::extract_chain_json)
        .build()
        .unwrap();
    let sink = |_: Event| {};
    let outcome = agent.run("make a page", &sink, &AutoApprove, &Cancel::new()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Finished { .. }), "{outcome:?}");
    assert!(model.seen.lock().unwrap()[1].contains("SURPRISE"));
    let path = agent.session_path();
    agent.end_session().await.unwrap();
    drop(agent);

    let log = std::fs::read_to_string(&path).unwrap();
    let kinds: Vec<String> = log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get("event").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for want in ["session_started", "user_message", "rolled_back", "stats_updated", "task_finished"] {
        assert!(kinds.iter().any(|k| k == want), "missing {want} in {kinds:?}");
    }
    assert!(ws.join("index.html").exists(), "s1 is kept; only s2 was rolled back");
    assert!(!ws.join("b.txt").exists(), "s2 was rolled back");
}

/// Streams one `run_chain` input: everything up to the end of the first
/// step, then waits until that step's file exists on disk, then the rest.
struct StreamsAfterFirstStep {
    input: Value,
    /// The file the first step writes.
    marker: std::path::PathBuf,
    calls: Mutex<u32>,
}

#[async_trait]
impl ModelAdapter for StreamsAfterFirstStep {
    fn id(&self) -> String {
        "scripted:stream".into()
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
    async fn complete(&self, _: ModelRequest<'_>, sink: &dyn StreamSink) -> Result<ModelResponse, ModelError> {
        *self.calls.lock().unwrap() += 1;
        let text = serde_json::to_string(&self.input).unwrap();
        let cut = text.find("},{").unwrap() + 1;
        for piece in text.as_bytes()[..cut].chunks(16) {
            sink.tool_input_delta(std::str::from_utf8(piece).unwrap());
        }
        // Real overlap: the first step has run while the model is still
        // "writing" the rest of the chain.
        let t0 = std::time::Instant::now();
        while !self.marker.exists() {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(30),
                "s1 did not run while the model was still writing the chain"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        for piece in text.as_bytes()[cut..].chunks(16) {
            sink.tool_input_delta(std::str::from_utf8(piece).unwrap());
        }
        Ok(ModelResponse {
            output: ModelOutput::ToolCall { call_id: "call1".into(), input: self.input.clone() },
            usage: Usage { input_tokens: 1000, output_tokens: 100, ..Usage::default() },
            stop_reason: Some("tool_use".into()),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn steps_run_while_the_model_is_still_writing_the_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    let home = tempfile::tempdir().unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["config", "user.email", "t@example.com"]);
    git(&ws, &["config", "user.name", "t"]);
    std::fs::write(ws.join("README.md"), "hi\n").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-qm", "init"]);
    let head_before = git(&ws, &["rev-parse", "HEAD"]);

    let input = json!({"note": "streamed", "steps": [
        {"id": "s1", "do": "write", "path": "a.txt", "content": "one {\"}\" two\n"},
        {"id": "s2", "do": "read", "path": "a.txt"},
        {"id": "s3", "do": "shell", "cmd": "grep -c two a.txt", "expect": {"exit": 0, "contains": "1"}},
        {"id": "s4", "do": "finish", "summary": "a.txt written"}
    ]});
    let model = Arc::new(StreamsAfterFirstStep { input, marker: ws.join("a.txt"), calls: Mutex::new(0) });
    let mut config = Config::default();
    config.safety.mode = PermissionMode::Autonomous;
    config.final_checks = vec!["grep -q one a.txt".into()];
    let checkpoints = Arc::new(GitCheckpoints::new(&ws));
    let executor = Arc::new(
        Executor::new(&ws, config.clone(), Arc::new(BuiltinChecker::new()), checkpoints.clone(), vec![]).unwrap(),
    );
    let builder = || {
        AgentBuilder::new(config.clone(), model.clone(), executor.clone())
            .workspace(&ws)
            .checkpoints(checkpoints.clone())
            .home(Some(home.path().to_path_buf()))
            .parser(prometheus_models::parse::extract_chain_json)
    };
    let mut agent = builder().build().unwrap();
    let sink = |_: Event| {};
    let outcome = agent.run("write a.txt", &sink, &AutoApprove, &Cancel::new()).await.unwrap();
    assert_eq!(outcome, RunOutcome::Finished { summary: "a.txt written".into() });
    assert_eq!(*model.calls.lock().unwrap(), 1);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one {\"}\" two\n");
    let s = agent.stats().clone();
    assert_eq!((s.turns, s.chains, s.clean_chains, s.steps_run), (1, 1, 1, 4));

    // The session log is complete, and shows s1 starting before the whole
    // chain was parsed.
    let path = agent.session_path();
    let log = agent.log().to_vec();
    agent.end_session().await.unwrap();
    let records = prometheus_core::read_records(&path).unwrap();
    let kinds: Vec<String> = records
        .iter()
        .map(|r| match r {
            SessionRecord::Header(_) => "header".to_string(),
            SessionRecord::Log(m) => match &m.content {
                MessageContent::Text { .. } => "msg:text".into(),
                MessageContent::ChainCall { .. } => "msg:chain_call".into(),
                MessageContent::ChainResult { .. } => "msg:chain_result".into(),
            },
            SessionRecord::Event(e) => {
                let v = serde_json::to_value(e).unwrap();
                let name = v["event"].as_str().unwrap().to_string();
                match v["step_id"].as_str().or(v["step"]["id"].as_str()) {
                    Some(id) => format!("{name}:{id}"),
                    None => name,
                }
            }
        })
        .collect();
    let at = |k: &str| kinds.iter().position(|x| x == k).unwrap_or_else(|| panic!("no {k} in {kinds:?}"));
    for k in ["header", "session_started", "user_message", "msg:text", "turn_started", "task_finished", "stats_updated"] {
        at(k);
    }
    assert!(at("chain_step_parsed:s1") < at("step_started:s1"));
    assert!(at("step_started:s1") < at("chain_parsed"), "{kinds:?}");
    assert!(at("chain_parsed") < at("msg:chain_call"));
    assert!(at("msg:chain_call") < at("chain_finished"));
    assert!(at("chain_finished") < at("msg:chain_result"));
    assert!(at("step_started:s4") > at("chain_parsed"), "finish waits for the whole chain");
    assert_eq!(kinds.iter().filter(|k| k.starts_with("chain_step_parsed")).count(), 4);
    let MessageContent::ChainResult { text, is_error, .. } = &log[2].content else { panic!("{log:?}") };
    assert!(!is_error);
    assert!(text.starts_with("chain c1: 4/4 steps as expected (write s1, read s2, shell s3, finish s4)"), "{text}");
    assert!(text.contains("one {\"}\" two"), "{text}");

    // It resumes to the same log.
    let resumed = builder().resume(agent.session_id()).unwrap();
    assert_eq!(resumed.log(), &log[..]);

    // The user's git state is untouched and the hidden refs are gone.
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), head_before);
    assert!(git(&ws, &["for-each-ref", "refs/prometheus"]).trim().is_empty());
}

// --- parallel `generate` ---------------------------------------------------

/// Generator model: replies by part name (the prompt's first line is
/// "Write part `<name>` ..."); a reply of `None` fails the part.
struct Generator {
    replies: Vec<(&'static str, Option<&'static str>)>,
}

#[async_trait]
impl ModelAdapter for Generator {
    fn id(&self) -> String {
        "scripted:gen".into()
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
    async fn complete(&self, req: ModelRequest<'_>, _: &dyn StreamSink) -> Result<ModelResponse, ModelError> {
        assert!(req.chain_schema.is_null(), "generation calls are plain text");
        let MessageContent::Text { text } = &req.log[0].content else { panic!("expected a text prompt") };
        let name = text.lines().next().and_then(|l| l.split('`').nth(1)).unwrap_or_default();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        match self.replies.iter().find(|(n, _)| *n == name) {
            Some((_, Some(code))) => Ok(ModelResponse {
                output: ModelOutput::Text { text: format!("```\n{code}\n```") },
                usage: Usage { input_tokens: 300, output_tokens: 700, ..Usage::default() },
                stop_reason: Some("end_turn".into()),
            }),
            Some((_, None)) => Err(ModelError::BadResponse(format!("no code for {name}"))),
            None => panic!("unexpected part {name:?}"),
        }
    }
}

fn git_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    git(&ws, &["init", "-q", "-b", "main"]);
    git(&ws, &["config", "user.email", "t@example.com"]);
    git(&ws, &["config", "user.name", "t"]);
    std::fs::write(ws.join("README.md"), "game\n").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-qm", "init"]);
    (tmp, ws)
}

fn generate_step(id: &str) -> Value {
    json!({
        "id": id, "do": "generate", "path": "index.html",
        "contract": "Element ids: #title. Globals: const MARK_B.",
        "template": "<!DOCTYPE html>\n<html><body>\n{{head}}\n<script>\n{{logic}}\n</script>\n</body></html>\n",
        "parts": [
            {"name": "head", "spec": "The page heading, id title, text MARK_A."},
            {"name": "logic", "spec": "Declare const MARK_B = 1."}
        ],
        "expect": {"file_exists": "index.html"}
    })
}

const PAGE: &str = "<!DOCTYPE html>\n<html><body>\n<h1 id=\"title\">MARK_A</h1>\n<script>\nconst MARK_B = 1;\n</script>\n</body></html>\n";

/// Real executor, git checkpoints and checker; the main model plans, the
/// generator writes the parts.
fn generate_agent(
    ws: &Path,
    home: &Path,
    main: Arc<Scripted>,
    generator: Generator,
) -> prometheus_core::Agent {
    let mut config = Config::default();
    config.safety.mode = PermissionMode::Autonomous;
    let meter = Arc::new(UsageMeter::new());
    let generate: Arc<dyn Extension> = Arc::new(GenerateTool::new(Arc::new(generator), meter.clone()));
    let checkpoints = Arc::new(GitCheckpoints::new(ws));
    let executor = Arc::new(
        Executor::new(ws, config.clone(), Arc::new(BuiltinChecker::new()), checkpoints.clone(), vec![generate.clone()])
            .unwrap(),
    );
    AgentBuilder::new(config, main, executor)
        .workspace(ws)
        .checkpoints(checkpoints)
        .extension(generate)
        .usage_meter(meter)
        .home(Some(home.to_path_buf()))
        .parser(prometheus_models::parse::extract_chain_json)
        .build()
        .unwrap()
}

fn page_parts() -> Generator {
    Generator {
        replies: vec![("head", Some("<h1 id=\"title\">MARK_A</h1>")), ("logic", Some("const MARK_B = 1;"))],
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn generate_then_check_then_finish_in_one_chain() {
    let (_tmp, ws) = git_workspace();
    let home = tempfile::tempdir().unwrap();
    let main = Arc::new(Scripted {
        replies: Mutex::new(vec![json!({"note": "page", "steps": [
            generate_step("s1"),
            {"id": "s2", "do": "read", "path": "index.html", "expect": {"contains": ["MARK_A", "MARK_B"]}},
            {"id": "s3", "do": "finish", "summary": "page written"}
        ]})]),
        seen: Mutex::new(Vec::new()),
    });
    let mut agent = generate_agent(&ws, home.path(), main.clone(), page_parts());

    // The tool and its guidance reach the model.
    let system = agent.system_prompt().to_string();
    assert!(system.contains("| `generate` |"), "{system}");
    assert!(system.contains("## From extension `generate`"), "{system}");

    let events = Arc::new(Mutex::new(Vec::<Event>::new()));
    let sink = {
        let events = events.clone();
        move |e: Event| events.lock().unwrap().push(e)
    };
    let outcome = agent.run("make the page", &sink, &AutoApprove, &Cancel::new()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Finished { .. }), "{outcome:?}");
    assert_eq!(std::fs::read_to_string(ws.join("index.html")).unwrap(), PAGE);
    assert!(!events.lock().unwrap().iter().any(|e| matches!(e, Event::Surprise { .. })));

    // One planning call plus two generation calls, with their tokens.
    let s = agent.stats().clone();
    assert_eq!(s.turns, 3, "{s:?}");
    assert_eq!(s.output_tokens, 100 + 2 * 700, "{s:?}");
    assert_eq!(s.clean_chains, 1);
    agent.end_session().await.unwrap();
}

/// A surprise at a later step restores to before that step: the generated
/// file stays, the failed step's own changes go.
#[tokio::test(flavor = "multi_thread")]
async fn a_surprise_after_generate_keeps_the_generated_file() {
    let (_tmp, ws) = git_workspace();
    let home = tempfile::tempdir().unwrap();
    let main = Arc::new(Scripted {
        replies: Mutex::new(vec![
            json!({"steps": [
                generate_step("s1"),
                {"id": "s2", "do": "shell", "cmd": "echo junk > junk.txt && grep -c NOPE index.html", "expect": {"exit": 0}}
            ]}),
            json!({"steps": [{"id": "s1", "do": "finish", "summary": "done"}]}),
        ]),
        seen: Mutex::new(Vec::new()),
    });
    let mut agent = generate_agent(&ws, home.path(), main.clone(), page_parts());
    let outcome = agent.run("make the page", &|_: Event| {}, &AutoApprove, &Cancel::new()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Finished { .. }), "{outcome:?}");
    let seen = main.seen.lock().unwrap().clone();
    assert!(seen[0].contains("SURPRISE") && seen[0].contains("s2"), "{}", seen[0]);
    assert_eq!(std::fs::read_to_string(ws.join("index.html")).unwrap(), PAGE);
    assert!(!ws.join("junk.txt").exists(), "s2 was rolled back");
    assert_eq!(agent.stats().turns, 2 + 2);
    agent.end_session().await.unwrap();
}

/// A failing `generate` is itself the surprise: nothing is written, earlier
/// steps stay, and the model is told which part failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_generate_writes_nothing_and_reports_the_part() {
    let (_tmp, ws) = git_workspace();
    let home = tempfile::tempdir().unwrap();
    let main = Arc::new(Scripted {
        replies: Mutex::new(vec![
            json!({"steps": [
                {"id": "s1", "do": "write", "path": "keep.txt", "content": "kept\n", "expect": {"file_exists": true}},
                generate_step("s2"),
                {"id": "s3", "do": "read", "path": "index.html", "expect": {"contains": "MARK_A"}}
            ]}),
            json!({"steps": [{"id": "s1", "do": "finish", "summary": "gave up"}]}),
        ]),
        seen: Mutex::new(Vec::new()),
    });
    let generator = Generator { replies: vec![("head", Some("<h1>MARK_A</h1>")), ("logic", None)] };
    let mut agent = generate_agent(&ws, home.path(), main.clone(), generator);
    let outcome = agent.run("make the page", &|_: Event| {}, &AutoApprove, &Cancel::new()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Finished { .. }), "{outcome:?}");
    let seen = main.seen.lock().unwrap().clone();
    assert!(seen[0].contains("SURPRISE") && seen[0].contains("s2"), "{}", seen[0]);
    assert!(seen[0].contains("part `logic` failed"), "{}", seen[0]);
    assert!(!ws.join("index.html").exists());
    assert_eq!(std::fs::read_to_string(ws.join("keep.txt")).unwrap(), "kept\n");
    agent.end_session().await.unwrap();
}
