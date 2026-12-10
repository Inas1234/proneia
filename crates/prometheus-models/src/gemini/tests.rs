use prometheus_protocol::schema::chain_schema;
use serde_json::json;

use super::*;
use crate::openai::testutil::{MockResponse, RecSink, serve};

fn cfg(base_url: &str) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(base_url.to_string()),
        ..Default::default()
    }
}

fn adapter(model: &str, c: &ProviderConfig) -> GeminiAdapter {
    GeminiAdapter::new(model, c)
        .unwrap()
        .with_api_key("test-key")
}

/// Gemini frames SSE events with CRLF.
fn sse(events: &[Value]) -> MockResponse {
    MockResponse::sse_raw(
        events
            .iter()
            .map(|e| format!("data: {e}\r\n\r\n"))
            .collect(),
    )
}

const SIG: &str = "CiQB0e2Kb7mZ3k0vTq1mE2n+Yt8aXc1QZxP0aJ4lYF9fV8EwzWgKYwHR7YpQ==";

fn chain() -> Value {
    json!({"note": "look", "steps": [{"id": "s1", "do": "read", "path": "src/main.rs", "lines": "1-60"}]})
}

/// What `gemini-2.5-flash` streams for a thought summary plus a function call.
fn function_call_stream() -> Vec<Value> {
    vec![
        json!({
            "candidates": [{"content": {"parts": [{"text": "**Planning the read**\n\nI should open main.rs first.", "thought": true}], "role": "model"}, "index": 0}],
            "usageMetadata": {"promptTokenCount": 1520, "totalTokenCount": 1580, "thoughtsTokenCount": 60},
            "modelVersion": "gemini-2.5-flash", "responseId": "kq0xaPz"
        }),
        json!({
            "candidates": [{"content": {"parts": [{"functionCall": {"name": "run_chain", "args": chain()}, "thoughtSignature": SIG}], "role": "model"}, "finishReason": "STOP", "index": 0}],
            "usageMetadata": {"promptTokenCount": 1520, "candidatesTokenCount": 45, "totalTokenCount": 1625, "cachedContentTokenCount": 1024,
                              "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 1520}],
                              "cacheTokensDetails": [{"modality": "TEXT", "tokenCount": 1024}], "thoughtsTokenCount": 60},
            "modelVersion": "gemini-2.5-flash", "responseId": "kq0xaPz"
        }),
    ]
}

fn text_stream(parts: &[&str]) -> Vec<Value> {
    let n = parts.len();
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut cand = json!({"content": {"parts": [{"text": p}], "role": "model"}, "index": 0});
            if i + 1 == n {
                cand["finishReason"] = json!("STOP");
            }
            json!({"candidates": [cand], "usageMetadata": {"promptTokenCount": 300, "candidatesTokenCount": 20, "totalTokenCount": 320}})
        })
        .collect()
}

fn walk(v: &Value, f: &mut impl FnMut(&Map<String, Value>)) {
    match v {
        Value::Object(m) => {
            f(m);
            m.values().for_each(|c| walk(c, f));
        }
        Value::Array(a) => a.iter().for_each(|c| walk(c, f)),
        _ => {}
    }
}

#[test]
fn sanitizes_chain_schema_for_gemini() {
    let s = sanitize_schema(&chain_schema(&[]));
    walk(&s, &mut |m| {
        for bad in ["additionalProperties", "anyOf", "oneOf", "$schema"] {
            assert!(!m.contains_key(bad), "{bad} left in {m:?}");
        }
        if let Some(t) = m.get("type") {
            let t = t.as_str().unwrap();
            assert_eq!(t, t.to_ascii_uppercase());
        }
    });
    assert_eq!(s["type"], "OBJECT");
    assert_eq!(s["required"], json!(["steps"]));
    let step = &s["properties"]["steps"]["items"];
    assert_eq!(
        step["properties"]["do"]["enum"],
        json!(["read", "shell", "edit", "write", "finish", "logs", "stop"])
    );
    assert_eq!(step["required"], json!(["id", "do"]));
    let expect = &step["properties"]["expect"];
    assert_eq!(expect["properties"]["contains"]["type"], "STRING");
    assert!(
        expect["properties"]["contains"]["description"]
            .as_str()
            .unwrap()
            .ends_with("also accepts an array of strings")
    );
    assert_eq!(expect["properties"]["file_exists"]["type"], "BOOLEAN");
    assert_eq!(
        expect["properties"]["tests"]["properties"]["pass"]["items"]["type"],
        "STRING"
    );
}

#[test]
fn sanitizer_edge_cases() {
    let s = sanitize_schema(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {
            "a": {"type": ["string", "null"], "default": "x", "format": "uri"},
            "b": {"anyOf": [{"type": "null"}, {"type": "integer"}], "description": "count"},
            "c": {"type": "object", "additionalProperties": {"type": "string"}},
            "d": {"const": "fixed"},
            "e": {"$ref": "#/definitions/x"},
            "f": {"allOf": [{"type": "object", "properties": {"x": {"type": "number"}}}, {"description": "merged"}]},
            "g": {"enum": [1, 2]}
        },
        "required": ["a", "c", "zzz"]
    }));
    let p = &s["properties"];
    assert_eq!(p["a"], json!({"type": "STRING", "nullable": true}));
    assert_eq!(
        p["b"],
        json!({"type": "INTEGER", "nullable": true, "description": "count"})
    );
    assert!(
        p.get("c").is_none(),
        "objects without properties are dropped"
    );
    assert_eq!(p["d"], json!({"type": "STRING", "enum": ["fixed"]}));
    assert_eq!(p["e"], json!({}));
    assert_eq!(
        p["f"],
        json!({"type": "OBJECT", "description": "merged", "properties": {"x": {"type": "NUMBER"}}})
    );
    assert_eq!(p["g"], json!({}));
    assert_eq!(s["required"], json!(["a"]));
}

#[test]
fn versions_and_defaults() {
    assert_eq!(version("gemini-2.5-flash"), Some(2.5));
    assert_eq!(version("gemini-3-pro-preview"), Some(3.0));
    assert_eq!(version("gemini-flash-latest"), None);
    assert_eq!(default_context_window("gemini-1.5-pro-002"), 2_097_152);
    assert_eq!(default_context_window("gemini-2.5-pro"), 1_048_576);
    let a = adapter("models/gemini-2.5-pro", &ProviderConfig::default());
    assert_eq!(
        (a.id(), a.tier()),
        ("gemini:gemini-2.5-pro".to_string(), Tier::Tool)
    );
}

fn sample_log() -> Vec<Message> {
    vec![
        Message::user("Fix the bug"),
        Message::assistant("Reading first."),
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: Some("call_x".into()),
                input: chain(),
            },
        },
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: Some("call_x".into()),
                text: "chain c1: 1/1".into(),
                is_error: false,
                images: Vec::new(),
            },
        },
        Message::user("now run the tests"),
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: None,
                input: json!({"steps": []}),
            },
        },
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: None,
                text: "empty chain".into(),
                is_error: true,
                images: Vec::new(),
            },
        },
    ]
}

#[test]
fn tier_a_body_and_content_mapping() {
    let a = adapter("gemini-3-pro-preview", &ProviderConfig::default());
    let schema = chain_schema(&[]);
    let log = sample_log();
    let b = a.request_body(
        &ModelRequest {
            system: "SYS",
            log: &log,
            chain_schema: &schema,
            max_output_tokens: 2048,
        },
        Tier::Tool,
    );
    assert_eq!(b["systemInstruction"], json!({"parts": [{"text": "SYS"}]}));
    assert_eq!(
        b["tools"][0]["functionDeclarations"][0]["name"],
        "run_chain"
    );
    assert_eq!(
        b["tools"][0]["functionDeclarations"][0]["parameters"],
        sanitize_schema(&schema)
    );
    assert_eq!(b["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
    assert_eq!(b["generationConfig"]["maxOutputTokens"], 2048);
    assert_eq!(
        b["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );
    let c = b["contents"].as_array().unwrap();
    assert_eq!(
        c[0],
        json!({"role": "user", "parts": [{"text": "Fix the bug"}]})
    );
    // Prose and the call share one model turn; an unseen call gets the placeholder signature, no id.
    assert_eq!(c[1]["role"], "model");
    assert_eq!(c[1]["parts"][0], json!({"text": "Reading first."}));
    assert_eq!(
        c[1]["parts"][1],
        json!({"functionCall": {"name": "run_chain", "args": chain()}, "thoughtSignature": DUMMY_SIGNATURE})
    );
    // The function response and the next user text share one user turn.
    assert_eq!(
        c[2]["parts"][0],
        json!({"functionResponse": {"name": "run_chain", "response": {"result": "chain c1: 1/1"}}})
    );
    assert_eq!(c[2]["parts"][1], json!({"text": "now run the tests"}));
    assert_eq!(
        c[4]["parts"][0]["functionResponse"]["response"],
        json!({"error": "empty chain"})
    );
    assert_eq!(c.len(), 5);

    // Older models get no placeholder and no thinking config.
    let old = adapter("gemini-2.0-flash", &ProviderConfig::default());
    let b = old.request_body(
        &ModelRequest {
            system: "SYS",
            log: &log,
            chain_schema: &schema,
            max_output_tokens: 10,
        },
        Tier::Tool,
    );
    assert!(
        b["contents"][1]["parts"][1]
            .get("thoughtSignature")
            .is_none()
    );
    assert!(b["generationConfig"].get("thinkingConfig").is_none());
}

#[test]
fn tier_b_and_c_bodies() {
    let a = adapter("gemini-2.5-flash", &ProviderConfig::default());
    let schema = chain_schema(&[]);
    let log = sample_log();
    let req = ModelRequest {
        system: "SYS",
        log: &log,
        chain_schema: &schema,
        max_output_tokens: 10,
    };
    let b = a.request_body(&req, Tier::Schema);
    assert!(b.get("tools").is_none());
    assert_eq!(
        b["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(b["generationConfig"]["responseSchema"]["type"], "OBJECT");
    let c = a.request_body(&req, Tier::Text);
    assert!(
        c["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("```json")
    );
    let contents = c["contents"].as_array().unwrap();
    assert!(
        contents[1]["parts"][1]["text"]
            .as_str()
            .unwrap()
            .starts_with("```json\n")
    );
    assert_eq!(contents[2]["parts"][0], json!({"text": "chain c1: 1/1"}));
    walk(&c["contents"], &mut |m| {
        assert!(!m.contains_key("functionCall") && !m.contains_key("functionResponse"))
    });
}

#[tokio::test]
async fn streams_function_call_with_signature_and_cached_usage() {
    let mock = serve(vec![
        sse(&function_call_stream()),
        sse(&text_stream(&["All ", "done."])),
    ])
    .await;
    let a = adapter("gemini-2.5-flash", &cfg(&mock.base_url));
    let schema = chain_schema(&[]);
    let sink = RecSink::default();
    let mut log = vec![Message::user("look at main")];
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 1024,
            },
            &sink,
        )
        .await
        .unwrap();
    let ModelOutput::ToolCall { call_id, input } = r.output else {
        panic!("{:?}", r.output)
    };
    assert!(call_id.starts_with("pmg_"));
    assert_eq!(input, chain());
    assert_eq!(
        sink.thinking(),
        "**Planning the read**\n\nI should open main.rs first."
    );
    assert_eq!(sink.text(), "");
    assert_eq!(
        (
            r.usage.input_tokens,
            r.usage.cached_input_tokens,
            r.usage.output_tokens
        ),
        (496, 1024, 105)
    );
    assert_eq!(r.stop_reason.as_deref(), Some("STOP"));

    // The next request sends the call back with its real signature.
    log.push(Message {
        role: Role::Assistant,
        content: MessageContent::ChainCall {
            call_id: Some(call_id),
            input,
        },
    });
    log.push(Message {
        role: Role::User,
        content: MessageContent::ChainResult {
            call_id: None,
            text: "ok".into(),
            is_error: false,
            images: Vec::new(),
        },
    });
    let r = a
        .complete(
            ModelRequest {
                system: "S",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 1024,
            },
            &sink,
        )
        .await
        .unwrap();
    assert_eq!(
        r.output,
        ModelOutput::Text {
            text: "All done.".into()
        }
    );

    let reqs = mock.requests();
    assert_eq!(
        reqs[0].request_line,
        "POST /models/gemini-2.5-flash:streamGenerateContent?alt=sse HTTP/1.1"
    );
    assert_eq!(reqs[0].header("x-goog-api-key"), Some("test-key"));
    let part = &reqs[1].body["contents"][1]["parts"][0];
    assert_eq!(part["thoughtSignature"], SIG);
    assert!(
        part["functionCall"].get("id").is_none(),
        "synthesized ids are not sent"
    );
}

#[tokio::test]
async fn resource_exhausted_retry_delay_then_success() {
    let limited = MockResponse::json(
        429,
        json!({"error": {"code": 429, "message": "Resource has been exhausted (e.g. check quota).", "status": "RESOURCE_EXHAUSTED",
        "details": [{"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0s"}]}}),
    );
    let mock = serve(vec![limited, sse(&function_call_stream())]).await;
    let a = adapter("gemini-2.5-flash", &cfg(&mock.base_url));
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
async fn gemma_inlines_system_and_drops_to_text_chains() {
    let reject = MockResponse::json(
        400,
        json!({"error": {"code": 400, "message": "Function calling is not enabled for models/gemma-3-27b-it", "status": "INVALID_ARGUMENT"}}),
    );
    let fenced = format!("```json\n{}\n```", chain());
    let mock = serve(vec![reject, sse(&text_stream(&["Sure.\n", &fenced]))]).await;
    let a = adapter("gemma-3-27b-it", &cfg(&mock.base_url));
    let schema = chain_schema(&[]);
    let log = vec![Message::user("look")];
    let r = a
        .complete(
            ModelRequest {
                system: "SYS",
                log: &log,
                chain_schema: &schema,
                max_output_tokens: 64,
            },
            &RecSink::default(),
        )
        .await
        .unwrap();
    assert!(matches!(r.output, ModelOutput::ToolCall { ref input, .. } if *input == chain()));
    assert_eq!(a.tier(), Tier::Text);
    let reqs = mock.requests();
    assert!(reqs[0].body.get("systemInstruction").is_none());
    let first = &reqs[1].body["contents"][0];
    assert!(
        first["parts"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("<instructions>\nSYS")
    );
    assert_eq!(first["parts"][1]["text"], "look");
    assert!(reqs[1].body.get("tools").is_none());
}

#[tokio::test]
async fn malformed_call_safety_block_overflow_and_missing_key() {
    let malformed = json!({"candidates": [{"content": {"parts": [], "role": "model"}, "finishReason": "MALFORMED_FUNCTION_CALL", "finishMessage": "Malformed function call: run_chain(steps=[...", "index": 0}]});
    let blocked =
        json!({"candidates": [{"finishReason": "SAFETY", "index": 0, "safetyRatings": []}]});
    let overflow = MockResponse::json(
        400,
        json!({"error": {"code": 400, "message": "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).", "status": "INVALID_ARGUMENT"}}),
    );
    let mock = serve(vec![sse(&[malformed]), sse(&[blocked]), overflow]).await;
    let a = adapter("gemini-2.5-pro", &cfg(&mock.base_url));
    let schema = chain_schema(&[]);
    let log = vec![Message::user("x")];
    let req = || ModelRequest {
        system: "S",
        log: &log,
        chain_schema: &schema,
        max_output_tokens: 64,
    };

    let r = a.complete(req(), &RecSink::default()).await.unwrap();
    assert!(
        matches!(r.output, ModelOutput::ToolCall { ref input, .. } if input.as_str().unwrap().starts_with("Malformed function call"))
    );
    let e = a.complete(req(), &RecSink::default()).await.unwrap_err();
    assert!(
        matches!(e, ModelError::BadResponse(ref m) if m.contains("SAFETY")),
        "{e:?}"
    );
    let e = a.complete(req(), &RecSink::default()).await.unwrap_err();
    assert!(matches!(e, ModelError::ContextOverflow(_)), "{e:?}");
    assert_eq!(a.tier(), Tier::Tool);

    let c = ProviderConfig {
        api_key_env: Some("PM_TEST_SURELY_UNSET_GEMINI_KEY".into()),
        ..cfg(&mock.base_url)
    };
    let e = GeminiAdapter::new("gemini-2.5-pro", &c)
        .unwrap()
        .complete(req(), &RecSink::default())
        .await
        .unwrap_err();
    assert!(
        matches!(e, ModelError::Auth(ref m) if m.contains("PM_TEST_SURELY_UNSET_GEMINI_KEY")),
        "{e:?}"
    );
}

fn image_log() -> Vec<Message> {
    vec![
        Message::user("build the page"),
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: None,
                input: chain(),
            },
        },
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: None,
                text: "chain c1: 1/1".into(),
                is_error: false,
                images: vec![Image {
                    media_type: "image/jpeg".into(),
                    data: "/9j/AAA=".into(),
                    width: 1280,
                    height: 800,
                    path: Some(".prometheus/screenshots/shot-1.png".into()),
                }],
            },
        },
    ]
}

#[test]
fn images_ride_in_the_function_response_turn() {
    let schema = chain_schema(&[]);
    let log = image_log();
    let req = ModelRequest { system: "S", log: &log, chain_schema: &schema, max_output_tokens: 100 };
    let b = adapter("gemini-3-pro-preview", &ProviderConfig::default()).request_body(&req, Tier::Tool);
    let c = b["contents"].as_array().unwrap();
    assert_eq!(c[2]["role"], "user");
    assert_eq!(
        c[2]["parts"][0],
        json!({"functionResponse": {"name": "run_chain", "response": {"result": "chain c1: 1/1"}}})
    );
    assert_eq!(c[2]["parts"][1], json!({"inlineData": {"mimeType": "image/jpeg", "data": "/9j/AAA="}}));

    // Turned off: a note with the path instead.
    let off = ProviderConfig { images: Some(false), ..Default::default() };
    let b = adapter("gemini-3-pro-preview", &off).request_body(&req, Tier::Tool);
    let parts = b["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert!(
        parts[0]["functionResponse"]["response"]["result"]
            .as_str()
            .unwrap()
            .ends_with("saved at .prometheus/screenshots/shot-1.png]")
    );
}
