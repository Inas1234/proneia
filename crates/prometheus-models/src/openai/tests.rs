use prometheus_protocol::schema::chain_schema;
use serde_json::json;

use super::testutil::{MockResponse, RecSink, serve};
use super::*;

fn cfg(base_url: &str) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(base_url.to_string()),
        ..Default::default()
    }
}

fn chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({
        "id": "chatcmpl-9x", "object": "chat.completion.chunk", "created": 1765000000, "model": "m",
        "choices": [{"index": 0, "delta": delta, "logprobs": null, "finish_reason": finish}],
        "usage": null
    })
}

fn usage_chunk(prompt: u64, cached: u64, completion: u64) -> Value {
    json!({
        "id": "chatcmpl-9x", "object": "chat.completion.chunk", "created": 1765000000, "model": "m", "choices": [],
        "usage": {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion,
                  "prompt_tokens_details": {"cached_tokens": cached, "audio_tokens": 0},
                  "completion_tokens_details": {"reasoning_tokens": 0}}
    })
}

/// A realistic OpenAI tool-call stream with arguments split mid-token.
fn tool_call_stream(args: &str) -> Vec<Value> {
    let (a, b) = args.split_at(args.len() / 2);
    vec![
        chunk(
            json!({"role": "assistant", "content": null, "tool_calls": [{"index": 0, "id": "call_Xk2", "type": "function", "function": {"name": "run_chain", "arguments": ""}}], "refusal": null}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": a}}]}),
            None,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": b}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(2_048, 1_920, 61),
    ]
}

fn text_stream(parts: &[&str]) -> Vec<Value> {
    let mut v = vec![chunk(json!({"role": "assistant", "content": ""}), None)];
    v.extend(parts.iter().map(|p| chunk(json!({"content": p}), None)));
    v.push(chunk(json!({}), Some("stop")));
    v.push(usage_chunk(500, 0, 30));
    v
}

fn sample_log() -> Vec<Message> {
    vec![
        Message::user("Fix the failing test"),
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: None,
                input: json!({"steps": [{"id": "s1", "do": "read", "path": "a.py"}]}),
            },
        },
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: None,
                text: "chain c1: 1/1 steps as expected".into(),
                is_error: false,
                images: Vec::new(),
            },
        },
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: Some("call_real".into()),
                input: json!({"steps": []}),
            },
        },
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: Some("call_real".into()),
                text: "steps must not be empty".into(),
                is_error: true,
                images: Vec::new(),
            },
        },
        Message::user("Also update the changelog."),
    ]
}

const READ_CHAIN: &str =
    r#"{"note":"look","steps":[{"id":"s1","do":"read","path":"src/lib.rs","lines":"1-40"}]}"#;

#[test]
fn defaults() {
    assert_eq!(
        default_base_url("ollama"),
        Some("http://localhost:11434/v1")
    );
    assert_eq!(
        default_base_url("sglang"),
        Some("http://localhost:30000/v1")
    );
    assert_eq!(
        default_base_url("lmstudio"),
        Some("http://localhost:1234/v1")
    );
    assert_eq!(default_base_url("together"), None);
    assert_eq!(
        default_api_key_env("openrouter"),
        Some("OPENROUTER_API_KEY")
    );
    assert_eq!(default_api_key_env("ollama"), None);
    assert_eq!(default_context_window("gpt-4o-mini"), 128_000);
    assert_eq!(default_context_window("openai/gpt-5-codex"), 400_000);
    assert_eq!(default_context_window("qwen/qwen3-coder"), 262_144);
    assert_eq!(default_context_window("llama3.2:3b"), 128_000);
    assert!(OpenAiAdapter::new("together", "m", &ProviderConfig::default()).is_err());
    let a = OpenAiAdapter::new(
        "ollama",
        "qwen3:8b",
        &ProviderConfig {
            context_window: Some(32_768),
            tier: Some("text".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        (a.context_window(), a.tier(), a.id()),
        (32_768, Tier::Text, "ollama:qwen3:8b".to_string())
    );
    assert!(
        OpenAiAdapter::new(
            "ollama",
            "m",
            &ProviderConfig {
                tier: Some("bogus".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
}

#[test]
fn tier_a_body_maps_calls_results_and_ids() {
    let a = OpenAiAdapter::new("openai", "gpt-5", &ProviderConfig::default()).unwrap();
    let schema = chain_schema(&[]);
    let log = sample_log();
    let req = ModelRequest {
        system: "SYS",
        log: &log,
        chain_schema: &schema,
        max_output_tokens: 4096,
    };
    let b = a.request_body(&req, Tier::Tool);
    assert_eq!(b["max_completion_tokens"], 4096);
    assert!(b.get("max_tokens").is_none());
    assert_eq!(b["stream_options"]["include_usage"], true);
    assert_eq!(b["tool_choice"], "auto");
    assert_eq!(b["tools"][0]["function"]["name"], "run_chain");
    assert_eq!(b["tools"][0]["function"]["parameters"], schema);
    let m = b["messages"].as_array().unwrap();
    assert_eq!(m[0], json!({"role": "system", "content": "SYS"}));
    assert_eq!(m[1]["role"], "user");
    // Missing id synthesized deterministically and reused by the result.
    assert_eq!(m[2]["tool_calls"][0]["id"], "call_pm1");
    assert!(m[2]["content"].is_null());
    let args: Value = serde_json::from_str(
        m[2]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(args["steps"][0]["path"], "a.py");
    assert_eq!(
        m[3],
        json!({"role": "tool", "tool_call_id": "call_pm1", "content": "chain c1: 1/1 steps as expected"})
    );
    assert_eq!(m[4]["tool_calls"][0]["id"], "call_real");
    assert_eq!(m[5]["content"], "Error: steps must not be empty");
    assert_eq!(
        m[6],
        json!({"role": "user", "content": "Also update the changelog."})
    );
    assert_eq!(m.len(), 7);
}

fn shot() -> Image {
    Image {
        media_type: "image/jpeg".into(),
        data: "/9j/AAA=".into(),
        width: 1280,
        height: 800,
        path: Some(".prometheus/screenshots/shot-1.png".into()),
    }
}

fn image_log() -> Vec<Message> {
    vec![
        Message::user("build the page"),
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: Some("call_1".into()),
                input: json!({"steps": []}),
            },
        },
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: Some("call_1".into()),
                text: "chain c1: 1/1 steps as expected".into(),
                is_error: false,
                images: vec![shot()],
            },
        },
        Message::user("looks off"),
    ]
}

#[test]
fn images_follow_the_tool_message_as_image_url_parts() {
    let m = render_messages(&image_log(), Tier::Tool, true);
    assert_eq!(
        m[2],
        json!({"role": "tool", "tool_call_id": "call_1", "content": "chain c1: 1/1 steps as expected"})
    );
    assert_eq!(m[3]["role"], "user");
    assert_eq!(m[3]["content"][0]["type"], "text");
    assert_eq!(
        m[3]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/AAA="}})
    );
    // A user text after the images joins the same message.
    assert_eq!(m[3]["content"][2], json!({"type": "text", "text": "looks off"}));
    assert_eq!(m.len(), 4);

    // Tiers B and C: the result text and its images share one user message.
    let m = render_messages(&image_log(), Tier::Text, true);
    assert_eq!(m[2]["role"], "user");
    assert_eq!(m[2]["content"][0], json!({"type": "text", "text": "chain c1: 1/1 steps as expected"}));
    assert_eq!(m[2]["content"][1]["type"], "image_url");
}

#[test]
fn images_off_sends_a_note_with_the_saved_path() {
    let a = OpenAiAdapter::new(
        "ollama",
        "llama3",
        &ProviderConfig { images: Some(false), base_url: Some("http://localhost:11434/v1".into()), ..Default::default() },
    )
    .unwrap();
    let schema = chain_schema(&[]);
    let log = image_log();
    let req = ModelRequest { system: "S", log: &log, chain_schema: &schema, max_output_tokens: 100 };
    let b = a.request_body(&req, Tier::Tool);
    let text = b.to_string();
    assert!(!text.contains("image_url"), "{text}");
    assert_eq!(
        b["messages"][3]["content"],
        "chain c1: 1/1 steps as expected\n[1 image not shown (this model is set to text only); saved at .prometheus/screenshots/shot-1.png]"
    );
}

#[test]
fn dangling_call_gets_placeholder_and_texts_merge() {
    let log = vec![
        Message::user("a"),
        Message::user("b"),
        Message::assistant("I'll look first."),
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: None,
                input: json!({"steps": []}),
            },
        },
        Message::user("stop, do something else"),
    ];
    let m = render_messages(&log, Tier::Tool, true);
    assert_eq!(m[0]["content"], "a\n\nb");
    // Prose and the call share one assistant message.
    assert_eq!(m[1]["content"], "I'll look first.");
    assert_eq!(m[1]["tool_calls"][0]["id"], "call_pm1");
    assert_eq!(
        m[2],
        json!({"role": "tool", "tool_call_id": "call_pm1", "content": "(no result)"})
    );
    assert_eq!(m[3]["role"], "user");
    assert_eq!(m.len(), 4);
}

#[test]
fn tier_b_and_c_bodies() {
    let a = OpenAiAdapter::new("vllm", "Qwen/Qwen3-8B", &ProviderConfig::default()).unwrap();
    let schema = chain_schema(&[]);
    let log = sample_log();
    let req = ModelRequest {
        system: "SYS",
        log: &log,
        chain_schema: &schema,
        max_output_tokens: 1000,
    };

    let b = a.request_body(&req, Tier::Schema);
    assert_eq!(b["max_tokens"], 1000);
    assert!(b.get("tools").is_none());
    assert_eq!(b["response_format"]["type"], "json_schema");
    assert_eq!(b["response_format"]["json_schema"]["strict"], false);
    assert_eq!(b["response_format"]["json_schema"]["schema"], schema);
    let m = b["messages"].as_array().unwrap();
    assert!(
        m.iter()
            .all(|x| x["role"] != "tool" && x.get("tool_calls").is_none())
    );
    assert_eq!(
        m[2]["content"].as_str().unwrap(),
        r#"{"steps":[{"do":"read","id":"s1","path":"a.py"}]}"#
    );

    let c = a.request_body(&req, Tier::Text);
    assert!(c.get("tools").is_none() && c.get("response_format").is_none());
    let sys = c["messages"][0]["content"].as_str().unwrap();
    assert!(
        sys.starts_with("SYS\n\n")
            && sys.contains("```json")
            && sys.contains("read, shell, edit, write, finish")
    );
    let m = c["messages"].as_array().unwrap();
    assert!(m[2]["content"].as_str().unwrap().starts_with("```json\n{"));
    // Results are user turns; the error result merges with the next user text.
    assert_eq!(
        m[3],
        json!({"role": "user", "content": "chain c1: 1/1 steps as expected"})
    );
    assert_eq!(
        m[5]["content"],
        "Error: steps must not be empty\n\nAlso update the changelog."
    );
}

#[tokio::test]
async fn tier_a_stream_tool_call_with_cached_usage_and_prices() {
    let mock = serve(vec![MockResponse::sse(&tool_call_stream(READ_CHAIN))]).await;
    let mut c = cfg(&mock.base_url);
    c.price_input = Some(1.25);
    c.price_cached_input = Some(0.125);
    c.price_output = Some(10.0);
    c.headers.insert("X-Custom".into(), "yes".into());
    let a = OpenAiAdapter::new("lmstudio", "qwen3-coder-30b", &c).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("look at lib.rs")];
    let sink = RecSink::default();
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 512,
            },
            &sink,
        )
        .await
        .unwrap();
    match r.output {
        ModelOutput::ToolCall { call_id, input } => {
            assert_eq!(call_id, "call_Xk2");
            assert_eq!(input["steps"][0]["lines"], "1-40");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(r.stop_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        (
            r.usage.input_tokens,
            r.usage.cached_input_tokens,
            r.usage.output_tokens
        ),
        (128, 1_920, 61)
    );
    let want = (128.0 * 1.25 + 1_920.0 * 0.125 + 61.0 * 10.0) / 1e6;
    assert!((r.usage.cost_usd.unwrap() - want).abs() < 1e-12);
    let reqs = mock.requests();
    assert_eq!(reqs[0].request_line, "POST /chat/completions HTTP/1.1");
    assert_eq!(reqs[0].header("x-custom"), Some("yes"));
    assert!(reqs[0].header("authorization").is_none());
    assert_eq!(reqs[0].body["tools"][0]["function"]["name"], "run_chain");
}

#[tokio::test]
async fn reasoning_content_and_think_tags_go_to_thinking() {
    let mut events = vec![chunk(
        json!({"role": "assistant", "content": null, "reasoning_content": "The user wants "}),
        None,
    )];
    events.push(chunk(json!({"reasoning_content": "a read."}), None));
    events.push(chunk(json!({"reasoning": " (or) "}), None));
    events.extend(text_stream(&[
        "<think>more",
        "</think>",
        "Which file",
        " do you mean?",
    ]));
    let mock = serve(vec![MockResponse::sse(&events)]).await;
    let a = OpenAiAdapter::new("vllm", "deepseek-r1", &cfg(&mock.base_url)).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("fix it")];
    let sink = RecSink::default();
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 512,
            },
            &sink,
        )
        .await
        .unwrap();
    assert_eq!(
        r.output,
        ModelOutput::Text {
            text: "Which file do you mean?".into()
        }
    );
    assert_eq!(sink.thinking(), "The user wants a read. (or) more");
    assert_eq!(sink.text(), "Which file do you mean?");
    assert_eq!(r.usage.cost_usd, None);
}

#[tokio::test]
async fn ollama_rejects_tools_then_adapter_stays_on_text_tier() {
    let reject = MockResponse::json(
        400,
        json!({"error": {"message": "registry.ollama.ai/library/gemma2:2b does not support tools", "type": "api_error", "param": null, "code": null}}),
    );
    let fenced = format!("I'll read the file first.\n\n```json\n{READ_CHAIN}\n```");
    let mock = serve(vec![
        reject,
        MockResponse::sse(&text_stream(&[&fenced[..10], &fenced[10..]])),
        MockResponse::sse(&text_stream(&["Done."])),
    ])
    .await;
    let a = OpenAiAdapter::new("ollama", "gemma2:2b", &cfg(&mock.base_url)).unwrap();
    assert_eq!(a.tier(), Tier::Tool);
    let schema = chain_schema(&[]);
    let log = vec![Message::user("look")];
    let sink = RecSink::default();
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 512,
            },
            &sink,
        )
        .await
        .unwrap();
    let ModelOutput::ToolCall { call_id, input } = r.output else {
        panic!("expected a chain")
    };
    assert!(call_id.starts_with("call_"));
    assert_eq!(input["steps"][0]["path"], "src/lib.rs");
    assert_eq!(a.tier(), Tier::Text);

    // The next call goes straight to text without trying tools again.
    let r2 = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 512,
            },
            &sink,
        )
        .await
        .unwrap();
    assert_eq!(
        r2.output,
        ModelOutput::Text {
            text: "Done.".into()
        }
    );
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].body.get("tools").is_some());
    assert!(reqs[1].body.get("tools").is_none() && reqs[2].body.get("tools").is_none());
    assert!(
        reqs[1].body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("```json")
    );
}

#[tokio::test]
async fn forced_tool_tier_does_not_downgrade() {
    let reject = MockResponse::json(
        500,
        json!({"error": {"code": 500, "message": "tools param requires --jinja flag", "type": "server_error"}}),
    );
    let mock = serve(vec![reject]).await;
    let mut c = cfg(&mock.base_url);
    c.tier = Some("tool".into());
    let a = OpenAiAdapter::new("llamacpp", "local", &c).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let e = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("--jinja"), "{e}");
    assert_eq!(a.tier(), Tier::Tool);
}

#[tokio::test]
async fn rate_limit_retry_after_then_success() {
    let limited = MockResponse::json(429, json!({"error": {"message": "Rate limit reached", "type": "requests", "code": "rate_limit_exceeded"}})).header("retry-after", "0");
    let mock = serve(vec![
        limited,
        MockResponse::sse(&tool_call_stream(READ_CHAIN)),
    ])
    .await;
    let a = OpenAiAdapter::new("vllm", "m", &cfg(&mock.base_url)).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap();
    assert!(matches!(r.output, ModelOutput::ToolCall { .. }));
    assert_eq!(mock.requests().len(), 2);
}

#[tokio::test]
async fn rate_limit_with_long_wait_is_returned() {
    let limited = MockResponse::json(429, json!({"error": {"message": "slow down"}}))
        .header("retry-after", "120");
    let mock = serve(vec![limited]).await;
    let a = OpenAiAdapter::new("vllm", "m", &cfg(&mock.base_url)).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let e = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            ModelError::RateLimited {
                retry_after_secs: Some(120)
            }
        ),
        "{e:?}"
    );
}

#[tokio::test]
async fn context_length_error_maps_to_overflow() {
    let body = json!({"error": {"message": "This model's maximum context length is 32768 tokens. However, you requested 40000 tokens (39000 in the messages, 1000 in the completion). Please reduce the length of the messages or completion.", "type": "BadRequestError", "param": null, "code": 400}});
    let mock = serve(vec![MockResponse::json(400, body)]).await;
    let a = OpenAiAdapter::new("vllm", "m", &cfg(&mock.base_url)).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let e = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, ModelError::ContextOverflow(_)), "{e:?}");
    assert_eq!(
        a.tier(),
        Tier::Tool,
        "an overflow must not look like a tools rejection"
    );
}

#[tokio::test]
async fn text_tier_repair_request_once() {
    let broken = "```json\n{\"steps\": [{\"id\": \"s1\" \"do\": \"read\", \"path\": \"a\"}]}\n```";
    let mock = serve(vec![
        MockResponse::sse(&text_stream(&[broken])),
        MockResponse::sse(&text_stream(&[&format!("```json\n{READ_CHAIN}\n```")])),
    ])
    .await;
    let mut c = cfg(&mock.base_url);
    c.tier = Some("text".into());
    let a = OpenAiAdapter::new("ollama", "llama3.2:3b", &c).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap();
    assert!(matches!(r.output, ModelOutput::ToolCall { .. }));
    assert_eq!(r.usage.input_tokens, 1000, "usage of both calls is summed");
    let reqs = mock.requests();
    let msgs = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(msgs[msgs.len() - 2]["content"], broken);
    assert!(
        msgs[msgs.len() - 1]["content"]
            .as_str()
            .unwrap()
            .contains("could not be parsed")
    );
}

#[tokio::test]
async fn schema_tier_parses_json_reply_and_non_streaming_body() {
    // A server that ignores `stream: true` and returns one JSON body.
    let body = json!({
        "id": "x", "object": "chat.completion", "model": "m",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": READ_CHAIN}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15, "prompt_cache_hit_tokens": 4}
    });
    let mock = serve(vec![MockResponse::json(200, body)]).await;
    let mut c = cfg(&mock.base_url);
    c.tier = Some("schema".into());
    let a = OpenAiAdapter::new("sglang", "m", &c).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let sink = RecSink::default();
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &sink,
        )
        .await
        .unwrap();
    assert!(matches!(r.output, ModelOutput::ToolCall { ref input, .. } if input["note"] == "look"));
    assert_eq!((r.usage.input_tokens, r.usage.cached_input_tokens), (6, 4));
    assert_eq!(sink.text(), READ_CHAIN);
}

#[tokio::test]
async fn tier_a_text_safety_net_and_malformed_arguments() {
    // A model on tier A that writes the chain as text instead of calling the tool.
    let fenced = format!("```json\n{READ_CHAIN}\n```");
    // And one whose arguments are cut off.
    let cut = &READ_CHAIN[..READ_CHAIN.len() - 3];
    let mock = serve(vec![
        MockResponse::sse(&text_stream(&[&fenced])),
        MockResponse::sse(&tool_call_stream("{\"steps\": oops")),
    ])
    .await;
    let a = OpenAiAdapter::new("vllm", "m", &cfg(&mock.base_url)).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap();
    assert!(
        matches!(r.output, ModelOutput::ToolCall { ref input, .. } if input["steps"][0]["do"] == "read")
    );
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        r.output,
        ModelOutput::ToolCall {
            call_id: "call_Xk2".into(),
            input: Value::String("{\"steps\": oops".into())
        }
    );
    assert!(
        tool_input(cut).is_string(),
        "a step cut mid-way is dropped, leaving nothing to run"
    );
}

#[tokio::test]
async fn mid_stream_error_object() {
    let events = vec![
        chunk(json!({"role": "assistant", "content": "Let me"}), None),
        json!({"error": {"code": 502, "message": "Upstream provider error"}}),
    ];
    let mock = serve(vec![MockResponse::sse(&events)]).await;
    let a = OpenAiAdapter::new("vllm", "m", &cfg(&mock.base_url)).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let e = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, ModelError::Overloaded(_)), "{e:?}");
    assert_eq!(mock.requests().len(), 1, "no retry once text was streamed");
}

#[tokio::test]
async fn missing_key_and_unreachable_server() {
    let c = ProviderConfig {
        api_key_env: Some("PM_TEST_SURELY_UNSET_KEY_8231".into()),
        ..Default::default()
    };
    let a = OpenAiAdapter::new("openai", "gpt-5", &c).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let e = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(e, ModelError::Auth(ref m) if m.contains("PM_TEST_SURELY_UNSET_KEY_8231")),
        "{e:?}"
    );

    // Nothing listens on port 9 (discard) locally.
    let a = OpenAiAdapter::new("ollama", "m", &cfg("http://127.0.0.1:9/v1")).unwrap();
    let e = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, ModelError::Network(_)), "{e:?}");
}
