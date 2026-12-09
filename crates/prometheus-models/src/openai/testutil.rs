//! Test helpers: a scripted one-response-per-connection HTTP server and a
//! recording stream sink. Shared by the OpenAI and Gemini adapter tests.

use std::sync::{Arc, Mutex};

use prometheus_protocol::StreamSink;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub(crate) struct MockResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl MockResponse {
    /// An SSE response with one `data:` event per JSON value.
    pub fn sse(events: &[Value]) -> Self {
        let mut body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        body.push_str("data: [DONE]\n\n");
        Self::sse_raw(body)
    }

    pub fn sse_raw(body: String) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "text/event-stream".into())],
            body,
        }
    }

    pub fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string(),
        }
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub request_line: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub(crate) struct Mock {
    pub base_url: String,
    pub requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Mock {
    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

/// Serves `responses` in order, one per connection, then stops accepting.
pub(crate) async fn serve(responses: Vec<MockResponse>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let rec = requests.clone();
    tokio::spawn(async move {
        for resp in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default().to_string();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .collect();
            let len: usize = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
            rec.lock().unwrap().push(Recorded {
                request_line,
                headers,
                body,
            });

            let mut out = format!(
                "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status,
                resp.body.len()
            );
            for (k, v) in &resp.headers {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            sock.write_all(out.as_bytes()).await.unwrap();
            // Small writes so the client sees a real stream of chunks.
            for chunk in resp.body.as_bytes().chunks(64) {
                sock.write_all(chunk).await.unwrap();
                sock.flush().await.unwrap();
            }
            let _ = sock.shutdown().await;
        }
    });
    Mock {
        base_url: format!("http://{addr}"),
        requests,
    }
}

#[derive(Default)]
pub(crate) struct RecSink {
    pub text: Mutex<String>,
    pub thinking: Mutex<String>,
}

impl RecSink {
    pub fn text(&self) -> String {
        self.text.lock().unwrap().clone()
    }
    pub fn thinking(&self) -> String {
        self.thinking.lock().unwrap().clone()
    }
}

impl StreamSink for RecSink {
    fn text_delta(&self, t: &str) {
        self.text.lock().unwrap().push_str(t);
    }
    fn thinking_delta(&self, t: &str) {
        self.thinking.lock().unwrap().push_str(t);
    }
}
