//! End-to-end check of the `claude-oauth` provider against a local server:
//! the stored subscription token must go out as a Bearer header with the
//! Claude Code identity, and never as `x-api-key`.

use std::time::{SystemTime, UNIX_EPOCH};

use prometheus_models::anthropic::build_oauth;
use prometheus_protocol::config::ProviderConfig;
use prometheus_protocol::schema::chain_schema;
use prometheus_protocol::{Message, ModelOutput, ModelRequest, NullSink};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"run_chain\",\"input\":{}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"steps\\\": [{\\\"id\\\": \\\"s1\\\", \\\"do\\\": \\\"read\\\", \\\"path\\\": \\\"a\\\"}]}\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

#[tokio::test]
async fn oauth_token_is_sent_as_bearer_with_claude_code_identity() {
    // A store with a token that is still valid.
    let home = std::env::temp_dir().join(format!("pm-oauth-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&home).unwrap();
    let expires = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3600;
    std::fs::write(
        home.join("auth.json"),
        format!(
            r#"{{"providers":{{"claude-oauth":{{"access":"sk-ant-oat-fake","refresh":"r","expires":{expires}}}}}}}"#
        ),
    )
    .unwrap();
    // Safe: this file is its own test binary, and nothing else reads the env.
    unsafe { std::env::set_var("PROMETHEUS_HOME", &home) };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let (head_end, len) = loop {
            let n = sock.read(&mut tmp).await.unwrap();
            buf.extend_from_slice(&tmp[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                    .unwrap_or(0);
                break (i + 4, len);
            }
        };
        while buf.len() < head_end + len {
            let n = sock.read(&mut tmp).await.unwrap();
            buf.extend_from_slice(&tmp[..n]);
        }
        let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
        let body: Value = serde_json::from_slice(&buf[head_end..head_end + len]).unwrap();
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{SSE}",
            SSE.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.shutdown().await.unwrap();
        (head, body)
    });

    let cfg = ProviderConfig { base_url: Some(format!("http://{addr}/")), ..Default::default() };
    let adapter = build_oauth("claude-opus-5-5", &cfg).unwrap();
    let schema = chain_schema(&[]);
    let log = vec![Message::user("read a")];
    let resp = adapter
        .complete(ModelRequest { system: "SYS", log: &log, chain_schema: &schema, max_output_tokens: 1000 }, &NullSink)
        .await
        .unwrap();

    let (head, body) = server.await.unwrap();
    assert!(head.contains("authorization: bearer sk-ant-oat-fake"), "{head}");
    assert!(!head.contains("x-api-key"), "{head}");
    assert!(head.contains("user-agent: claude-cli/"), "{head}");
    assert!(head.contains("x-app: cli"), "{head}");
    let beta = head.lines().find_map(|l| l.strip_prefix("anthropic-beta:")).unwrap_or("");
    assert!(beta.contains("oauth-2025-04-20") && beta.contains("claude-code-20250219"), "{beta}");
    assert_eq!(
        body["system"][0]["text"],
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
    assert_eq!(body["system"][1]["text"], "SYS");
    assert!(matches!(&resp.output, ModelOutput::ToolCall { call_id, .. } if call_id == "toolu_01"));
    // Not billed per token, but costed at API rates so runs can be compared.
    assert!(resp.usage.cost_usd.is_some_and(|c| c > 0.0), "{:?}", resp.usage);

    std::fs::remove_dir_all(home).unwrap();
}
