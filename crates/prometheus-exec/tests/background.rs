//! Background processes: `shell` steps with `background`, `logs`, `stop`.
//! The commands are plain POSIX shell, run through bash (Git Bash on
//! Windows) like every `shell` step.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prometheus_checkpoint::NoopCheckpoints;
use prometheus_exec::Executor;
use prometheus_protocol::{
    AutoApprove, Cancel, Chain, ChainOutcome, ChainReport, ChainRunner, Config, Event, EventSink,
    Expect, ExpectationChecker, Observation, PredicateResult, RunContext, StepStatus,
};

/// `contains` only; enough for these tests.
struct Checker;

#[async_trait]
impl ExpectationChecker for Checker {
    async fn check(&self, e: &Expect, obs: &Observation) -> Vec<PredicateResult> {
        let mut out = Vec::new();
        if let Some(c) = &e.contains {
            for s in c.items() {
                let f = if obs.output.contains(s) {
                    PredicateResult::pass
                } else {
                    PredicateResult::fail
                };
                out.push(f(
                    "contains",
                    format!("contains {s:?}"),
                    format!("no {s:?} in output"),
                ));
            }
        }
        out
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<Event>>);
impl EventSink for Events {
    fn emit(&self, e: Event) {
        self.0.lock().unwrap().push(e);
    }
}

fn executor(ws: &Path) -> Executor {
    Executor::new(
        ws,
        Config::default(),
        Arc::new(Checker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap()
}

fn chain(json: &str) -> Chain {
    serde_json::from_str(json).unwrap()
}

async fn run_with(ex: &Executor, json: &str, cancel: &Cancel) -> ChainReport {
    let events = Events::default();
    ex.run(
        chain(json),
        RunContext {
            chain_id: "c1",
            max_steps: 12,
            events: &events,
            approver: &AutoApprove,
            cancel,
        },
    )
    .await
}

async fn run(ex: &Executor, json: &str) -> ChainReport {
    run_with(ex, json, &Cancel::new()).await
}

fn statuses(r: &ChainReport) -> Vec<StepStatus> {
    r.steps.iter().map(|s| s.status).collect()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A command that appends to `beat.txt` from a child process every 100ms
/// and prints `ready`; the parent shell waits on it.
const HEARTBEAT: &str = "(while true; do echo x >> beat.txt; sleep 0.1; done) & echo ready; wait";

fn beat_len(ws: &Path) -> u64 {
    std::fs::metadata(ws.join("beat.txt"))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Is the heartbeat still running? Checks that `beat.txt` stops growing.
async fn still_beating(ws: &Path) -> bool {
    tokio::time::sleep(Duration::from_millis(600)).await;
    let a = beat_len(ws);
    tokio::time::sleep(Duration::from_millis(800)).await;
    beat_len(ws) > a
}

#[tokio::test]
async fn ready_by_output_pattern() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let r = run(
        &ex,
        r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo booting; sleep 1; echo 'listening on 4321'; sleep 60",
            "background":"srv","ready":{"output":"listening on \\d+","timeout_secs":20}},
            {"id":"s2","do":"logs","name":"srv","expect":{"contains":"listening on 4321"}}]}"#,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Passed, StepStatus::Passed],
        "{}",
        r.model_text
    );
    assert!(
        r.steps[0].duration_ms >= 900,
        "ready too early: {}ms",
        r.steps[0].duration_ms
    );
    let out = r.steps[0].output.as_ref().unwrap();
    assert!(out.shown.contains("listening on 4321"), "{}", out.shown);
    assert_eq!(out.log_path.as_deref(), Some(".prometheus/logs/bg-srv.log"));
    // The clean report says where the process and its log are.
    assert!(
        r.model_text.contains("background `srv` ready after"),
        "{}",
        r.model_text
    );
    // `logs` is an observe step: its output reaches the model.
    assert!(r.model_text.contains("srv: running"), "{}", r.model_text);
    let log = std::fs::read_to_string(dir.path().join(".prometheus/logs/bg-srv.log")).unwrap();
    assert!(
        log.contains("booting") && log.contains("listening on 4321"),
        "{log}"
    );

    let info = ex.processes().list();
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].name, "srv");
    assert_eq!(info[0].exited, None);
    ex.stop_background().await;
    assert!(ex.processes().list().is_empty());
}

#[tokio::test]
async fn ready_by_port_and_url() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let port = free_port();
    // The test plays the server: it starts listening a moment after the
    // process starts, and answers HTTP.
    let server = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        let l = TcpListener::bind(("127.0.0.1", port)).unwrap();
        for s in l.incoming().take(8) {
            let Ok(mut s) = s else { continue };
            let mut buf = [0u8; 512];
            let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let json = format!(
        r#"{{"steps":[{{"id":"s1","do":"shell","cmd":"sleep 60","background":"web",
            "ready":{{"port":{port},"url":"http://localhost:{port}/health","timeout_secs":20}}}}]}}"#
    );
    let r = run(&ex, &json).await;
    assert_eq!(statuses(&r), vec![StepStatus::Passed], "{}", r.model_text);
    assert!(
        r.steps[0].duration_ms >= 600,
        "ready before the port opened"
    );
    assert!(
        r.model_text.contains(&format!("port {port}")),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("answered HTTP 404"),
        "{}",
        r.model_text
    );
    assert_eq!(ex.processes().list()[0].port, Some(port));

    // A port already taken before the start is a surprise, and nothing starts.
    let json = format!(
        r#"{{"steps":[{{"id":"s1","do":"shell","cmd":"sleep 60","background":"other","ready":{{"port":{port}}}}}]}}"#
    );
    let r = run(&ex, &json).await;
    assert_eq!(statuses(&r), vec![StepStatus::Surprised]);
    assert!(r.model_text.contains("already in use"), "{}", r.model_text);
    assert_eq!(ex.processes().list().len(), 1);
    ex.stop_background().await;
    drop(server);
}

#[tokio::test]
async fn early_exit_and_timeout_are_surprises_with_the_log_tail() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let r = run(
        &ex,
        r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo 'Error: missing module foo'; exit 3",
            "background":"srv","ready":{"output":"listening","timeout_secs":20}},
            {"id":"s2","do":"shell","cmd":"echo never"}]}"#,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Surprised, StepStatus::Skipped],
        "{}",
        r.model_text
    );
    assert!(
        r.model_text
            .contains("exited with code 3 before it was ready"),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("Error: missing module foo"),
        "log tail missing: {}",
        r.model_text
    );
    assert!(matches!(r.outcome, ChainOutcome::Surprise { .. }));

    // Without `ready`, a process that ends at once is a surprise too.
    let r = run(
        &ex,
        r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo done","background":"quick"}]}"#,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Surprised],
        "{}",
        r.model_text
    );
    assert!(
        r.model_text
            .contains("exited with code 0 right after it started"),
        "{}",
        r.model_text
    );

    // Readiness that never comes times out, and the process is stopped.
    let r = run(
        &ex,
        r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo waiting; sleep 60","background":"slow",
            "ready":{"output":"never printed","timeout_secs":1}}]}"#,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Surprised],
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("not ready after 1s"),
        "{}",
        r.model_text
    );
    assert!(r.model_text.contains("stopped it"), "{}", r.model_text);
    assert!(r.model_text.contains("waiting"), "{}", r.model_text);
    assert!(ex.processes().list().iter().all(|p| p.name != "slow"));
}

#[tokio::test]
async fn stop_kills_the_whole_tree() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let json = format!(
        r#"{{"steps":[{{"id":"s1","do":"shell","cmd":"{HEARTBEAT}","background":"beat","ready":{{"output":"ready"}}}}]}}"#
    );
    let r = run(&ex, &json).await;
    assert_eq!(statuses(&r), vec![StepStatus::Passed], "{}", r.model_text);
    assert!(still_beating(dir.path()).await, "heartbeat never started");

    let r = run(&ex, r#"{"steps":[{"id":"s1","do":"stop","name":"beat"}]}"#).await;
    assert_eq!(statuses(&r), vec![StepStatus::Passed], "{}", r.model_text);
    assert!(r.model_text.contains("stopped `beat`"), "{}", r.model_text);
    assert!(
        !still_beating(dir.path()).await,
        "a child of the stopped process is still running"
    );
    assert!(ex.processes().list().is_empty());

    // Stopping something unknown is harmless; `logs` of it is a surprise.
    let r = run(&ex, r#"{"steps":[{"id":"s1","do":"stop","name":"beat"}]}"#).await;
    assert_eq!(statuses(&r), vec![StepStatus::Passed]);
    let r = run(&ex, r#"{"steps":[{"id":"s1","do":"logs","name":"beat"}]}"#).await;
    assert_eq!(statuses(&r), vec![StepStatus::Surprised]);
    assert!(
        r.model_text.contains("no background process named `beat`"),
        "{}",
        r.model_text
    );
}

#[tokio::test]
async fn restarting_a_name_stops_the_old_process() {
    let dir = tempfile::tempdir().unwrap();
    let ex = executor(dir.path());
    let json = format!(
        r#"{{"steps":[{{"id":"s1","do":"shell","cmd":"{HEARTBEAT}","background":"app","ready":{{"output":"ready"}}}}]}}"#
    );
    assert_eq!(statuses(&run(&ex, &json).await), vec![StepStatus::Passed]);
    let r = run(
        &ex,
        r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo second; sleep 60","background":"app","ready":"second"},
            {"id":"s2","do":"logs","name":"app","lines":5,"expect":{"contains":"second"}}]}"#,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Passed, StepStatus::Passed],
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("the old one was stopped first"),
        "{}",
        r.model_text
    );
    assert!(
        !still_beating(dir.path()).await,
        "the old process is still running"
    );
    assert_eq!(ex.processes().list().len(), 1);
    ex.stop_background().await;
}

#[tokio::test]
async fn session_end_and_cancel_stop_everything() {
    let dir = tempfile::tempdir().unwrap();
    let ws: PathBuf = dir.path().to_owned();
    let json = format!(
        r#"{{"steps":[{{"id":"s1","do":"shell","cmd":"{HEARTBEAT}","background":"beat","ready":{{"output":"ready"}}}}]}}"#
    );

    // Dropping the executor (the session ends) kills the tree.
    let ex = executor(&ws);
    assert_eq!(statuses(&run(&ex, &json).await), vec![StepStatus::Passed]);
    assert!(still_beating(&ws).await);
    drop(ex);
    assert!(
        !still_beating(&ws).await,
        "background process outlived the session"
    );

    // A cancelled chain stops the background processes too.
    let ex = executor(&ws);
    assert_eq!(statuses(&run(&ex, &json).await), vec![StepStatus::Passed]);
    let cancel = Cancel::new();
    cancel.cancel();
    run_with(
        &ex,
        r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo hi"}]}"#,
        &cancel,
    )
    .await;
    assert!(ex.processes().list().is_empty());
    assert!(
        !still_beating(&ws).await,
        "background process survived cancel"
    );
}

/// The flow the system prompt documents, with a real server process: start
/// it, wait for its port and URL, curl it, read its log, stop it. Needs
/// `node` and `curl` on PATH; skipped otherwise.
#[tokio::test]
async fn real_server_start_curl_logs_stop() {
    let have = |bin: &str| {
        std::process::Command::new(bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !have("node") || !have("curl") {
        eprintln!("skipped: node or curl not on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("server.js"),
        "const http = require('http');\n\
         http.createServer((req, res) => { console.log('GET ' + req.url); res.end('hello from node'); })\n\
           .listen(Number(process.argv[2]), '127.0.0.1', () => console.log('listening'));\n",
    )
    .unwrap();
    let ex = executor(dir.path());
    let port = free_port();
    let json = format!(
        r#"{{"steps":[
        {{"id":"s1","do":"shell","cmd":"node server.js {port}","background":"web",
          "ready":{{"output":"listening","port":{port},"url":"http://127.0.0.1:{port}/","timeout_secs":30}}}},
        {{"id":"s2","do":"shell","cmd":"curl -s http://127.0.0.1:{port}/hi","expect":{{"contains":"hello from node"}}}},
        {{"id":"s3","do":"logs","name":"web","expect":{{"contains":"GET /hi"}}}},
        {{"id":"s4","do":"stop","name":"web"}}]}}"#
    );
    let r = run(&ex, &json).await;
    assert_eq!(
        statuses(&r),
        vec![
            StepStatus::Passed,
            StepStatus::Passed,
            StepStatus::Passed,
            StepStatus::Passed
        ],
        "{}",
        r.model_text
    );
    assert!(r.model_text.contains("stopped `web`"), "{}", r.model_text);
    assert!(ex.processes().list().is_empty());
    // The server is really gone.
    let gone = std::net::TcpStream::connect(("127.0.0.1", port)).is_err();
    assert!(gone, "port {port} still answers after stop");
}
