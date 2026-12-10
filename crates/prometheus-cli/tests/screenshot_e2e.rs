//! A chain writes a page and screenshots it through the real executor and a
//! real headless browser; the model's next request carries the image.
//!
//! Needs Chrome, Chromium, Edge or Brave:
//! `cargo test -p prometheus-cli --test screenshot_e2e -- --ignored`.
//! Set `PROMETHEUS_TEST_SHOT_DIR` to keep the image the model received.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use prometheus_browser::ScreenshotTool;
use prometheus_core::{AgentBuilder, RunOutcome};
use prometheus_exec::Executor;
use prometheus_expect::BuiltinChecker;
use prometheus_protocol::config::{BrowserConfig, PermissionMode};
use prometheus_protocol::{
    AutoApprove, Cancel, Config, Event, Extension, Image, Message, MessageContent, ModelAdapter,
    ModelError, ModelOutput, ModelRequest, ModelResponse, StreamSink, Tier, Usage,
};
use serde_json::{Value, json};

struct Scripted {
    replies: Mutex<Vec<Value>>,
    logs: Mutex<Vec<Vec<Message>>>,
    systems: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelAdapter for Scripted {
    fn id(&self) -> String {
        "scripted:shot".into()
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
        self.logs.lock().unwrap().push(req.log.to_vec());
        self.systems.lock().unwrap().push(req.system.to_owned());
        let mut r = self.replies.lock().unwrap();
        let n = r.len();
        let input = r.remove(0);
        Ok(ModelResponse {
            output: ModelOutput::ToolCall {
                call_id: format!("call{n}"),
                input,
            },
            usage: Usage::default(),
            stop_reason: Some("tool_use".into()),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_chain_screenshots_a_local_file_and_the_model_sees_it() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    let home = tempfile::tempdir().unwrap();
    let page = "<!doctype html><title>Ember</title>\
        <body style='margin:0;font:48px sans-serif;background:#1d1410;color:#ffb347'>\
        <h1 style='padding:40px'>Prometheus sees this</h1></body>";
    let model = Arc::new(Scripted {
        replies: Mutex::new(vec![
            json!({"note": "build and look", "steps": [
                {"id": "s1", "do": "write", "path": "index.html", "content": page},
                {"id": "s2", "do": "screenshot", "path": "index.html", "width": 1024, "height": 640,
                 "expect": {"contains": ["console errors: 0", "failed requests: 0", "title: \"Ember\""]}}
            ]}),
            json!({"steps": [{"id": "s1", "do": "finish", "summary": "page renders"}]}),
        ]),
        logs: Mutex::new(Vec::new()),
        systems: Mutex::new(Vec::new()),
    });

    let mut config = Config::default();
    config.safety.mode = PermissionMode::Autonomous;
    let tool = Arc::new(ScreenshotTool::new(&BrowserConfig::default()));
    let browser = tool
        .browser()
        .expect("a Chromium-based browser")
        .to_path_buf();
    let checkpoints = Arc::new(prometheus_checkpoint::GitCheckpoints::new(&ws));
    let executor = Arc::new(
        Executor::new(
            &ws,
            config.clone(),
            Arc::new(BuiltinChecker::new()),
            checkpoints.clone(),
            vec![tool.clone() as Arc<dyn Extension>],
        )
        .unwrap(),
    );
    let mut agent = AgentBuilder::new(config, model.clone(), executor)
        .workspace(&ws)
        .checkpoints(checkpoints)
        .extension(tool as Arc<dyn Extension>)
        .home(Some(home.path().to_path_buf()))
        .build()
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::<Event>::new()));
    let sink = {
        let events = events.clone();
        move |e: Event| events.lock().unwrap().push(e)
    };
    let outcome = agent
        .run("build a landing page", &sink, &AutoApprove, &Cancel::new())
        .await
        .unwrap();
    assert!(
        matches!(outcome, RunOutcome::Finished { .. }),
        "{outcome:?}"
    );

    let system = &model.systems.lock().unwrap()[0];
    assert!(
        system.contains("| `screenshot` |"),
        "the step is in the prompt"
    );
    assert!(system.contains(&browser.display().to_string()));

    let logs = model.logs.lock().unwrap();
    let MessageContent::ChainResult {
        text,
        images,
        is_error,
        ..
    } = &logs[1][2].content
    else {
        panic!("{:?}", logs[1]);
    };
    println!("browser: {}\n{text}", browser.display());
    assert!(!is_error, "{text}");
    assert!(
        text.contains("console errors: 0") && text.contains("saved: .prometheus/screenshots/shot-"),
        "{text}"
    );
    assert_eq!(images.len(), 1);
    let Image {
        media_type,
        data,
        width,
        height,
        path,
    } = &images[0];
    assert_eq!(
        (media_type.as_str(), *width, *height),
        ("image/jpeg", 1024, 640)
    );
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    assert!(jpeg.len() < 300_000, "{} bytes", jpeg.len());
    let saved = ws.join(path.as_deref().unwrap());
    assert!(saved.is_file());
    if let Some(dir) = std::env::var_os("PROMETHEUS_TEST_SHOT_DIR") {
        std::fs::write(std::path::Path::new(&dir).join("model.jpg"), &jpeg).unwrap();
        std::fs::copy(&saved, std::path::Path::new(&dir).join("saved.png")).unwrap();
    }
}
