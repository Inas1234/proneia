use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use prometheus_protocol::validate::{ValidationContext, validate};
use prometheus_protocol::{
    Action, Chain, Classifier, MessageContent, ModelError, ModelOutput, ModelRequest,
    ModelResponse, SideEffect, Step, StreamSink, Tier, Usage,
};
use serde_json::json;

use super::*;

/// What the mock replies for one part.
#[derive(Clone)]
enum Reply {
    Text(String),
    ToolCall,
    /// Fail this many times with the error, then reply with the text.
    FailThen(u32, fn() -> ModelError, String),
    /// Text cut off at the output limit.
    Truncated(String),
}

/// A generator model: sleeps, then replies by part name (read from the
/// prompt's first line "Write part `<name>` ...").
struct MockGen {
    delay: Duration,
    replies: HashMap<String, Reply>,
    calls: AtomicUsize,
    failures: Mutex<HashMap<String, u32>>,
    requests: Mutex<Vec<(String, String, Value, u32)>>,
}

impl MockGen {
    fn new(delay_ms: u64, replies: &[(&str, Reply)]) -> Arc<Self> {
        Arc::new(Self {
            delay: Duration::from_millis(delay_ms),
            replies: replies
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            calls: AtomicUsize::new(0),
            failures: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
        })
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn fenced(name: &str) -> Reply {
    Reply::Text(format!(
        "Here you go:\n```js\n// part {name}\nconst {name} = 1;\n```\n"
    ))
}

fn usage() -> Usage {
    Usage {
        input_tokens: 500,
        output_tokens: 200,
        ..Usage::default()
    }
}

#[async_trait]
impl ModelAdapter for MockGen {
    fn id(&self) -> String {
        "mock:gen".into()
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
    async fn complete(
        &self,
        req: ModelRequest<'_>,
        _: &dyn StreamSink,
    ) -> Result<ModelResponse, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let prompt = match &req.log[0].content {
            MessageContent::Text { text } => text.clone(),
            other => panic!("unexpected content {other:?}"),
        };
        self.requests.lock().unwrap().push((
            req.system.to_string(),
            prompt.clone(),
            req.chain_schema.clone(),
            req.max_output_tokens,
        ));
        let name = prompt
            .lines()
            .next()
            .and_then(|l| l.split('`').nth(1))
            .unwrap_or_default()
            .to_string();
        tokio::time::sleep(self.delay).await;
        let text = match self.replies.get(&name).cloned() {
            None => panic!("no reply for part {name:?}"),
            Some(Reply::Text(t)) => t,
            Some(Reply::ToolCall) => {
                return Ok(ModelResponse {
                    output: ModelOutput::ToolCall {
                        call_id: "c1".into(),
                        input: json!({}),
                    },
                    usage: usage(),
                    stop_reason: Some("tool_use".into()),
                });
            }
            Some(Reply::Truncated(text)) => {
                return Ok(ModelResponse {
                    output: ModelOutput::Text { text },
                    usage: usage(),
                    stop_reason: Some("max_tokens".into()),
                });
            }
            Some(Reply::FailThen(n, err, t)) => {
                let mut f = self.failures.lock().unwrap();
                let seen = f.entry(name.clone()).or_insert(0);
                if *seen < n {
                    *seen += 1;
                    return Err(err());
                }
                t
            }
        };
        Ok(ModelResponse {
            output: ModelOutput::Text { text },
            usage: usage(),
            stop_reason: Some("end_turn".into()),
        })
    }
}

fn tool(model: Arc<MockGen>) -> (GenerateTool, Arc<UsageMeter>) {
    let meter = Arc::new(UsageMeter::new());
    let t = GenerateTool::new(model, meter.clone()).with_retry_delay(Duration::ZERO);
    (t, meter)
}

fn args(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn template_args() -> Map<String, Value> {
    args(json!({
        "path": "index.html",
        "contract": "Element ids: #game. Globals: const state = {}; functions update(), draw().",
        "template": "<html>\n<style>\n{{css}}\n</style>\n<script>\n{{logic}}\n{{render}}\n</script>\n</html>\n",
        "parts": [
            {"name": "css", "spec": "Style the canvas."},
            {"name": "logic", "spec": "Write update()."},
            {"name": "render", "spec": "Write draw()."}
        ]
    }))
}

fn files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.push(
                    p.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[tokio::test]
async fn parts_run_concurrently_and_the_template_is_assembled_exactly() {
    let model = MockGen::new(
        200,
        &[
            ("css", fenced("css")),
            ("logic", fenced("logic")),
            ("render", fenced("render")),
        ],
    );
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let out = t
        .run_tool("generate", &template_args(), ws.path())
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "parts ran one after another: {elapsed:?}"
    );
    assert_eq!(model.calls(), 3);
    assert_eq!(out.exit_code, Some(0), "{}", out.output);
    let html = std::fs::read_to_string(ws.path().join("index.html")).unwrap();
    assert_eq!(
        html,
        "<html>\n<style>\n// part css\nconst css = 1;\n</style>\n<script>\n// part logic\nconst logic = 1;\n// part render\nconst render = 1;\n</script>\n</html>\n"
    );
    assert!(out.output.starts_with("wrote index.html (12 lines): css 2 lines, logic 2 lines, render 2 lines; 3 parts generated in parallel in "), "{}", out.output);
}

#[tokio::test]
async fn multi_file_mode_writes_each_part_to_its_own_path() {
    let model = MockGen::new(10, &[("a", fenced("a")), ("b", fenced("b"))]);
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let a = args(json!({
        "contract": "a exports A; b imports it.",
        "parts": [
            {"name": "a", "path": "src/a.js", "spec": "Module a."},
            {"name": "b", "path": "src/lib/b.js", "spec": "Module b."}
        ]
    }));
    let out = t.run_tool("generate", &a, ws.path()).await.unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", out.output);
    assert_eq!(files(ws.path()), vec!["src/a.js", "src/lib/b.js"]);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/a.js")).unwrap(),
        "// part a\nconst a = 1;\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/lib/b.js")).unwrap(),
        "// part b\nconst b = 1;\n"
    );
    assert!(out.output.starts_with("wrote 2 files: src/a.js (2 lines), src/lib/b.js (2 lines); 2 parts generated in parallel in "), "{}", out.output);
}

#[tokio::test]
async fn invalid_args_write_nothing_and_make_no_model_call() {
    let absolute = if cfg!(windows) {
        r"C:\x.js"
    } else {
        "/tmp/x.js"
    };
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({"path": "i.html", "contract": "c", "template": "{{a}} {{b}}", "parts": [{"name": "a", "spec": "s"}]}),
            "{{b}} has no part",
        ),
        (
            json!({"path": "i.html", "contract": "c", "template": "{{a}}", "parts": [{"name": "a", "spec": "s"}, {"name": "x", "spec": "s"}]}),
            "part `x` is not used",
        ),
        (
            json!({"path": "i.html", "contract": "c", "template": "{{a}}{{a}}", "parts": [{"name": "a", "spec": "s"}]}),
            "{{a}} appears 2 times",
        ),
        (
            json!({"path": "i.html", "contract": "c", "template": "{{a}}", "parts": [{"name": "a", "spec": "s"}, {"name": "a", "spec": "t"}]}),
            "duplicate part name `a`",
        ),
        (
            json!({"path": "../x.html", "contract": "c", "template": "{{a}}", "parts": [{"name": "a", "spec": "s"}]}),
            "`../x.html` must be relative and stay inside the workspace",
        ),
        (
            json!({"contract": "c", "parts": [{"name": "a", "path": "src/../../x.js", "spec": "s"}]}),
            "stay inside the workspace",
        ),
        (
            json!({"contract": "c", "parts": [{"name": "a", "path": absolute, "spec": "s"}]}),
            "stay inside the workspace",
        ),
        (json!({"contract": "c", "parts": []}), "`parts`"),
        (json!({"contract": "c"}), "`parts`"),
        (
            json!({"contract": "c", "parts": [{"name": "a b", "path": "a.js", "spec": "s"}]}),
            "[A-Za-z0-9_-]+",
        ),
        (
            json!({"contract": "c", "parts": [{"name": "a", "path": "a.js"}]}),
            "part `a` has no `spec`",
        ),
        (
            json!({"parts": [{"name": "a", "path": "a.js", "spec": "s"}]}),
            "`contract`",
        ),
        (
            json!({"contract": "c", "parts": [{"name": "a", "spec": "s"}]}),
            "need a top-level `path` and `template`",
        ),
        (
            json!({"path": "i.html", "contract": "c", "template": "{{a}}", "parts": [{"name": "a", "path": "a.js", "spec": "s"}]}),
            "has its own `path`",
        ),
        (
            json!({"contract": "c", "parts": [{"name": "a", "path": "a.js", "spec": "s"}, {"name": "b", "path": "./a.js", "spec": "s"}]}),
            "more than one part writes `a.js`",
        ),
    ];
    for (a, want) in cases {
        let model = MockGen::new(
            0,
            &[("a", fenced("a")), ("b", fenced("b")), ("x", fenced("x"))],
        );
        let (t, meter) = tool(model.clone());
        let ws = tempfile::tempdir().unwrap();
        let err = t
            .run_tool("generate", &args(a.clone()), ws.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(want), "{a}: want {want:?} in {err:?}");
        assert!(err.starts_with("invalid generate step: "), "{err}");
        assert!(
            !err.contains("needs a `path`"),
            "an invalid path is reported once: {err}"
        );
        assert_eq!(model.calls(), 0, "{a}");
        assert!(files(ws.path()).is_empty(), "{a}");
        assert!(meter.drain().is_empty());
    }
}

#[tokio::test]
async fn one_failed_part_writes_nothing_and_names_the_part() {
    let model = MockGen::new(
        20,
        &[
            ("css", fenced("css")),
            (
                "logic",
                Reply::FailThen(
                    9,
                    || ModelError::BadResponse("garbled".into()),
                    String::new(),
                ),
            ),
            ("render", fenced("render")),
        ],
    );
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let err = t
        .run_tool("generate", &template_args(), ws.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("part `logic`") && err.contains("garbled"),
        "{err}"
    );
    assert!(err.contains("nothing was written"), "{err}");
    assert!(files(ws.path()).is_empty());
    // Not retryable: one call for `logic`.
    assert_eq!(model.failures.lock().unwrap()["logic"], 1);
}

#[tokio::test]
async fn the_meter_records_one_entry_per_call_with_usage() {
    let model = MockGen::new(
        10,
        &[
            ("css", fenced("css")),
            ("logic", fenced("logic")),
            ("render", fenced("render")),
        ],
    );
    let (t, meter) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    t.run_tool("generate", &template_args(), ws.path())
        .await
        .unwrap();
    let mut calls = meter.drain();
    calls.sort_by(|a, b| a.label.cmp(&b.label));
    let labels: Vec<&str> = calls.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "generate index.html (css)",
            "generate index.html (logic)",
            "generate index.html (render)"
        ]
    );
    assert!(calls.iter().all(|c| c.usage == usage()));
}

#[tokio::test]
async fn a_tool_call_reply_fails_the_part_but_is_metered() {
    let model = MockGen::new(
        0,
        &[
            ("css", fenced("css")),
            ("logic", Reply::ToolCall),
            ("render", fenced("render")),
        ],
    );
    let (t, meter) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let err = t
        .run_tool("generate", &template_args(), ws.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("part `logic`") && err.contains("tool call"),
        "{err}"
    );
    assert!(files(ws.path()).is_empty());
    assert!(
        meter
            .drain()
            .iter()
            .any(|c| c.label == "generate index.html (logic)")
    );
}

#[tokio::test]
async fn an_empty_reply_fails_the_part() {
    let model = MockGen::new(0, &[("a", Reply::Text("```js\n\n```".into()))]);
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let a = args(json!({"contract": "c", "parts": [{"name": "a", "path": "a.js", "spec": "s"}]}));
    let err = t
        .run_tool("generate", &a, ws.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("part `a`") && err.contains("empty"), "{err}");
    assert!(files(ws.path()).is_empty());
}

#[tokio::test]
async fn a_reply_cut_off_at_the_output_limit_fails_the_part() {
    let model = MockGen::new(
        0,
        &[(
            "a",
            Reply::Truncated(
                "```js
let a = [1, 2,"
                    .into(),
            ),
        )],
    );
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let a = args(json!({"contract": "c", "parts": [{"name": "a", "path": "a.js", "spec": "s"}]}));
    let err = t
        .run_tool("generate", &a, ws.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("part `a`") && err.contains("output limit"),
        "{err}"
    );
    assert!(files(ws.path()).is_empty());
}

#[tokio::test]
async fn a_retryable_error_is_retried_once() {
    let ok = "```\nfine\n```".to_string();
    let model = MockGen::new(
        0,
        &[(
            "a",
            Reply::FailThen(1, || ModelError::Overloaded("busy".into()), ok.clone()),
        )],
    );
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let a = args(json!({"contract": "c", "parts": [{"name": "a", "path": "a.txt", "spec": "s"}]}));
    let out = t.run_tool("generate", &a, ws.path()).await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(model.calls(), 2);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "fine\n"
    );

    // Twice in a row: the part fails after one retry.
    let model = MockGen::new(
        0,
        &[(
            "a",
            Reply::FailThen(2, || ModelError::Network("reset".into()), ok),
        )],
    );
    let (t, _) = tool(model.clone());
    let ws = tempfile::tempdir().unwrap();
    let err = t
        .run_tool("generate", &a, ws.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("part `a`") && err.contains("reset"), "{err}");
    assert_eq!(model.calls(), 2);
}

#[tokio::test]
async fn each_request_is_a_plain_text_call_with_the_contract_template_and_spec() {
    let model = MockGen::new(
        0,
        &[
            ("css", fenced("css")),
            ("logic", fenced("logic")),
            ("render", fenced("render")),
        ],
    );
    let meter = Arc::new(UsageMeter::new());
    let t = GenerateTool::new(model.clone(), meter).with_max_output_tokens(8000);
    let ws = tempfile::tempdir().unwrap();
    t.run_tool("generate", &template_args(), ws.path())
        .await
        .unwrap();
    let reqs = model.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    for (system, prompt, schema, max) in &reqs {
        assert_eq!(system, GEN_SYSTEM);
        assert!(schema.is_null());
        assert_eq!(*max, 8000);
        assert!(
            prompt.contains("const state = {}; functions update(), draw()."),
            "{prompt}"
        );
        assert!(prompt.contains("<style>\n{{css}}\n</style>"), "{prompt}");
        assert!(prompt.contains("one fenced code block"), "{prompt}");
    }
    let logic = &reqs
        .iter()
        .find(|r| r.1.starts_with("Write part `logic`"))
        .unwrap()
        .1;
    assert!(logic.contains("Write update()."), "{logic}");
    assert!(logic.contains("{{logic}}"), "{logic}");
    // It knows what the others write, so it does not duplicate them.
    assert!(logic.contains("`render`"), "{logic}");
}

#[tokio::test]
async fn without_a_model_the_step_fails_cleanly() {
    let t = GenerateTool::idle(Arc::new(UsageMeter::new()));
    let ws = tempfile::tempdir().unwrap();
    let err = t
        .run_tool("generate", &template_args(), ws.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not available"), "{err}");
    assert!(files(ws.path()).is_empty());
    assert!(t.model().is_none());
    let model = MockGen::new(0, &[]);
    t.set_model(Some(model));
    assert_eq!(t.model().map(|m| m.id()).as_deref(), Some("mock:gen"));
}

#[test]
fn extracts_the_first_fenced_block() {
    assert_eq!(
        extract_code("```js\nlet a = 1;\n```").as_deref(),
        Some("let a = 1;")
    );
    assert_eq!(
        extract_code("Sure!\n```\na\n  b\n```\nDone.").as_deref(),
        Some("a\n  b")
    );
    assert_eq!(
        extract_code("```css\na{}\n```\n```js\nb\n```").as_deref(),
        Some("a{}")
    );
    // No fence: the trimmed text.
    assert_eq!(
        extract_code("\n  plain code  \n").as_deref(),
        Some("plain code")
    );
    // Nested fences with an info string stay inside (e.g. a markdown file).
    assert_eq!(
        extract_code("```markdown\n# T\n```sh\nls\n```\nend\n```").as_deref(),
        Some("# T\n```sh\nls\n```\nend")
    );
    // A longer outer fence.
    assert_eq!(
        extract_code("````md\n```\nx\n```\n````").as_deref(),
        Some("```\nx\n```")
    );
    // Unclosed fence: everything after it.
    assert_eq!(extract_code("```js\nlet a;\n").as_deref(), Some("let a;"));
    assert_eq!(extract_code("```js\n\n```"), None);
    assert_eq!(extract_code("   "), None);
}

#[test]
fn spec_and_prompt() {
    let t = GenerateTool::idle(Arc::new(UsageMeter::new()));
    assert_eq!(t.name(), "generate");
    assert!(!t.rewrites_chains());
    let tools = t.tools();
    assert_eq!(tools.len(), 1);
    let spec = &tools[0];
    assert_eq!(spec.name, "generate");
    assert_eq!(spec.side_effect, SideEffect::Reversible);
    assert!(!spec.observe);
    assert_eq!(spec.args_schema["required"], json!(["contract", "parts"]));
    for k in ["path", "contract", "template", "parts"] {
        assert!(spec.args_schema["properties"].get(k).is_some(), "{k}");
    }
    let p = t.system_prompt().unwrap();
    for want in [
        "contract",
        "{{name}}",
        "file_exists",
        "finish",
        "in parallel",
        "150",
    ] {
        assert!(p.contains(want), "{want}: {p}");
    }
}

struct ToolClassifier;
impl Classifier for ToolClassifier {
    fn classify(&self, s: &Step) -> SideEffect {
        match &s.action {
            Action::Custom { .. } | Action::Write { .. } | Action::Edit { .. } => {
                SideEffect::Reversible
            }
            _ => SideEffect::ReadOnly,
        }
    }
}

#[test]
fn the_validator_accepts_a_generate_step_with_file_exists() {
    let chain: Chain = serde_json::from_value(json!({"steps": [
        {"id": "s1", "do": "generate", "path": "index.html", "contract": "c", "template": "{{a}}",
         "parts": [{"name": "a", "spec": "s"}], "expect": {"file_exists": "index.html"}},
        {"id": "s2", "do": "read", "path": "index.html", "expect": {"contains": "x"}},
        {"id": "s3", "do": "finish", "summary": "ok"}
    ]}))
    .unwrap();
    let tools = vec!["generate".to_string()];
    let cx = ValidationContext {
        classifier: &ToolClassifier,
        max_steps: 8,
        custom_tools: &tools,
        custom_predicates: &[],
    };
    validate(&chain, &cx).unwrap();
}

#[test]
fn the_prompt_lists_the_tool_and_its_guidance() {
    let t = GenerateTool::idle(Arc::new(UsageMeter::new()));
    let ws = tempfile::tempdir().unwrap();
    let config = prometheus_protocol::Config::default();
    let ext = vec![("generate".to_string(), t.system_prompt().unwrap())];
    let tools = t.tools();
    let prompt = crate::prompt::render_system_prompt(&crate::prompt::PromptInputs {
        workspace: ws.path(),
        config: &config,
        tier: Tier::Tool,
        chain_cap: 8,
        tools: &tools,
        predicates: &[],
        extension_prompts: &ext,
        repo_map: None,
        notes: None,
        instructions: &[],
        native_web_search: false,
    });
    assert!(prompt.contains("| `generate` | `contract`, `parts`, optional `path`, optional `template` | yes | required |"), "{prompt}");
    assert!(prompt.contains("## From extension `generate`"), "{prompt}");
}
