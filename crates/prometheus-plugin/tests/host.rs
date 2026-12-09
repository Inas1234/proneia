//! Spawns real plugins (the two examples plus a misbehaving Python fixture)
//! through `PluginHost`. Tests that need an interpreter that is not
//! installed print why and pass without running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use prometheus_plugin::{HostOptions, PluginError, PluginHost, PluginNotice, Timeouts};
use prometheus_protocol::chain::{Chain, StepKind};
use prometheus_protocol::config::PluginConfig;
use prometheus_protocol::event::Event;
use prometheus_protocol::expect::Observation;
use prometheus_protocol::extension::{Extension, HookDecision};
use prometheus_protocol::side_effect::SideEffect;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

fn repo() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    // Node cannot load scripts from Windows verbatim (`\\?\`) paths.
    match root.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(plain) => PathBuf::from(plain),
        None => root,
    }
}

fn works(cmd: &str, arg: &str) -> bool {
    Command::new(cmd)
        .arg(arg)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn python() -> Option<&'static str> {
    ["python3", "python"]
        .into_iter()
        .find(|p| works(p, "--version"))
}

fn plugin(name: &str, command: &str, args: &[PathBuf], env: &[(&str, &str)]) -> PluginConfig {
    PluginConfig {
        name: name.into(),
        command: command.into(),
        args: args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>(),
        enabled: true,
    }
}

fn py_lint() -> Option<PluginConfig> {
    let py = python().or_else(|| {
        eprintln!("SKIP: python not found");
        None
    })?;
    Some(plugin(
        "py-lint",
        py,
        &[repo().join("examples/plugins/py-lint/py_lint.py")],
        &[],
    ))
}

fn fixture(name: &str, mode: &str) -> Option<PluginConfig> {
    let py = python()?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fixture_plugin.py");
    Some(plugin(name, py, &[script], &[("FIXTURE_MODE", mode)]))
}

/// ts-guard needs `npm install && npm run build` in its folder (and a built SDK).
fn ts_guard() -> Option<PluginConfig> {
    let dir = repo().join("examples/plugins/ts-guard");
    let entry = dir.join("dist/index.js");
    let sdk = dir.join("node_modules/@prometheus-agent/sdk/dist/index.js");
    if !works("node", "--version") || !entry.is_file() || !sdk.is_file() {
        eprintln!(
            "SKIP: ts-guard not built (run `npm install && npm run build` in sdk/typescript and examples/plugins/ts-guard)"
        );
        return None;
    }
    Some(plugin("ts-guard", "node", &[entry], &[]))
}

fn quick() -> HostOptions {
    HostOptions {
        timeouts: Timeouts {
            handshake: Duration::from_secs(20),
            tool: Duration::from_secs(20),
            ..Timeouts::default()
        },
        ..HostOptions::default()
    }
}

fn obs(kind: StepKind, output: &str, ws: &Path) -> Observation {
    Observation {
        kind,
        output: output.into(),
        exit_code: Some(0),
        applied: None,
        lines_changed: None,
        workspace: ws.to_path_buf(),
        path: None,
        junit_reports: vec![],
    }
}

fn chain(v: Value) -> Chain {
    serde_json::from_value(v).expect("chain")
}

fn args(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

/// Collect notices until one matches `pred` (or the timeout passes).
async fn wait_notice(
    rx: &mut UnboundedReceiver<PluginNotice>,
    seen: &mut Vec<PluginNotice>,
    pred: impl Fn(&PluginNotice) -> bool,
) -> bool {
    if seen.iter().any(&pred) {
        return true;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Ok(Some(n)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        let hit = pred(&n);
        seen.push(n);
        if hit {
            return true;
        }
    }
    false
}

#[tokio::test]
async fn py_lint_handshake_tool_and_command() {
    let Some(cfg) = py_lint() else { return };
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("dirty.py"), "x = 1   \nif True:\n\tpass\n").unwrap();
    std::fs::write(ws.path().join("clean.py"), "x = 1\n").unwrap();
    std::fs::write(ws.path().join("bad.json"), "{\"a\": }\n").unwrap();

    let host = PluginHost::start(&[cfg], ws.path(), quick()).await;
    assert!(host.failed().is_empty(), "{:?}", host.failed());
    let exts = host.extensions();
    assert_eq!(exts.len(), 1);
    let lint = &exts[0];
    assert_eq!(lint.name(), "py-lint");
    let tools = lint.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        (
            tools[0].name.as_str(),
            tools[0].side_effect,
            tools[0].observe
        ),
        ("lint", SideEffect::ReadOnly, true)
    );
    assert!(lint.system_prompt().unwrap().contains("\"do\": \"lint\""));
    assert_eq!(lint.commands(), vec!["lint".to_string()]);
    assert_eq!(host.get("py-lint").unwrap().version(), Some("0.1.0"));

    let out = lint
        .run_tool(
            "lint",
            &args(json!({"paths": ["dirty.py", "bad.json"]})),
            ws.path(),
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(1), "{}", out.output);
    assert!(
        out.output
            .contains("dirty.py:1:6: W291 trailing whitespace"),
        "{}",
        out.output
    );
    assert!(
        out.output.contains("bad.json:1:7: E900 invalid JSON"),
        "{}",
        out.output
    );
    let out = lint
        .run_tool("lint", &args(json!({"path": "clean.py"})), ws.path())
        .await
        .unwrap();
    assert_eq!(
        (out.exit_code, out.output.as_str()),
        (Some(0), "clean: 1 file checked")
    );

    let out = lint.run_command("lint", "clean.py").await.unwrap();
    assert!(out.starts_with("clean"), "{out}");
    assert!(lint.run_tool("nope", &Map::new(), ws.path()).await.is_err());
    // No hooks declared: before_chain is never sent, and steps may start
    // while a chain is still streaming.
    assert!(!lint.rewrites_chains());
    assert_eq!(
        lint.before_chain(&chain(json!({"steps": []}))).await,
        HookDecision::Continue
    );

    host.shutdown().await;
    assert!(!host.plugins()[0].is_alive());
    let log =
        std::fs::read_to_string(ws.path().join(".prometheus/logs/plugins/py-lint.log")).unwrap();
    assert!(log.contains("py-lint ready"), "{log}");
    assert!(log.contains("stopped"), "{log}");
}

#[tokio::test]
async fn ts_guard_blocks_protected_paths_and_checks_json() {
    let Some(cfg) = ts_guard() else { return };
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("config.json"), "{\"ok\": true}").unwrap();
    let mut opts = quick();
    opts.settings.insert(
        "ts-guard".into(),
        json!({"protected": [".env", "secrets/**", "deploy/*.yaml"]}),
    );
    let host = PluginHost::start(&[cfg], ws.path(), opts).await;
    let mut notices = host.take_notices().unwrap();
    let mut seen = Vec::new();
    assert!(host.failed().is_empty(), "{:?}", host.failed());
    let guard = host.extensions().remove(0);
    let info = host.plugins()[0].info();
    assert!(info.fail_closed);
    assert_eq!(
        info.hooks.as_deref(),
        Some(&["before_chain".to_string()][..])
    );
    assert!(guard.rewrites_chains());
    assert_eq!(
        guard
            .predicates()
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["json_valid"]
    );
    assert!(guard.system_prompt().unwrap().contains("deploy/*.yaml"));

    // Blocking hook.
    let bad = chain(json!({"steps": [
        {"id": "s1", "do": "read", "path": "src/main.rs"},
        {"id": "s2", "do": "edit", "path": "config/.env", "find": "A=1", "replace": "A=2", "expect": {"applied": 1}}
    ]}));
    match guard.before_chain(&bad).await {
        HookDecision::Block { reason } => {
            assert!(reason.contains("step s2 edits `config/.env`"), "{reason}")
        }
        other => panic!("expected a block, got {other:?}"),
    }
    let shell = chain(
        json!({"steps": [{"id": "a", "do": "shell", "cmd": "cat secrets/token > out.txt", "expect": {"exit": 0}}]}),
    );
    assert!(matches!(
        guard.before_chain(&shell).await,
        HookDecision::Block { .. }
    ));
    let fine = chain(json!({"steps": [
        {"id": "s1", "do": "edit", "path": "src/main.rs", "find": "a", "replace": "b", "expect": {"applied": 1}},
        {"id": "s2", "do": "write", "path": "deploy/sub/x.yaml", "content": "", "expect": {"file_exists": true}},
        {"id": "s3", "do": "read", "path": ".env"}
    ]}));
    assert_eq!(guard.before_chain(&fine).await, HookDecision::Continue);
    assert!(
        wait_notice(&mut notices, &mut seen, |n| n
            .message
            .contains("blocked a chain"))
        .await,
        "{seen:?}"
    );

    // Predicate.
    let ok = guard
        .check_predicate(
            "json_valid",
            &json!(true),
            &obs(StepKind::Shell, "{\"a\": [1, 2]}", ws.path()),
        )
        .await
        .unwrap();
    assert!(ok.passed, "{ok:?}");
    let bad = guard
        .check_predicate(
            "json_valid",
            &json!(true),
            &obs(StepKind::Shell, "{oops", ws.path()),
        )
        .await
        .unwrap();
    assert!(!bad.passed);
    assert!(bad.got.starts_with("invalid JSON"), "{bad:?}");
    let file = guard
        .check_predicate(
            "json_valid",
            &json!("config.json"),
            &obs(StepKind::Shell, "", ws.path()),
        )
        .await
        .unwrap();
    assert!(file.passed, "{file:?}");
    let mut wrote = obs(StepKind::Write, "", ws.path());
    wrote.path = Some(PathBuf::from("config.json"));
    assert!(
        guard
            .check_predicate("json_valid", &json!(false), &wrote)
            .await
            .map(|r| !r.passed)
            .unwrap()
    );

    assert!(
        guard
            .run_command("guard", "")
            .await
            .unwrap()
            .contains("secrets/**")
    );
    host.shutdown().await;
}

#[tokio::test]
async fn crash_mid_request_disables_only_that_plugin() {
    let (Some(lint), Some(fx)) = (py_lint(), fixture("fixture", "")) else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    let host = PluginHost::start(&[lint, fx], ws.path(), quick()).await;
    let mut notices = host.take_notices().unwrap();
    let mut seen = Vec::new();
    assert_eq!(host.extensions().len(), 2, "{:?}", host.failed());
    let fx = host.get("fixture").unwrap().clone();

    let started = Instant::now();
    let err = fx
        .try_run_tool("crash", &Map::new(), ws.path())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Crashed { .. }), "{err}");
    assert!(err.to_string().contains("exited"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "crash took {:?} to notice",
        started.elapsed()
    );
    assert!(!fx.is_alive());
    assert!(
        wait_notice(&mut notices, &mut seen, |n| n.plugin == "fixture"
            && n.message.contains("plugin disabled"))
        .await,
        "{seen:?}"
    );

    // Later calls fail fast; hooks fail open (fixture is not fail-closed).
    let err = fx
        .try_run_tool("sleep", &Map::new(), ws.path())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Disabled { .. }), "{err}");
    let ext: Arc<dyn Extension> = fx.clone();
    assert_eq!(
        ext.before_chain(&chain(json!({"steps": []}))).await,
        HookDecision::Continue
    );
    ext.on_event(&Event::UserMessage {
        text: "after crash".into(),
    })
    .await;

    // The other plugin is untouched.
    let ok = host
        .get("py-lint")
        .unwrap()
        .try_run_tool("lint", &args(json!({"paths": []})), ws.path())
        .await;
    assert!(ok.is_ok(), "{ok:?}");

    let log =
        std::fs::read_to_string(ws.path().join(".prometheus/logs/plugins/fixture.log")).unwrap();
    assert!(
        log.contains("crashing on purpose"),
        "stderr is captured: {log}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn hung_plugin_times_out_and_is_disabled() {
    let Some(fx) = fixture("fixture", "") else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    let mut opts = quick();
    opts.timeouts.tool = Duration::from_millis(600);
    let host = PluginHost::start(&[fx], ws.path(), opts).await;
    let fx = host.get("fixture").unwrap().clone();
    let started = Instant::now();
    let err = fx
        .try_run_tool("hang", &Map::new(), ws.path())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Timeout { .. }), "{err}");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!fx.is_alive());
    assert!(
        fx.disabled_reason()
            .unwrap()
            .contains("did not answer `run_tool`")
    );
    host.shutdown().await;
}

#[tokio::test]
async fn requests_are_concurrent() {
    let Some(fx) = fixture("fixture", "") else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    let host = PluginHost::start(&[fx], ws.path(), quick()).await;
    let fx = host.get("fixture").unwrap().clone();
    let a = args(json!({"secs": 0.5}));
    let started = Instant::now();
    let (x, y, z) = tokio::join!(
        fx.try_run_tool("sleep", &a, ws.path()),
        fx.try_run_tool("sleep", &a, ws.path()),
        fx.try_run_tool("sleep", &a, ws.path())
    );
    for r in [x, y, z] {
        assert_eq!(r.unwrap().output, "slept");
    }
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "took {:?}",
        started.elapsed()
    );
    host.shutdown().await;
}

#[tokio::test]
async fn clashing_names_are_dropped_in_config_order() {
    let (Some(lint), Some(a), Some(b)) = (py_lint(), fixture("fx-a", ""), fixture("fx-b", ""))
    else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    let dup = lint.clone();
    let host = PluginHost::start(&[lint, a, b, dup], ws.path(), quick()).await;
    let mut notices = host.take_notices().unwrap();
    let mut seen = Vec::new();
    assert_eq!(host.plugins().len(), 3);

    let names = |n: &str| {
        host.get(n)
            .unwrap()
            .tools()
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names("fx-a"), vec!["sleep", "crash", "hang"]);
    assert!(names("fx-b").is_empty());
    let preds = |n: &str| {
        host.get(n)
            .unwrap()
            .predicates()
            .into_iter()
            .map(|p| p.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(preds("fx-a"), vec!["always", "json_valid"]);
    assert!(preds("fx-b").is_empty());
    assert_eq!(host.get("fx-a").unwrap().commands(), vec!["echo"]);
    assert!(host.get("fx-b").unwrap().commands().is_empty());

    for needle in [
        "tool `lint` is already provided by plugin py-lint",
        "tool `read` clashes with a built-in",
        "tool `bad name` has an invalid name",
        "unknown side_effect `sometimes`",
        "predicate `exit` clashes with a built-in",
        "predicate `json_valid` is already provided by plugin fx-a",
        "already configured",
    ] {
        assert!(
            wait_notice(&mut notices, &mut seen, |n| n.message.contains(needle)).await,
            "missing {needle:?} in {seen:?}"
        );
    }
    assert!(prometheus_plugin::find_name_clashes(&host.extensions()).is_empty());
    host.shutdown().await;
}

#[tokio::test]
async fn events_are_filtered_by_subscription() {
    let Some(fx) = fixture("fixture", "") else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    let host = PluginHost::start(&[fx], ws.path(), quick()).await;
    let mut notices = host.take_notices().unwrap();
    let mut seen = Vec::new();
    let ext = host.extensions().remove(0);
    ext.on_event(&Event::TurnStarted { turn: 1 }).await;
    ext.on_event(&Event::UserMessage {
        text: "hello".into(),
    })
    .await;
    assert!(
        wait_notice(&mut notices, &mut seen, |n| n.message
            == "event user_message: hello")
        .await,
        "{seen:?}"
    );
    assert!(!seen.iter().any(|n| n.message.contains("turn_started")));
    assert_eq!(
        seen.last().unwrap().to_event(),
        Event::Notice {
            level: prometheus_protocol::event::NoticeLevel::Info,
            message: "[fixture] event user_message: hello".into()
        }
    );

    // Undeclared hooks: one before_chain call, then cached as unsupported.
    assert!(ext.rewrites_chains(), "unknown until it answers");
    assert_eq!(
        ext.before_chain(&chain(json!({"steps": []}))).await,
        HookDecision::Continue
    );
    assert!(!ext.rewrites_chains(), "method not found: never rewrites");
    assert_eq!(
        ext.before_chain(&chain(json!({"steps": []}))).await,
        HookDecision::Continue
    );
    assert!(host.plugins()[0].is_alive());
    let r = ext
        .check_predicate("always", &json!(true), &obs(StepKind::Read, "", ws.path()))
        .await
        .unwrap();
    assert!(r.passed);
    assert_eq!(ext.run_command("echo", "a b").await.unwrap(), "echo: a b");
    host.shutdown().await;
}

#[tokio::test]
async fn broken_plugins_fail_soft_at_startup() {
    let (Some(no_hs), Some(proto2), Some(junk)) = (
        fixture("no-handshake", "no_handshake"),
        fixture("proto2", "proto2"),
        fixture("junk", "junk"),
    ) else {
        return;
    };
    let missing = plugin("missing", "definitely-not-a-real-binary-xyz", &[], &[]);
    let mut disabled = plugin("off", "definitely-not-a-real-binary-xyz", &[], &[]);
    disabled.enabled = false;
    let ws = tempfile::tempdir().unwrap();
    let host = PluginHost::start(
        &[no_hs, proto2, junk, missing, disabled],
        ws.path(),
        quick(),
    )
    .await;
    let mut notices = host.take_notices().unwrap();
    let mut seen = Vec::new();

    let failed: Vec<_> = host.failed().iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(failed, vec!["no-handshake", "proto2", "missing"]);
    assert!(host.failed()[1].1.contains("speaks protocol 2"));
    assert_eq!(host.plugins().len(), 1);
    assert!(
        wait_notice(&mut notices, &mut seen, |n| n.plugin == "junk"
            && n.message.contains("non-protocol line"))
        .await,
        "{seen:?}"
    );
    assert!(
        wait_notice(&mut notices, &mut seen, |n| n.plugin == "no-handshake"
            && n.message.contains("not loaded"))
        .await
    );
    // A plugin that fails its handshake is reported once, not twice.
    assert_eq!(
        seen.iter().filter(|n| n.plugin == "no-handshake").count(),
        1,
        "{seen:?}"
    );
    let junk = host.get("junk").unwrap();
    assert!(junk.is_alive());
    assert_eq!(junk.try_run_command("echo", "x").await.unwrap(), "echo: x");
    host.shutdown().await;
}

#[tokio::test]
async fn no_plugins_is_fine() {
    let host = PluginHost::start(&[], Path::new("."), HostOptions::default()).await;
    assert!(host.extensions().is_empty());
    host.shutdown().await;
}
