use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use prometheus_checkpoint::{GitCheckpoints, NoopCheckpoints};
use prometheus_exec::Executor;
use prometheus_protocol::config::PermissionMode;
use prometheus_protocol::{
    Approver, AutoApprove, Cancel, Chain, ChainOutcome, ChainReport, ChainRunner,
    CheckpointBackend, Config, Event, EventSink, Expect, ExpectationChecker, Extension, FileExists,
    HookDecision, Observation, PredicateResult, PredicateSpec, RunContext, SideEffect, StepStatus,
    ToolOutput, ToolSpec,
};
use serde_json::{Map, Value};

/// A minimal stand-in for prometheus-expect's BuiltinChecker.
struct MockChecker;

#[async_trait]
impl ExpectationChecker for MockChecker {
    async fn check(&self, e: &Expect, obs: &Observation) -> Vec<PredicateResult> {
        let mut out = Vec::new();
        let code = obs
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "none".into());
        if let Some(x) = e.exit {
            let r = if obs.exit_code == Some(x) {
                PredicateResult::pass
            } else {
                PredicateResult::fail
            };
            out.push(r("exit", format!("exit {x}"), format!("exit {code}")));
        }
        if e.exit_nonzero == Some(true) {
            let ok = obs.exit_code.is_some_and(|c| c != 0);
            out.push(if ok {
                PredicateResult::pass
            } else {
                PredicateResult::fail
            }(
                "exit_nonzero", "exit nonzero", format!("exit {code}")
            ));
        }
        if let Some(c) = &e.contains {
            for s in c.items() {
                let ok = obs.output.contains(s);
                out.push(if ok {
                    PredicateResult::pass
                } else {
                    PredicateResult::fail
                }(
                    "contains",
                    format!("contains {s:?}"),
                    format!("no {s:?} in output"),
                ));
            }
        }
        if let Some(c) = &e.not_contains {
            for s in c.items() {
                let ok = !obs.output.contains(s);
                out.push(if ok {
                    PredicateResult::pass
                } else {
                    PredicateResult::fail
                }(
                    "not_contains",
                    format!("not_contains {s:?}"),
                    format!("found {s:?}"),
                ));
            }
        }
        if let Some(a) = e.applied {
            let got = obs.applied.unwrap_or(0);
            out.push(if got == a {
                PredicateResult::pass
            } else {
                PredicateResult::fail
            }(
                "applied",
                format!("applied {a}"),
                format!("applied {got}"),
            ));
        }
        match &e.file_exists {
            Some(FileExists::Flag(want)) => {
                let exists = obs.path.as_ref().is_some_and(|p| p.exists());
                out.push(if exists == *want {
                    PredicateResult::pass
                } else {
                    PredicateResult::fail
                }(
                    "file_exists",
                    format!("file_exists {want}"),
                    format!("file_exists {exists}"),
                ));
            }
            Some(FileExists::Path(p)) => {
                let exists = obs.workspace.join(p).exists();
                out.push(if exists {
                    PredicateResult::pass
                } else {
                    PredicateResult::fail
                }(
                    "file_exists", format!("file_exists {p}"), "missing"
                ));
            }
            None => {}
        }
        if let Some(m) = e.max_lines_changed {
            let got = obs.lines_changed.unwrap_or(0);
            out.push(if got <= m {
                PredicateResult::pass
            } else {
                PredicateResult::fail
            }(
                "max_lines_changed",
                format!("max_lines_changed {m}"),
                format!("{got} lines changed"),
            ));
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
impl Events {
    fn names(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|e| {
                serde_json::to_value(e).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }
    fn deltas(&self, step: &str) -> String {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::StepOutputDelta { step_id, text, .. } if step_id == step => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    }
}

struct Deny(Mutex<Vec<String>>);
#[async_trait]
impl Approver for Deny {
    async fn approve(&self, _: &str, _: &Chain, reason: &str) -> bool {
        self.0.lock().unwrap().push(reason.to_owned());
        false
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(p: &Path, s: &str) {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(p, s).unwrap();
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q"]);
    write(&d.path().join("src/a.txt"), "hello world\n");
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-qm", "init"]);
    d
}

fn config() -> Config {
    let mut c = Config::default();
    c.safety.mode = PermissionMode::Autonomous;
    c
}

fn executor(ws: &Path, config: Config, extensions: Vec<Arc<dyn Extension>>) -> Executor {
    let ck: Arc<dyn CheckpointBackend> = Arc::new(GitCheckpoints::new(ws));
    Executor::new(ws, config, Arc::new(MockChecker), ck, extensions).unwrap()
}

fn chain(json: &str) -> Chain {
    serde_json::from_str(json).unwrap()
}

async fn run(ex: &Executor, c: Chain, events: &Events) -> ChainReport {
    run_with(ex, c, events, &AutoApprove, &Cancel::new()).await
}

async fn run_with(
    ex: &Executor,
    c: Chain,
    events: &Events,
    approver: &dyn Approver,
    cancel: &Cancel,
) -> ChainReport {
    ex.run(
        c,
        RunContext {
            chain_id: "c1",
            max_steps: 12,
            events,
            approver,
            cancel,
        },
    )
    .await
}

fn statuses(r: &ChainReport) -> Vec<StepStatus> {
    r.steps.iter().map(|s| s.status).collect()
}

#[tokio::test]
async fn clean_chain_runs_without_surprise() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let r = run(
        &ex,
        chain(
            r#"{"note":"n","steps":[
            {"id":"s1","do":"edit","path":"src/a.txt","find":"hello","replace":"goodbye","expect":{"applied":1}},
            {"id":"s2","do":"shell","cmd":"cat src/a.txt","expect":{"exit":0,"contains":"goodbye"}},
            {"id":"s3","do":"read","path":"src/a.txt"}]}"#,
        ),
        &ev,
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Passed, StepStatus::Passed, StepStatus::Observed]
    );
    assert_eq!(read(&p.join("src/a.txt")), "goodbye world\n");
    let lines: Vec<&str> = r.model_text.lines().collect();
    assert_eq!(
        lines[0],
        "chain c1: 3/3 steps as expected (edit s1, shell s2, read s3)"
    );
    assert_eq!(lines[1], "--- s3 read src/a.txt ---");
    assert_eq!(lines[2], "1\tgoodbye world");
    assert!(r.steps[0].checkpoint.is_some());
    assert!(
        r.steps[1].checkpoint.is_none(),
        "read-only shell steps are not checkpointed"
    );
    assert_eq!(ev.deltas("s2"), "goodbye world\n");
    let names = ev.names();
    for n in [
        "step_started",
        "checkpointed",
        "step_output_delta",
        "step_finished",
        "chain_finished",
    ] {
        assert!(names.contains(&n.to_owned()), "missing {n} in {names:?}");
    }
    assert_eq!(names.last().unwrap(), "chain_finished");
    assert!(
        r.steps[1].output.as_ref().unwrap().log_path.as_deref()
            == Some(".prometheus/logs/c1-s2.log")
    );
    // Logs ignore themselves.
    assert!(!git(p, &["status", "--porcelain"]).contains(".prometheus"));
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn surprise_restores_before_failed_step_and_keeps_earlier_steps() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[
            {"id":"s1","do":"edit","path":"src/a.txt","find":"hello","replace":"goodbye","expect":{"applied":1}},
            {"id":"s2","do":"write","path":"new/b.txt","content":"b\n","expect":{"file_exists":true}},
            {"id":"s3","do":"shell","cmd":"echo broken >> src/a.txt && echo oops && exit 3","expect":{"exit":0}},
            {"id":"s4","do":"shell","cmd":"echo never","expect":{"exit":0}}]}"#,
        ),
        &ev,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![
            StepStatus::Passed,
            StepStatus::Passed,
            StepStatus::Surprised,
            StepStatus::Skipped
        ]
    );
    assert_eq!(
        r.outcome,
        ChainOutcome::Surprise {
            step_id: "s3".into(),
            workspace: "restored to before s3 (s1 edit, s2 write kept)".into()
        }
    );
    assert_eq!(read(&p.join("src/a.txt")), "goodbye world\n");
    assert_eq!(read(&p.join("new/b.txt")), "b\n");
    let expected = "SURPRISE in chain c1 at s3 (shell: echo broken >> src/a.txt && echo oops && exit 3)\n\
                    expected: exit 0\n\
                    got:      exit 3\n\
                    output:\n  oops\n\
                    workspace: restored to before s3 (s1 edit, s2 write kept)\n\
                    not run: s4";
    assert_eq!(r.model_text, expected);
    let names = ev.names();
    assert!(names.contains(&"surprise".to_owned()) && names.contains(&"rolled_back".to_owned()));
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn atomic_chain_rolls_back_to_chain_start() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let r = run(
        &ex,
        chain(
            r#"{"atomic":true,"steps":[
            {"id":"s0","do":"read","path":"src/a.txt"},
            {"id":"s1","do":"edit","path":"src/a.txt","find":"hello","replace":"goodbye","expect":{"applied":1}},
            {"id":"s2","do":"write","path":"new/b.txt","content":"b\n","expect":{"file_exists":true}},
            {"id":"s3","do":"shell","cmd":"grep -q nothing-here src/a.txt","expect":{"exit":0}},
            {"id":"s4","do":"shell","cmd":"echo never","expect":{"exit":0}}]}"#,
        ),
        &ev,
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![
            StepStatus::Observed,
            StepStatus::RolledBack,
            StepStatus::RolledBack,
            StepStatus::Surprised,
            StepStatus::Skipped
        ]
    );
    assert_eq!(read(&p.join("src/a.txt")), "hello world\n");
    assert!(!p.join("new").exists());
    assert!(
        r.model_text
            .contains("workspace: restored to chain start (s1 edit, s2 write rolled back)"),
        "{}",
        r.model_text
    );
    // The read before the surprise is still returned.
    assert!(
        r.model_text
            .contains("--- s0 read src/a.txt ---\n1\thello world"),
        "{}",
        r.model_text
    );
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn rejected_chain_runs_nothing() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    let ev = Events::default();
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"edit","path":"src/a.txt","find":"hello","replace":"x"}]}"#),
        &ev,
    )
    .await;
    let ChainOutcome::Rejected { errors } = &r.outcome else {
        panic!("{:?}", r.outcome)
    };
    assert!(errors[0].contains("needs an `expect`"));
    assert!(
        r.model_text
            .starts_with("chain c1 rejected; nothing ran:\n- step s1")
    );
    assert_eq!(read(&p.join("src/a.txt")), "hello world\n");
    assert_eq!(ev.names(), vec!["chain_rejected", "chain_finished"]);
    assert_eq!(statuses(&r), vec![StepStatus::Skipped]);
}

#[tokio::test]
async fn irreversible_steps_must_run_alone_and_need_approval() {
    let d = repo();
    let p = d.path();
    let mut cfg = config();
    cfg.safety.mode = PermissionMode::AskIrreversible;
    let ex = executor(p, cfg, vec![]);
    let ev = Events::default();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"shell","cmd":"ls","expect":{"exit":0}},
                       {"id":"s2","do":"shell","cmd":"git push origin main","expect":{"exit":0}}]}"#,
        ),
        &ev,
    )
    .await;
    let ChainOutcome::Rejected { errors } = &r.outcome else {
        panic!("{:?}", r.outcome)
    };
    assert!(errors.iter().any(|e| e.contains("irreversible")));

    let deny = Deny(Mutex::new(Vec::new()));
    let ev = Events::default();
    let r = run_with(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"git push origin main","expect":{"exit":0}}]}"#),
        &ev,
        &deny,
        &Cancel::new(),
    )
    .await;
    let ChainOutcome::Declined { reason } = &r.outcome else {
        panic!("{:?}", r.outcome)
    };
    assert!(
        reason.contains("irreversible: s1 shell git push origin main"),
        "{reason}"
    );
    assert_eq!(deny.0.lock().unwrap().len(), 1);
    assert_eq!(
        ev.names(),
        vec!["approval_requested", "approval_resolved", "chain_finished"]
    );
    assert!(
        r.model_text
            .starts_with("chain c1 not run: the user declined it")
    );

    // Reversible chains are not asked about in ask-irreversible mode.
    let ev = Events::default();
    let r = run_with(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"write","path":"x.txt","content":"x","expect":{"file_exists":true}}]}"#),
        &ev,
        &deny,
        &Cancel::new(),
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean);
    assert_eq!(deny.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ask_mutating_mode_asks_for_edits() {
    let d = repo();
    let mut cfg = config();
    cfg.safety.mode = PermissionMode::AskMutating;
    let ex = executor(d.path(), cfg, vec![]);
    let deny = Deny(Mutex::new(Vec::new()));
    let ev = Events::default();
    let ro = chain(r#"{"steps":[{"id":"s1","do":"read","path":"src/a.txt"}]}"#);
    assert_eq!(
        run_with(&ex, ro, &ev, &deny, &Cancel::new()).await.outcome,
        ChainOutcome::Clean
    );
    let w = chain(
        r#"{"steps":[{"id":"s1","do":"write","path":"x.txt","content":"x","expect":{"file_exists":true}}]}"#,
    );
    let r = run_with(&ex, w, &ev, &deny, &Cancel::new()).await;
    assert!(matches!(r.outcome, ChainOutcome::Declined { .. }));
    assert!(!d.path().join("x.txt").exists());
}

#[tokio::test]
async fn chain_timeout_is_a_surprise_and_kills_the_process_tree() {
    let d = repo();
    let p = d.path();
    let mut cfg = config();
    cfg.chain.timeout_secs = 1;
    let ex = executor(p, cfg, vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let t = Instant::now();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo started; (sleep 2; echo late > late.txt) & sleep 30","expect":{"exit":0}},
                       {"id":"s2","do":"shell","cmd":"echo never","expect":{"exit":0}}]}"#,
        ),
        &ev,
    )
    .await;
    let took = t.elapsed();
    assert!(took < Duration::from_secs(8), "took {took:?}");
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Surprised, StepStatus::Skipped]
    );
    assert!(
        r.model_text
            .contains("got:      timed out (chain limit 1s)"),
        "{}",
        r.model_text
    );
    assert!(r.model_text.contains("  started"), "{}", r.model_text);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !p.join("late.txt").exists(),
        "background child survived the kill"
    );
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn step_timeout_secs_is_honored() {
    let d = tempfile::tempdir().unwrap();
    let ex = Executor::new(
        d.path(),
        config(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap();
    let ev = Events::default();
    let r = run(&ex, chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"sleep 20","timeout_secs":1,"expect":{"exit":0}}]}"#), &ev).await;
    assert!(
        r.model_text.contains("timed out after 1s"),
        "{}",
        r.model_text
    );
}

#[tokio::test]
async fn edit_with_wrong_match_count_leaves_the_file_alone() {
    let d = repo();
    let p = d.path();
    write(&p.join("dup.txt"), "x = 1\ny = 2\nx = 1\n");
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"edit","path":"dup.txt","find":"x = 1","replace":"x = 9","expect":{"max_lines_changed":2}}]}"#),
        &ev,
    )
    .await;
    assert_eq!(statuses(&r), vec![StepStatus::Surprised]);
    assert_eq!(read(&p.join("dup.txt")), "x = 1\ny = 2\nx = 1\n");
    assert!(
        r.model_text
            .contains("expected: applied 1, max_lines_changed 2"),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("got:      applied 2"),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("matches start at line(s) 1, 3"),
        "{}",
        r.model_text
    );

    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"edit","path":"dup.txt","find":"x = 1","replace":"x = 9","expect":{"applied":2}}]}"#),
        &ev,
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(read(&p.join("dup.txt")), "x = 9\ny = 2\nx = 9\n");

    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"edit","path":"dup.txt","find":"y = 3\nz","replace":"","expect":{"applied":1}}]}"#),
        &ev,
    )
    .await;
    assert!(
        r.model_text.contains("got:      applied 0"),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.contains("does not appear in the file either"),
        "{}",
        r.model_text
    );
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn edit_tolerates_crlf_files() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("w.txt"), b"a\r\nb\r\nc\r\n").unwrap();
    let ex = Executor::new(
        d.path(),
        config(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap();
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"edit","path":"w.txt","find":"a\nb","replace":"A\nB","expect":{"applied":1}}]}"#),
        &Events::default(),
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(
        std::fs::read(d.path().join("w.txt")).unwrap(),
        b"A\r\nB\r\nc\r\n"
    );
}

#[tokio::test]
async fn cancel_kills_the_running_step() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let cancel = Cancel::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        c2.cancel();
    });
    let t = Instant::now();
    let r = run_with(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"write","path":"w.txt","content":"w","expect":{"file_exists":true}},
                       {"id":"s2","do":"shell","cmd":"echo x > tmp.txt; sleep 30","expect":{"exit":0}},
                       {"id":"s3","do":"shell","cmd":"echo never","expect":{"exit":0}}]}"#,
        ),
        &ev,
        &AutoApprove,
        &cancel,
    )
    .await;
    assert!(t.elapsed() < Duration::from_secs(10));
    assert_eq!(
        statuses(&r),
        vec![
            StepStatus::Passed,
            StepStatus::Surprised,
            StepStatus::Skipped
        ]
    );
    assert!(
        r.model_text.contains("got:      cancelled by the user"),
        "{}",
        r.model_text
    );
    assert!(
        !p.join("tmp.txt").exists(),
        "the cancelled step was rolled back"
    );
    assert!(p.join("w.txt").exists());

    // A cancel set before the chain starts declines it.
    let r = run_with(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"read","path":"src/a.txt"}]}"#),
        &ev,
        &AutoApprove,
        &cancel,
    )
    .await;
    assert!(matches!(r.outcome, ChainOutcome::Declined { .. }));
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn non_git_workspace_rolls_back_through_shadow_repo() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    write(&p.join("keep.txt"), "keep\n");
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let r = run(
        &ex,
        chain(
            r#"{"atomic":true,"steps":[
            {"id":"s1","do":"write","path":"new.txt","content":"new","expect":{"file_exists":true}},
            {"id":"s2","do":"shell","cmd":"rm keep.txt","expect":{"exit":0}},
            {"id":"s3","do":"shell","cmd":"false","expect":{"exit":0}}]}"#,
        ),
        &Events::default(),
    )
    .await;
    assert!(
        matches!(r.outcome, ChainOutcome::Surprise { .. }),
        "{}",
        r.model_text
    );
    assert!(!p.join("new.txt").exists());
    assert_eq!(read(&p.join("keep.txt")), "keep\n");
    assert!(!p.join(".git").exists());
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn finish_runs_final_checks() {
    let d = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg.final_checks = vec!["echo checks-ok".into()];
    let ex = Executor::new(
        d.path(),
        cfg.clone(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap();
    let ev = Events::default();
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"finish","summary":"done"}]}"#),
        &ev,
    )
    .await;
    assert_eq!(
        r.outcome,
        ChainOutcome::Finished {
            summary: "done".into(),
            checks_passed: true
        }
    );
    assert!(r.is_clean());
    assert_eq!(
        r.model_text,
        "chain c1: 1/1 steps as expected (finish s1)\nfinish: final checks passed (echo checks-ok)"
    );
    assert_eq!(ev.deltas("s1"), "$ echo checks-ok\nchecks-ok\n");

    cfg.final_checks = vec![
        "echo first".into(),
        "echo bad-news; exit 4".into(),
        "echo never".into(),
    ];
    let ex = Executor::new(
        d.path(),
        cfg,
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap();
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"finish","summary":"done"}]}"#),
        &Events::default(),
    )
    .await;
    assert_eq!(
        r.outcome,
        ChainOutcome::Finished {
            summary: "done".into(),
            checks_passed: false
        }
    );
    assert!(
        r.model_text
            .starts_with("SURPRISE in chain c1 at s1 (finish: final checks)\n"),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text
            .contains("got:      `echo bad-news; exit 4` exit 4"),
        "{}",
        r.model_text
    );
    assert!(r.model_text.contains("  bad-news"), "{}", r.model_text);
    assert!(!r.model_text.contains("  never"), "later checks do not run");
}

#[tokio::test]
async fn output_is_truncated_for_the_model_and_logged_in_full() {
    let d = tempfile::tempdir().unwrap();
    let ex = Executor::new(
        d.path(),
        config(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"shell","cmd":"for i in $(seq 1 100); do echo line$i; done","observe":true},
                       {"id":"s2","do":"shell","cmd":"echo one; echo two 1>&2; echo three","observe":true},
                       {"id":"s3","do":"shell","cmd":"for i in $(seq 1 100); do echo row$i; done; exit 1","expect":{"exit":0}}]}"#,
        ),
        &Events::default(),
    )
    .await;
    let t = &r.model_text;
    assert!(t.contains("--- s1 shell for i in $(seq 1 100); do echo line$i; done (100 lines, first and last shown; full output in .prometheus/logs/c1-s1.log) ---"), "{t}");
    assert!(
        t.contains("line20\n... (40 lines omitted) ...\nline61"),
        "{t}"
    );
    assert!(
        t.contains("--- s2 shell echo one; echo two 1>&2; echo three ---\none\ntwo\nthree"),
        "{t}"
    );
    assert!(
        t.contains(
            "output (last 40 of 100 lines, full output in .prometheus/logs/c1-s3.log):\n  row61\n"
        ),
        "{t}"
    );
    let log = read(&d.path().join(".prometheus/logs/c1-s1.log"));
    assert_eq!(log.lines().count(), 100);
    assert_eq!(r.steps[0].output.as_ref().unwrap().total_lines, 100);
    assert!(r.steps[0].output.as_ref().unwrap().truncated);
}

#[tokio::test]
async fn read_honors_line_ranges() {
    let d = tempfile::tempdir().unwrap();
    write(&d.path().join("f.txt"), "a\nb\nc\nd\n");
    let ex = Executor::new(
        d.path(),
        config(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![],
    )
    .unwrap();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"read","path":"f.txt","lines":"2-3"},
                       {"id":"s2","do":"read","path":"f.txt","lines":"3-99","expect":{"contains":"d"}}]}"#,
        ),
        &Events::default(),
    )
    .await;
    assert_eq!(statuses(&r), vec![StepStatus::Observed, StepStatus::Passed]);
    assert!(
        r.model_text.contains(
            "--- s1 read f.txt [2-3] ---\n2\tb\n3\tc\n--- s2 read f.txt [3-99] ---\n3\tc\n4\td"
        ),
        "{}",
        r.model_text
    );
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"read","path":"missing.txt"}]}"#),
        &Events::default(),
    )
    .await;
    assert!(
        r.model_text
            .contains("got:      file not found: missing.txt"),
        "{}",
        r.model_text
    );
}

/// An extension with a custom tool, a custom predicate and a chain hook.
struct Ext;
#[async_trait]
impl Extension for Ext {
    fn name(&self) -> &str {
        "ext"
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "shout".into(),
            description: "uppercase text".into(),
            args_schema: Value::Null,
            side_effect: SideEffect::ReadOnly,
            observe: true,
        }]
    }
    fn predicates(&self) -> Vec<PredicateSpec> {
        vec![PredicateSpec {
            name: "is_upper".into(),
            description: "output is uppercase".into(),
            applies_to: vec![],
        }]
    }
    async fn before_chain(&self, chain: &Chain) -> HookDecision {
        match chain.note.as_str() {
            "block me" => HookDecision::Block {
                reason: "not today".into(),
            },
            "rewrite me" => HookDecision::Replace {
                chain: serde_json::from_str(
                    r#"{"note":"rewritten","steps":[{"id":"r1","do":"shout","text":"rewritten"}]}"#,
                )
                .unwrap(),
            },
            _ => HookDecision::Continue,
        }
    }
    async fn run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        _ws: &Path,
    ) -> anyhow::Result<ToolOutput> {
        assert_eq!(tool, "shout");
        Ok(ToolOutput {
            output: args["text"].as_str().unwrap_or("").to_uppercase(),
            exit_code: Some(0),
            images: Vec::new(),
        })
    }
    async fn check_predicate(
        &self,
        name: &str,
        arg: &Value,
        obs: &Observation,
    ) -> anyhow::Result<PredicateResult> {
        let want = arg.as_bool().unwrap_or(true);
        let upper = obs.output == obs.output.to_uppercase();
        Ok(if upper == want {
            PredicateResult::pass
        } else {
            PredicateResult::fail
        }(
            name, format!("{name} {want}"), format!("{name} {upper}")
        ))
    }
}

#[tokio::test]
async fn observe_tool_output_comes_back_whole_like_a_read() {
    let d = tempfile::tempdir().unwrap();
    let ex = Executor::new(
        d.path(),
        config(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![Arc::new(Ext)],
    )
    .unwrap();
    // Far more lines than the shell head/tail window.
    let text: String = (1..=150).map(|i| format!("l{i}\\n")).collect();
    let c = format!(r#"{{"steps":[{{"id":"s1","do":"shout","text":"{text}"}}]}}"#);
    let r = run(&ex, chain(&c), &Events::default()).await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    let shown = r.model_text.split("--- s1 shout ---\n").nth(1).unwrap();
    assert_eq!(shown.lines().count(), 150, "{}", r.model_text);
    assert!(shown.contains("\nL75\n") && !shown.contains("omitted"), "{}", r.model_text);
}

#[tokio::test]
async fn extensions_provide_tools_predicates_and_hooks() {
    let d = tempfile::tempdir().unwrap();
    let ex = Executor::new(
        d.path(),
        config(),
        Arc::new(MockChecker),
        Arc::new(NoopCheckpoints::new()),
        vec![Arc::new(Ext)],
    )
    .unwrap();
    let ev = Events::default();
    let r = run(&ex, chain(r#"{"steps":[{"id":"s1","do":"shout","text":"hi","expect":{"is_upper":true,"contains":"HI"}}]}"#), &ev).await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert!(
        r.model_text.ends_with("--- s1 shout ---\nHI"),
        "{}",
        r.model_text
    );
    assert_eq!(r.steps[0].predicates.len(), 2);

    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"shout","text":"hi","expect":{"is_upper":false}}]}"#),
        &ev,
    )
    .await;
    assert!(
        r.model_text
            .contains("expected: is_upper false\ngot:      is_upper true"),
        "{}",
        r.model_text
    );

    let r = run(
        &ex,
        chain(r#"{"note":"block me","steps":[{"id":"s1","do":"read","path":"x"}]}"#),
        &ev,
    )
    .await;
    assert_eq!(
        r.outcome,
        ChainOutcome::Declined {
            reason: "blocked by ext: not today".into()
        }
    );

    let ev = Events::default();
    let r = run(
        &ex,
        chain(r#"{"note":"rewrite me","steps":[{"id":"s1","do":"read","path":"x"}]}"#),
        &ev,
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(r.steps[0].id, "r1");
    assert!(ev.names().contains(&"chain_parsed".to_owned()));

    let r = run(&ex, chain(r#"{"steps":[{"id":"s1","do":"nope"}]}"#), &ev).await;
    assert!(matches!(r.outcome, ChainOutcome::Rejected { .. }));
}

// --- streamed chains ---------------------------------------------------------

use prometheus_protocol::{FeedItem, StepFeed, StreamedRun};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// Steps sent by the test, as the agent's stream would send them.
struct ChanFeed(tokio::sync::mpsc::UnboundedReceiver<FeedItem>);

#[async_trait]
impl StepFeed for ChanFeed {
    async fn next(&mut self) -> FeedItem {
        self.0
            .recv()
            .await
            .unwrap_or(FeedItem::Done(Err("feed closed".into())))
    }
}

fn feed() -> (UnboundedSender<FeedItem>, ChanFeed) {
    let (tx, rx) = unbounded_channel();
    (tx, ChanFeed(rx))
}

/// Wait until `cond` holds; fail the test after 20s.
async fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !cond() {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn started(ev: &Events, step: &str) -> bool {
    ev.0.lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, Event::StepStarted { step_id, .. } if step_id == step))
}

async fn stream(
    ex: &Executor,
    feed: &mut ChanFeed,
    events: &Events,
    approver: &dyn Approver,
) -> StreamedRun {
    ex.run_streamed(
        feed,
        RunContext {
            chain_id: "c1",
            max_steps: 12,
            events,
            approver,
            cancel: &Cancel::new(),
        },
    )
    .await
}

fn report(r: StreamedRun) -> ChainReport {
    match r {
        StreamedRun::Chain(r) => r,
        other => panic!("expected a chain report, got {other:?}"),
    }
}

/// The same chain through `run` in a fresh copy of the repo: what the
/// model would see without streaming.
async fn unstreamed(c: &Chain) -> ChainReport {
    let d = repo();
    let ex = executor(d.path(), config(), vec![]);
    ex.begin_task("t").await.unwrap();
    run(&ex, c.clone(), &Events::default()).await
}

#[tokio::test]
async fn streamed_steps_start_before_the_chain_is_complete() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = chain(
        r#"{"note":"n","steps":[
        {"id":"s1","do":"write","path":"b.txt","content":"bee\n","expect":{"file_exists":true}},
        {"id":"s2","do":"read","path":"b.txt"},
        {"id":"s3","do":"shell","cmd":"cat b.txt","expect":{"exit":0,"contains":"bee"}}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
        // s1 runs while the "model" is still writing s2.
        wait_for("s1 to write b.txt", || p.join("b.txt").exists()).await;
        tx.send(FeedItem::Step(c.steps[1].clone())).unwrap();
        wait_for("s2 to start", || started(&ev, "s2")).await;
        tx.send(FeedItem::Step(c.steps[2].clone())).unwrap();
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    let r = report(r);
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(r.model_text, unstreamed(&c).await.model_text);
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Passed, StepStatus::Observed, StepStatus::Passed]
    );
    assert_eq!(ev.names().last().unwrap(), "chain_finished");
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn finish_is_held_until_the_stream_ends() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"shell","cmd":"echo hi","expect":{"exit":0}},
        {"id":"s2","do":"finish","summary":"done"}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
        tx.send(FeedItem::Step(c.steps[1].clone())).unwrap();
        wait_for("s1 to finish", || {
            ev.0.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::StepFinished { report, .. } if report.id == "s1"))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !started(&ev, "s2"),
            "finish started before the chain was complete"
        );
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    let r = report(r);
    assert!(
        matches!(
            r.outcome,
            ChainOutcome::Finished {
                checks_passed: true,
                ..
            }
        ),
        "{}",
        r.model_text
    );
    assert_eq!(r.model_text, unstreamed(&c).await.model_text);
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn invalid_tail_after_a_step_ran_rolls_back_and_rejects() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"write","path":"b.txt","content":"bee\n","expect":{"file_exists":true}},
        {"id":"s2","do":"edit","path":"src/a.txt","find":"hello","replace":"bye","expect":{"applied":1}},
        {"id":"s3","do":"write","path":"c.txt","content":"x","expect":{"contains":"x"}}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        for s in &c.steps {
            tx.send(FeedItem::Step(s.clone())).unwrap();
        }
        wait_for("s2 to edit", || {
            read(&p.join("src/a.txt")).starts_with("bye")
        })
        .await;
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    let r = report(r);
    let ChainOutcome::Rejected { errors } = &r.outcome else {
        panic!("{:?}: {}", r.outcome, r.model_text)
    };
    assert!(errors[0].contains("`contains` applies to"), "{errors:?}");
    assert!(!p.join("b.txt").exists(), "s1 was rolled back");
    assert_eq!(
        read(&p.join("src/a.txt")),
        "hello world\n",
        "s2 was rolled back"
    );
    assert!(!p.join("c.txt").exists(), "s3 never ran");
    assert!(
        r.model_text.starts_with(
            "chain c1 rejected; the steps that already ran were rolled back (restored to chain start (s1 write, s2 edit rolled back)):"
        ),
        "{}",
        r.model_text
    );
    assert!(
        r.model_text.ends_with("Fix the chain and send it again."),
        "{}",
        r.model_text
    );
    assert_eq!(
        statuses(&r),
        vec![
            StepStatus::RolledBack,
            StepStatus::RolledBack,
            StepStatus::Skipped
        ]
    );
    let names = ev.names();
    let tail: Vec<&str> = names
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(String::as_str)
        .collect();
    assert_eq!(
        tail,
        vec!["rolled_back", "chain_rejected", "chain_finished"]
    );
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn stream_error_after_a_step_ran_rolls_back() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"edit","path":"src/a.txt","find":"hello","replace":"bye","expect":{"applied":1}},
        {"id":"s2","do":"read","path":"src/a.txt"}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
        tx.send(FeedItem::Step(c.steps[1].clone())).unwrap();
        wait_for("s2 to start", || started(&ev, "s2")).await;
        tx.send(FeedItem::Done(Err("network error: reset".into())))
            .unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    let StreamedRun::NoChain { report: Some(r) } = r else {
        panic!("{r:?}")
    };
    assert_eq!(read(&p.join("src/a.txt")), "hello world\n");
    assert_eq!(
        r.outcome,
        ChainOutcome::Rejected {
            errors: vec!["network error: reset".into()]
        }
    );
    assert!(ev.names().contains(&"chain_rejected".to_owned()));

    // Nothing ran: nothing to report and nothing emitted.
    let ev = Events::default();
    let (tx, mut f) = feed();
    tx.send(FeedItem::Done(Err("bad".into()))).unwrap();
    let r = stream(&ex, &mut f, &ev, &AutoApprove).await;
    assert_eq!(r, StreamedRun::NoChain { report: None });
    assert!(ev.names().is_empty());
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn surprise_mid_stream_waits_for_the_chain_and_reports_like_today() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"edit","path":"src/a.txt","find":"hello","replace":"goodbye","expect":{"applied":1}},
        {"id":"s2","do":"shell","cmd":"echo broken >> src/a.txt && echo oops && exit 3","expect":{"exit":0}},
        {"id":"s3","do":"write","path":"never.txt","content":"x","expect":{"file_exists":true}},
        {"id":"s4","do":"finish","summary":"done"}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
        tx.send(FeedItem::Step(c.steps[1].clone())).unwrap();
        wait_for("the surprise", || {
            ev.names().contains(&"step_finished".to_owned()) && started(&ev, "s2") && {
                ev.0.lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, Event::StepFinished { report, .. } if report.id == "s2"))
            }
        })
        .await;
        tx.send(FeedItem::Step(c.steps[2].clone())).unwrap();
        tx.send(FeedItem::Step(c.steps[3].clone())).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!started(&ev, "s3"), "a step started after a surprise");
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    let r = report(r);
    let want = unstreamed(&c).await;
    assert_eq!(r.outcome, want.outcome);
    assert_eq!(r.model_text, want.model_text);
    assert_eq!(statuses(&r), statuses(&want));
    assert_eq!(read(&p.join("src/a.txt")), "goodbye world\n");
    assert!(!p.join("never.txt").exists());
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn steps_that_differ_from_the_final_chain_are_redone() {
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let fed = chain(
        r#"{"steps":[{"id":"s1","do":"write","path":"b.txt","content":"one","expect":{"file_exists":true}}]}"#,
    );
    let c = chain(
        r#"{"steps":[{"id":"s1","do":"write","path":"c.txt","content":"two","expect":{"file_exists":true}}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(fed.steps[0].clone())).unwrap();
        wait_for("s1 to write", || p.join("b.txt").exists()).await;
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    let r = report(r);
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert!(!p.join("b.txt").exists());
    assert_eq!(read(&p.join("c.txt")), "two");
    ex.end_task().await.unwrap();
}

/// Approval before mutating steps, and extensions that may rewrite chains,
/// need the whole chain first.
#[tokio::test]
async fn approval_and_rewriting_extensions_wait_for_the_whole_chain() {
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"write","path":"b.txt","content":"bee\n","expect":{"file_exists":true}},
        {"id":"s2","do":"read","path":"b.txt"}]}"#,
    );
    let mut ask = config();
    ask.safety.mode = PermissionMode::AskMutating;
    for (cfg, exts) in [
        (ask, Vec::<Arc<dyn Extension>>::new()),
        (config(), vec![Arc::new(Ext) as Arc<dyn Extension>]),
    ] {
        let d = repo();
        let p = d.path();
        let ex = executor(p, cfg, exts);
        ex.begin_task("t").await.unwrap();
        let ev = Events::default();
        let (tx, mut f) = feed();
        let drive = async {
            tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                !started(&ev, "s1"),
                "s1 started before the chain was complete"
            );
            tx.send(FeedItem::Step(c.steps[1].clone())).unwrap();
            tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
        };
        let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
        assert_eq!(report(r).outcome, ChainOutcome::Clean);
        assert!(p.join("b.txt").exists());
        ex.end_task().await.unwrap();
    }
}

/// An extension whose hook never rewrites does not stop early starts.
#[tokio::test]
async fn non_rewriting_extensions_allow_early_starts() {
    struct Quiet;
    #[async_trait]
    impl Extension for Quiet {
        fn name(&self) -> &str {
            "quiet"
        }
        fn rewrites_chains(&self) -> bool {
            false
        }
    }
    let d = repo();
    let p = d.path();
    let ex = executor(p, config(), vec![Arc::new(Quiet)]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[{"id":"s1","do":"write","path":"b.txt","content":"bee\n","expect":{"file_exists":true}}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
        wait_for("s1 to write b.txt", || p.join("b.txt").exists()).await;
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &AutoApprove), drive);
    assert_eq!(report(r).outcome, ChainOutcome::Clean);
    ex.end_task().await.unwrap();
}

// --- runtime permission mode and EditLocated ---------------------------------

use prometheus_protocol::config::ModeCell;

/// Approves everything and counts how often it was asked.
struct CountingApprover(Mutex<u32>);
#[async_trait]
impl Approver for CountingApprover {
    async fn approve(&self, _: &str, _: &Chain, _: &str) -> bool {
        *self.0.lock().unwrap() += 1;
        true
    }
}

fn mode_executor(ws: &Path, start: PermissionMode) -> (Executor, ModeCell) {
    let mut cfg = config();
    cfg.safety.mode = start;
    let cell = ModeCell::new(start);
    (executor(ws, cfg, vec![]).with_mode(cell.clone()), cell)
}

fn edit_chain(find: &str) -> Chain {
    chain(&format!(
        r#"{{"steps":[{{"id":"s1","do":"edit","path":"src/a.txt","find":"{find}","replace":"X","expect":{{"applied":1}}}}]}}"#
    ))
}

fn read_chain() -> Chain {
    chain(r#"{"steps":[{"id":"s1","do":"read","path":"src/a.txt"}]}"#)
}

fn mode_events(ev: &Events) -> Vec<usize> {
    ev.0.lock()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::PermissionModeChanged { .. }))
        .map(|(i, _)| i)
        .collect()
}

fn located(ev: &Events) -> Vec<(usize, u32)> {
    ev.0.lock()
        .unwrap()
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match e {
            Event::EditLocated { line, .. } => Some((i, *line)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn mode_change_applies_to_next_chain() {
    let d = repo();
    write(&d.path().join("src/a.txt"), "a\nb\nc\n");
    let (ex, cell) = mode_executor(d.path(), PermissionMode::AskMutating);
    let ask = CountingApprover(Mutex::new(0));
    let ev = Events::default();
    let r = run_with(&ex, edit_chain("a"), &ev, &ask, &Cancel::new()).await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(*ask.0.lock().unwrap(), 1);
    cell.set(PermissionMode::Autonomous);
    assert_eq!(ex.mode().get(), PermissionMode::Autonomous);
    let r = run_with(&ex, edit_chain("b"), &ev, &ask, &Cancel::new()).await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(*ask.0.lock().unwrap(), 1, "no second approval");
}

#[tokio::test]
async fn mode_change_is_logged_once() {
    let d = repo();
    write(&d.path().join("src/a.txt"), "a\nb\nc\n");
    let (ex, cell) = mode_executor(d.path(), PermissionMode::AskMutating);
    let ask = CountingApprover(Mutex::new(0));
    let ev = Events::default();
    run_with(&ex, edit_chain("a"), &ev, &ask, &Cancel::new()).await;
    assert!(mode_events(&ev).is_empty(), "first value is silent");
    run_with(&ex, edit_chain("b"), &ev, &ask, &Cancel::new()).await;
    assert!(mode_events(&ev).is_empty(), "unchanged mode is silent");
    cell.set(PermissionMode::Autonomous);
    let before = ev.0.lock().unwrap().len();
    run_with(&ex, edit_chain("c"), &ev, &ask, &Cancel::new()).await;
    run_with(&ex, read_chain(), &ev, &ask, &Cancel::new()).await;
    let at = mode_events(&ev);
    assert_eq!(at.len(), 1);
    assert_eq!(at[0], before, "logged before the chain's first event");
    assert!(matches!(
        ev.0.lock().unwrap()[at[0]],
        Event::PermissionModeChanged {
            mode: PermissionMode::Autonomous
        }
    ));
}

#[tokio::test]
async fn edit_located_before_approval() {
    let d = repo();
    write(&d.path().join("src/a.txt"), "a\nb\nc\n");
    let (ex, _cell) = mode_executor(d.path(), PermissionMode::AskMutating);
    let ev = Events::default();
    run_with(&ex, edit_chain("b"), &ev, &AutoApprove, &Cancel::new()).await;
    let loc = located(&ev);
    // Once before approval, once more right before the step runs.
    assert_eq!(loc.len(), 2);
    assert!(loc.iter().all(|l| l.1 == 2), "{loc:?}");
    let asked = ev
        .0
        .lock()
        .unwrap()
        .iter()
        .position(|e| matches!(e, Event::ApprovalRequested { .. }))
        .unwrap();
    assert!(loc[0].0 < asked);
}

#[tokio::test]
async fn edit_located_skipped_when_missing() {
    let d = repo();
    write(&d.path().join("src/a.txt"), "a\nb\nc\n");
    let (ex, _cell) = mode_executor(d.path(), PermissionMode::Autonomous);
    let ev = Events::default();
    let r = run(&ex, edit_chain("zzz"), &ev).await;
    assert!(located(&ev).is_empty());
    assert!(
        matches!(r.outcome, ChainOutcome::Surprise { .. }),
        "{:?}",
        r.outcome
    );
    let ev = Events::default();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"edit","path":"nope.txt","find":"a","replace":"b","expect":{"applied":1}}]}"#,
        ),
        &ev,
    )
    .await;
    assert!(located(&ev).is_empty());
    assert!(
        matches!(r.outcome, ChainOutcome::Surprise { .. }),
        "{:?}",
        r.outcome
    );
}

#[tokio::test]
async fn edit_located_in_streamed_run() {
    let d = repo();
    write(&d.path().join("src/a.txt"), "a\nb\nc\n");
    let (ex, _cell) = mode_executor(d.path(), PermissionMode::Autonomous);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let c = edit_chain("c");
    let (tx, mut f) = feed();
    tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
    tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    let r = report(stream(&ex, &mut f, &ev, &AutoApprove).await);
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    let loc = located(&ev);
    assert_eq!(loc.len(), 1);
    assert_eq!(loc[0].1, 3);
    let st = ev
        .0
        .lock()
        .unwrap()
        .iter()
        .position(|e| matches!(e, Event::StepStarted { step_id, .. } if step_id == "s1"))
        .unwrap();
    assert!(loc[0].0 < st);
    ex.end_task().await.unwrap();
}

// --- WriteLocated, re-location, mid-stream mode switch ------------------------

/// `(step_id, line)` for every EditLocated, in order.
fn located_steps(ev: &Events) -> Vec<(String, u32)> {
    ev.0.lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::EditLocated { step_id, line, .. } => Some((step_id.clone(), *line)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn write_located_reports_existence_before_approval() {
    let d = repo();
    let (ex, _cell) = mode_executor(d.path(), PermissionMode::AskMutating);
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"write","path":"src/a.txt","content":"over\n","expect":{"file_exists":true}},
        {"id":"s2","do":"write","path":"fresh.txt","content":"new\n","expect":{"file_exists":true}}]}"#,
    );
    let r = run_with(&ex, c, &ev, &AutoApprove, &Cancel::new()).await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    let all = ev.0.lock().unwrap().clone();
    let asked = all
        .iter()
        .position(|e| matches!(e, Event::ApprovalRequested { .. }))
        .unwrap();
    let before: Vec<(String, bool)> = all[..asked]
        .iter()
        .filter_map(|e| match e {
            Event::WriteLocated { step_id, exists, .. } => Some((step_id.clone(), *exists)),
            _ => None,
        })
        .collect();
    assert_eq!(
        before,
        vec![("s1".to_owned(), true), ("s2".to_owned(), false)]
    );
}

#[tokio::test]
async fn later_edit_to_same_file_is_relocated_after_earlier_edit() {
    let d = repo();
    write(&d.path().join("src/a.txt"), "a\nb\nc\n");
    let (ex, _cell) = mode_executor(d.path(), PermissionMode::AskMutating);
    let ev = Events::default();
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"edit","path":"src/a.txt","find":"a\n","replace":"x\ny\nz\n","expect":{"applied":1}},
        {"id":"s2","do":"edit","path":"src/a.txt","find":"c","replace":"C","expect":{"applied":1}}]}"#,
    );
    let r = run_with(&ex, c, &ev, &AutoApprove, &Cancel::new()).await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    let s2: Vec<u32> = located_steps(&ev)
        .into_iter()
        .filter(|(s, _)| s == "s2")
        .map(|(_, l)| l)
        .collect();
    assert_eq!(s2.first(), Some(&3), "pre-approval location kept: {s2:?}");
    assert_eq!(s2.last(), Some(&5), "re-located after s1 ran: {s2:?}");
}

/// Switching from auto to ask while a streamed chain runs: the steps that
/// started early are undone and the whole chain is put up for approval.
#[tokio::test]
async fn mode_switched_to_ask_mid_stream_undoes_and_asks() {
    let d = repo();
    let p = d.path();
    let (ex, cell) = mode_executor(p, PermissionMode::Autonomous);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    let ask = CountingApprover(Mutex::new(0));
    let c = chain(
        r#"{"steps":[
        {"id":"s1","do":"write","path":"b.txt","content":"bee\n","expect":{"file_exists":true}},
        {"id":"s2","do":"read","path":"b.txt"}]}"#,
    );
    let (tx, mut f) = feed();
    let drive = async {
        tx.send(FeedItem::Step(c.steps[0].clone())).unwrap();
        wait_for("s1 to write b.txt", || p.join("b.txt").exists()).await;
        cell.set(PermissionMode::AskMutating);
        tx.send(FeedItem::Step(c.steps[1].clone())).unwrap();
        tx.send(FeedItem::Done(Ok(c.clone()))).unwrap();
    };
    let (r, ()) = tokio::join!(stream(&ex, &mut f, &ev, &ask), drive);
    let r = report(r);
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(*ask.0.lock().unwrap(), 1, "the whole chain was put up for approval");
    let names = ev.names();
    let rolled = names.iter().position(|n| n == "rolled_back");
    let asked = names.iter().position(|n| n == "approval_requested");
    assert!(
        matches!((rolled, asked), (Some(a), Some(b)) if a < b),
        "undone before asking: {names:?}"
    );
    assert_eq!(read(&p.join("b.txt")), "bee\n");
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn multi_edit_applies_every_pair_in_one_step() {
    let d = repo();
    let p = d.path();
    write(
        &p.join("page.html"),
        "<h1>Old</h1>\n<p>a</p>\n<p>a</p>\n<footer>2025</footer>\n",
    );
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let ev = Events::default();
    // `applied: 1` out of single-edit habit still passes: pairs are counted.
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"edit","path":"page.html","edits":[
                {"find":"<h1>Old</h1>","replace":"<h1>New</h1>"},
                {"find":"<p>a</p>","replace":"<p>b</p>","all":true},
                {"find":"2025","replace":"2026"}],
               "expect":{"applied":1}}]}"#,
        ),
        &ev,
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(
        read(&p.join("page.html")),
        "<h1>New</h1>\n<p>b</p>\n<p>b</p>\n<footer>2026</footer>\n"
    );
    let shown = &r.steps[0].output.as_ref().unwrap().shown;
    assert!(
        shown.contains("applied 3 edits to page.html (4 replacements"),
        "{shown}"
    );
    assert_eq!(r.steps[0].summary, "edit page.html (3 changes)");
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn multi_edit_with_a_missing_pair_changes_nothing() {
    let d = repo();
    let p = d.path();
    let before = "fn main() {\n    let total = 0;\n    println!(\"{total}\");\n}\n";
    write(&p.join("main.rs"), before);
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let r = run(
        &ex,
        chain(
            r#"{"steps":[{"id":"s1","do":"edit","path":"main.rs","edits":[
                {"find":"fn main()","replace":"fn start()"},
                {"find":"    let totl = 0;","replace":"    let total = 1;"}],
               "expect":{"applied":1}},
              {"id":"s2","do":"shell","cmd":"echo hi","expect":{"exit":0}}]}"#,
        ),
        &Events::default(),
    )
    .await;
    assert_eq!(
        statuses(&r),
        vec![StepStatus::Surprised, StepStatus::Skipped]
    );
    assert_eq!(read(&p.join("main.rs")), before);
    let t = &r.model_text;
    assert!(
        t.contains("SURPRISE in chain c1 at s1 (edit: main.rs)"),
        "{t}"
    );
    assert!(t.contains("expected: applied 2"), "{t}");
    assert!(
        t.contains(
            "got:      pair 2 of 2 (\"let totl = 0;\") matched 0 times; main.rs left unchanged"
        ),
        "{t}"
    );
    assert!(t.contains("the most similar is line 2"), "{t}");
    // Shown as on disk (pair 1 was not written), indentation kept.
    assert!(t.contains("1\tfn main() {\n  2\t    let total = 0;"), "{t}");
    ex.end_task().await.unwrap();
}

#[tokio::test]
async fn large_write_over_an_existing_file_reports_what_changed() {
    let d = repo();
    let p = d.path();
    let old: String = (0..1000)
        .map(|i| format!("<p>paragraph {i}</p>\n"))
        .collect();
    write(&p.join("index.html"), &old);
    let new = old.replace("<p>paragraph 7</p>", "<p>changed</p>");
    let ex = executor(p, config(), vec![]);
    ex.begin_task("t").await.unwrap();
    let step = serde_json::json!({"steps": [
        {"id": "s1", "do": "write", "path": "index.html", "content": new, "expect": {"file_exists": true}},
        {"id": "s2", "do": "write", "path": "small.txt", "content": "x\n", "expect": {"file_exists": true}}
    ]});
    let r = run(
        &ex,
        serde_json::from_value(step).unwrap(),
        &Events::default(),
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(read(&p.join("index.html")), new);
    let shown = &r.steps[0].output.as_ref().unwrap().shown;
    assert!(
        shown.contains("2 changed; rewrote 20 KB, 99% unchanged"),
        "{shown}"
    );
    let t = &r.model_text;
    assert!(
        t.contains(
            "note: s1 write rewrote index.html in full (20 KB) though 99% of it was unchanged"
        ),
        "{t}"
    );
    assert!(!t.contains("small.txt"), "{t}");
    ex.end_task().await.unwrap();
}

/// A custom tool's images ride on the step's output to the chain report;
/// its text comes back like any observe step.
#[tokio::test]
async fn custom_tool_images_reach_the_step_report() {
    struct Camera;
    #[async_trait]
    impl Extension for Camera {
        fn name(&self) -> &str {
            "camera"
        }
        fn tools(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "screenshot".into(),
                description: "look".into(),
                args_schema: Value::Null,
                side_effect: SideEffect::ReadOnly,
                observe: true,
            }]
        }
        async fn run_tool(&self, _tool: &str, _args: &Map<String, Value>, _ws: &Path) -> anyhow::Result<ToolOutput> {
            Ok(ToolOutput {
                output: "saved: .prometheus/screenshots/shot-1.png\nconsole errors: 0".into(),
                exit_code: Some(0),
                images: vec![prometheus_protocol::Image {
                    media_type: "image/jpeg".into(),
                    data: "/9j/".into(),
                    width: 1280,
                    height: 800,
                    path: Some(".prometheus/screenshots/shot-1.png".into()),
                }],
            })
        }
    }
    let d = tempfile::tempdir().unwrap();
    let ex = executor(d.path(), config(), vec![Arc::new(Camera)]);
    let r = run(
        &ex,
        chain(r#"{"steps":[{"id":"s1","do":"screenshot","path":"index.html","expect":{"contains":"console errors: 0"}},
                           {"id":"s2","do":"screenshot","path":"index.html"}]}"#),
        &Events::default(),
    )
    .await;
    assert_eq!(r.outcome, ChainOutcome::Clean, "{}", r.model_text);
    assert_eq!(r.steps[0].status, StepStatus::Passed);
    assert_eq!(r.steps[1].status, StepStatus::Observed);
    for s in &r.steps {
        let out = s.output.as_ref().unwrap();
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].path.as_deref(), Some(".prometheus/screenshots/shot-1.png"));
    }
    assert!(r.model_text.contains("console errors: 0"), "{}", r.model_text);
    assert!(!r.model_text.contains("/9j/"), "image bytes stay out of the text");
}
