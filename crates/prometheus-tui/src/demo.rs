//! A scripted, timed replay of a realistic session, played through the real
//! renderer. `prometheus demo` uses it to show the run-ahead loop without a
//! model: the welcome card, a clean investigation chain, an atomic fix (with
//! line-numbered diffs) that is approved with `a`, which switches the
//! session from ask to auto, then surprises and is rolled back, a corrected
//! chain that runs without asking, an adaptive cap change and the Done card.

use std::time::Duration;

use prometheus_protocol::config::PermissionMode;
use prometheus_protocol::event::NoticeLevel;
use prometheus_protocol::{
    Chain, ChainOutcome, ChainReport, CheckpointId, Event, EventSink, PredicateResult,
    SessionStats, StepKind, StepOutput, StepReport, StepStatus, Usage,
};

use crate::{LastTask, SessionInfo, Tui};

struct Player<'a> {
    tui: &'a Tui,
    speed: f32,
    stats: SessionStats,
}

/// Stopped early because the user quit.
struct Quit;

type Play = Result<(), Quit>;

impl Player<'_> {
    async fn wait(&self, ms: u64) -> Play {
        let ms = (ms as f32 / self.speed.max(0.05)) as u64;
        let mut left = ms;
        while left > 0 {
            if self.tui.quit_requested() {
                return Err(Quit);
            }
            let step = left.min(50);
            tokio::time::sleep(Duration::from_millis(step)).await;
            left -= step;
        }
        if self.tui.quit_requested() {
            Err(Quit)
        } else {
            Ok(())
        }
    }

    fn emit(&self, e: Event) {
        self.tui.emit(e);
    }

    async fn type_text(&self, text: &str) -> Play {
        for c in text.chars() {
            self.tui.demo_type(c);
            let pause = match c {
                ' ' => 45,
                ',' | '.' => 160,
                _ => 22 + (c as u64 * 7) % 26,
            };
            self.wait(pause).await?;
        }
        Ok(())
    }

    async fn stream(&self, text: &str, chunk: usize, ms: u64) -> Play {
        let chars: Vec<char> = text.chars().collect();
        for piece in chars.chunks(chunk.max(1)) {
            self.emit(Event::ModelTextDelta {
                text: piece.iter().collect(),
            });
            self.wait(ms).await?;
        }
        Ok(())
    }

    async fn turn(
        &mut self,
        turn: u32,
        think_ms: u64,
        input: u64,
        cached: u64,
        output: u64,
    ) -> Play {
        self.emit(Event::TurnStarted { turn });
        self.wait(think_ms).await?;
        self.stats.turns = turn;
        self.stats.input_tokens += input;
        self.stats.cached_input_tokens += cached;
        self.stats.output_tokens += output;
        Ok(())
    }

    fn finish_turn(&self, turn: u32, latency_ms: u64) {
        let usage = Usage {
            input_tokens: 0,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            cost_usd: None,
        };
        self.emit(Event::TurnFinished {
            turn,
            usage,
            latency_ms,
        });
        self.emit(Event::StatsUpdated {
            stats: self.stats.clone(),
        });
    }

    async fn output(&self, chain: &str, step: &str, lines: &[&str], ms: u64) -> Play {
        for l in lines {
            self.emit(Event::StepOutputDelta {
                chain_id: chain.into(),
                step_id: step.into(),
                text: format!("{l}\n"),
            });
            self.wait(ms).await?;
        }
        Ok(())
    }

    fn start(&self, chain: &str, step: &str, summary: &str) {
        self.emit(Event::StepStarted {
            chain_id: chain.into(),
            step_id: step.into(),
            summary: summary.into(),
        });
    }

    /// Where each edit's `find` text starts, as the executor reports it
    /// before approval, so the diffs carry line numbers.
    fn located(&self, chain: &str, lines: &[(&str, u32)]) {
        for (step, line) in lines {
            self.emit(Event::EditLocated {
                chain_id: chain.into(),
                step_id: (*step).into(),
                line: *line,
            });
        }
    }

    fn checkpoint(&self, chain: &str, step: &str) {
        self.emit(Event::Checkpointed {
            chain_id: chain.into(),
            step_id: step.into(),
            checkpoint: CheckpointId(format!("refs/prometheus/demo/{chain}-{step}")),
        });
    }

    fn finished(&self, chain: &str, report: StepReport) {
        self.emit(Event::StepFinished {
            chain_id: chain.into(),
            report,
        });
    }

    fn chain_done(&mut self, report: ChainReport) {
        self.stats.chains += 1;
        if report.is_clean() {
            self.stats.clean_chains += 1;
        } else {
            self.stats.surprise_chains += 1;
        }
        self.stats.steps_run += report.steps_run() as u32;
        self.stats.turns_saved += report.turns_saved() as u32;
        self.emit(Event::ChainFinished { report });
        self.emit(Event::StatsUpdated {
            stats: self.stats.clone(),
        });
    }
}

fn chain(json: &str) -> Chain {
    serde_json::from_str(json).unwrap_or(Chain {
        note: "demo".into(),
        atomic: false,
        steps: vec![],
    })
}

#[allow(clippy::too_many_arguments)]
fn rep(
    id: &str,
    kind: StepKind,
    summary: &str,
    status: StepStatus,
    ms: u64,
    preds: Vec<PredicateResult>,
    cp: bool,
    lines: Option<usize>,
) -> StepReport {
    StepReport {
        id: id.into(),
        kind,
        verb: kind.as_str().into(),
        summary: summary.into(),
        status,
        predicates: preds,
        duration_ms: ms,
        checkpoint: cp.then(|| CheckpointId(format!("demo-{id}"))),
        output: lines.map(|n| StepOutput {
            shown: String::new(),
            total_lines: n,
            truncated: false,
            log_path: None,
            exit_code: Some(0),
            images: Vec::new(),
        }),
    }
}

fn pass(name: &str, expected: &str) -> PredicateResult {
    PredicateResult::pass(name, expected, "")
}

/// Play the demo. `speed` 1.0 is real time (about 50 seconds); 2.0 is twice
/// as fast. Returns early if the user quits.
pub async fn run(tui: &Tui, speed: f32) -> anyhow::Result<()> {
    let mut p = Player {
        tui,
        speed,
        stats: SessionStats {
            max_chain_len: 6,
            ..Default::default()
        },
    };
    let _ = script(&mut p).await;
    Ok(())
}

async fn script(p: &mut Player<'_>) -> Play {
    let task = "Expired session tokens log users out instead of refreshing. Fix it and keep the whole suite green.";
    // The session starts in ask, so the first chain that changes files
    // waits for a yes.
    p.tui.demo_set_mode(PermissionMode::AskMutating);
    p.tui.set_session_info(SessionInfo {
        model_display: "Opus 5.5".into(),
        route: "claude-code".into(),
        auth: "subscription".into(),
        cwd: "~/code/tokenly".into(),
        branch: Some("fix/expired-refresh".into()),
        context_window: Some(200_000),
        last_task: Some(LastTask {
            summary: "Paginate the audit log endpoint with opaque cursors".into(),
            turns: 3,
            baseline: 11,
            age: "yesterday".into(),
        }),
        instructions: vec!["AGENTS.md".into()],
    });
    p.tui.set_cap(6);
    p.tui.welcome();
    p.emit(Event::SessionStarted {
        session_id: "demo".into(),
        model: "claude-code:opus".into(),
        cwd: "~/code/tokenly".into(),
        max_chain_len: 6,
    });
    p.tui.notice(
        NoticeLevel::Info,
        "Demo: a scripted replay. No model is called and no files change.",
    );
    p.wait(1200).await?;
    p.type_text(task).await?;
    p.wait(500).await?;
    p.tui.demo_submit();
    p.emit(Event::UserMessage { text: task.into() });

    // ---- Turn 1: investigate. Observe steps plus a predicted failure.
    p.turn(1, 1700, 9_800, 0, 410).await?;
    p.stream(
        "I'll reproduce the logout first, then find where sessions refresh.\n",
        6,
        45,
    )
    .await?;
    p.finish_turn(1, 2100);
    let c1 = chain(
        r#"{"note":"Reproduce the logout and find the refresh path","steps":[
        {"id":"s1","do":"read","path":"src/auth/session.py","lines":"1-80"},
        {"id":"s2","do":"shell","cmd":"rg -n \"def refresh\" src","observe":true},
        {"id":"s3","do":"shell","cmd":"pytest tests/test_login.py -q","expect":{"exit_nonzero":true,"contains":"1 failed"}}]}"#,
    );
    p.emit(Event::ChainParsed {
        chain_id: "c1".into(),
        chain: c1,
    });
    p.wait(900).await?;
    p.start("c1", "s1", "read src/auth/session.py");
    p.wait(250).await?;
    p.finished(
        "c1",
        rep(
            "s1",
            StepKind::Read,
            "read src/auth/session.py",
            StepStatus::Observed,
            12,
            vec![],
            false,
            Some(80),
        ),
    );
    p.wait(300).await?;
    p.start("c1", "s2", "shell rg");
    p.output(
        "c1",
        "s2",
        &[
            "src/auth/tokens.py:14:def refresh(token, *, client):",
            "src/api/limits.py:31:def refresh_window(user):",
        ],
        180,
    )
    .await?;
    p.finished(
        "c1",
        rep(
            "s2",
            StepKind::Shell,
            "shell rg",
            StepStatus::Observed,
            410,
            vec![],
            false,
            Some(2),
        ),
    );
    p.wait(250).await?;
    p.start("c1", "s3", "shell pytest tests/test_login.py -q");
    p.output(
        "c1",
        "s3",
        &[
            "============ test session starts ============",
            "collected 6 items",
            "tests/test_login.py ....F.",
            "FAILED tests/test_login.py::test_expired_token_refreshes",
            "E   AssertionError: expected 200 after refresh, got 401",
            "1 failed, 5 passed in 1.84s",
        ],
        330,
    )
    .await?;
    p.finished(
        "c1",
        rep(
            "s3",
            StepKind::Shell,
            "shell pytest",
            StepStatus::Passed,
            1920,
            vec![
                pass("exit_nonzero", "fails"),
                pass("contains", "contains \"1 failed\""),
            ],
            false,
            Some(9),
        ),
    );
    p.wait(700).await?;
    p.chain_done(ChainReport {
        chain_id: "c1".into(),
        note: String::new(),
        atomic: false,
        steps: vec![
            rep(
                "s1",
                StepKind::Read,
                "",
                StepStatus::Observed,
                12,
                vec![],
                false,
                Some(80),
            ),
            rep(
                "s2",
                StepKind::Shell,
                "",
                StepStatus::Observed,
                410,
                vec![],
                false,
                Some(2),
            ),
            rep(
                "s3",
                StepKind::Shell,
                "",
                StepStatus::Passed,
                1920,
                vec![],
                false,
                Some(9),
            ),
        ],
        outcome: ChainOutcome::Clean,
        duration_ms: 2650,
        model_text: String::new(),
    });
    p.wait(800).await?;

    // ---- Turn 2: an atomic fix. The full suite surprises; everything rolls back.
    p.turn(2, 600, 12_400, 9_200, 620).await?;
    p.stream(r#"{"note":"Refresh expired tokens in the session helper","atomic":true,"steps":[{"id":"s1","do":"edit","path":"src/auth/session.py","find":"return None","replace":"return refresh(token, client=client)","expect":{"applied":1}},{"id":"s2"..."#, 14, 40).await?;
    p.finish_turn(2, 2600);
    let c2 = chain(
        r#"{"note":"Refresh expired tokens in the session helper","atomic":true,"steps":[
        {"id":"s1","do":"edit","path":"src/auth/session.py","find":"return None","replace":"return refresh(token, client=client)","expect":{"applied":1}},
        {"id":"s2","do":"edit","path":"src/auth/tokens.py","find":"def refresh(token, *, client):","replace":"def refresh(token, *, client, force=False):","expect":{"applied":1}},
        {"id":"s3","do":"shell","cmd":"pytest tests/test_login.py -q","expect":{"exit":0,"contains":"passed"}},
        {"id":"s4","do":"shell","cmd":"pytest -q","expect":{"exit":0,"not_contains":"FAILED"}}]}"#,
    );
    p.emit(Event::ChainParsed {
        chain_id: "c2".into(),
        chain: c2.clone(),
    });
    p.located("c2", &[("s1", 42), ("s2", 14)]);
    p.wait(700).await?;
    // `a` runs it and moves the session from ask to auto.
    let ok = p
        .tui
        .approve_with(
            "c2",
            &c2,
            "",
            Some((Duration::from_millis((2600.0 / p.speed) as u64), 'a')),
        )
        .await
        .unwrap_or(false);
    if !ok {
        return Err(Quit);
    }
    p.wait(450).await?;
    for (id, path) in [("s1", "src/auth/session.py"), ("s2", "src/auth/tokens.py")] {
        p.checkpoint("c2", id);
        p.start("c2", id, &format!("edit {path}"));
        p.wait(380).await?;
        p.finished(
            "c2",
            rep(
                id,
                StepKind::Edit,
                path,
                StepStatus::Passed,
                40,
                vec![pass("applied", "applied 1")],
                true,
                None,
            ),
        );
        p.wait(250).await?;
    }
    p.start("c2", "s3", "shell pytest tests/test_login.py -q");
    p.output(
        "c2",
        "s3",
        &[
            "collected 6 items",
            "tests/test_login.py ......",
            "6 passed in 1.71s",
        ],
        450,
    )
    .await?;
    p.finished(
        "c2",
        rep(
            "s3",
            StepKind::Shell,
            "",
            StepStatus::Passed,
            1780,
            vec![
                pass("exit", "exit 0"),
                pass("contains", "contains \"passed\""),
            ],
            false,
            Some(3),
        ),
    );
    p.wait(300).await?;
    p.start("c2", "s4", "shell pytest -q");
    p.output(
        "c2",
        "s4",
        &[
            "collected 48 items",
            "tests/test_admin.py ........",
            "tests/test_api.py ......F...",
            "tests/test_billing.py .........",
            "tests/test_login.py ......",
            "tests/test_sessions.py ..........",
            "FAILED tests/test_api.py::test_refresh_rate_limit - assert 429 == 200",
            "1 failed, 47 passed in 6.12s",
        ],
        520,
    )
    .await?;
    let failed = vec![
        PredicateResult::fail("exit", "exit 0", "exit 1"),
        PredicateResult::fail(
            "not_contains",
            "no \"FAILED\"",
            "FAILED tests/test_api.py::test_refresh_rate_limit",
        ),
    ];
    p.finished(
        "c2",
        rep(
            "s4",
            StepKind::Shell,
            "",
            StepStatus::Surprised,
            6240,
            failed.clone(),
            false,
            Some(11),
        ),
    );
    p.emit(Event::Surprise {
        chain_id: "c2".into(),
        step_id: "s4".into(),
        expected: "exit 0".into(),
        got: "exit 1\nFAILED tests/test_api.py::test_refresh_rate_limit - assert 429 == 200".into(),
    });
    p.wait(1300).await?;
    p.emit(Event::RolledBack {
        chain_id: "c2".into(),
        to: CheckpointId("demo-s1".into()),
        description: "restored to before s1: atomic chain, both edits undone".into(),
    });
    p.wait(600).await?;
    p.chain_done(ChainReport {
        chain_id: "c2".into(),
        note: String::new(),
        atomic: true,
        steps: vec![
            rep(
                "s1",
                StepKind::Edit,
                "",
                StepStatus::RolledBack,
                40,
                vec![],
                true,
                None,
            ),
            rep(
                "s2",
                StepKind::Edit,
                "",
                StepStatus::RolledBack,
                40,
                vec![],
                true,
                None,
            ),
            rep(
                "s3",
                StepKind::Shell,
                "",
                StepStatus::RolledBack,
                1780,
                vec![],
                false,
                Some(3),
            ),
            rep(
                "s4",
                StepKind::Shell,
                "",
                StepStatus::Surprised,
                6240,
                failed,
                false,
                Some(11),
            ),
        ],
        outcome: ChainOutcome::Surprise {
            step_id: "s4".into(),
            workspace: "restored to before s1".into(),
        },
        duration_ms: 9150,
        model_text: String::new(),
    });
    p.wait(500).await?;
    p.emit(Event::NoteAdded { line: "Token refresh goes through the API rate limiter (src/api/limits.py); exempt refresh calls when touching it.".into() });
    p.wait(900).await?;

    // ---- Turn 3: the corrected chain runs clean.
    p.turn(3, 1500, 14_100, 11_800, 540).await?;
    p.stream("The fix was right, but refresh calls hit the rate limiter. I'll redo it and exempt refresh.\n", 7, 40).await?;
    p.finish_turn(3, 2400);
    let c3 = chain(
        r#"{"note":"Refresh expired tokens and exempt refresh from rate limiting","steps":[
        {"id":"s1","do":"edit","path":"src/auth/session.py","find":"return None","replace":"return refresh(token, client=client)","expect":{"applied":1}},
        {"id":"s2","do":"edit","path":"src/auth/tokens.py","find":"def refresh(token, *, client):","replace":"def refresh(token, *, client, force=False):","expect":{"applied":1}},
        {"id":"s3","do":"edit","path":"src/api/limits.py","find":"EXEMPT = {\"health\"}","replace":"EXEMPT = {\"health\", \"refresh\"}","expect":{"applied":1,"max_lines_changed":2}},
        {"id":"s4","do":"shell","cmd":"pytest -q","expect":{"exit":0,"not_contains":"FAILED"}},
        {"id":"s5","do":"shell","cmd":"ruff check src","expect":{"exit":0}}]}"#,
    );
    p.emit(Event::ChainParsed {
        chain_id: "c3".into(),
        chain: c3,
    });
    p.located("c3", &[("s1", 42), ("s2", 14), ("s3", 9)]);
    // Now in auto: every step can be undone, so the chain runs without asking.
    p.emit(Event::PermissionModeChanged {
        mode: PermissionMode::AskIrreversible,
    });
    p.wait(1100).await?;
    for (id, path) in [
        ("s1", "src/auth/session.py"),
        ("s2", "src/auth/tokens.py"),
        ("s3", "src/api/limits.py"),
    ] {
        p.checkpoint("c3", id);
        p.start("c3", id, &format!("edit {path}"));
        p.wait(340).await?;
        p.finished(
            "c3",
            rep(
                id,
                StepKind::Edit,
                path,
                StepStatus::Passed,
                38,
                vec![pass("applied", "applied 1")],
                true,
                None,
            ),
        );
        p.wait(200).await?;
    }
    p.start("c3", "s4", "shell pytest -q");
    p.output(
        "c3",
        "s4",
        &[
            "collected 48 items",
            "tests/test_admin.py ........",
            "tests/test_api.py ..........",
            "tests/test_billing.py .........",
            "tests/test_login.py ......",
            "tests/test_sessions.py ..........",
            "48 passed in 6.30s",
        ],
        480,
    )
    .await?;
    p.finished(
        "c3",
        rep(
            "s4",
            StepKind::Shell,
            "",
            StepStatus::Passed,
            6380,
            vec![pass("exit", "exit 0"), pass("not_contains", "no FAILED")],
            false,
            Some(8),
        ),
    );
    p.wait(250).await?;
    p.start("c3", "s5", "shell ruff check src");
    p.output("c3", "s5", &["All checks passed!"], 500).await?;
    p.finished(
        "c3",
        rep(
            "s5",
            StepKind::Shell,
            "",
            StepStatus::Passed,
            610,
            vec![pass("exit", "exit 0")],
            false,
            Some(1),
        ),
    );
    p.wait(700).await?;
    p.chain_done(ChainReport {
        chain_id: "c3".into(),
        note: String::new(),
        atomic: false,
        steps: vec![
            rep(
                "s1",
                StepKind::Edit,
                "",
                StepStatus::Passed,
                38,
                vec![],
                true,
                None,
            ),
            rep(
                "s2",
                StepKind::Edit,
                "",
                StepStatus::Passed,
                38,
                vec![],
                true,
                None,
            ),
            rep(
                "s3",
                StepKind::Edit,
                "",
                StepStatus::Passed,
                38,
                vec![],
                true,
                None,
            ),
            rep(
                "s4",
                StepKind::Shell,
                "",
                StepStatus::Passed,
                6380,
                vec![],
                false,
                Some(8),
            ),
            rep(
                "s5",
                StepKind::Shell,
                "",
                StepStatus::Passed,
                610,
                vec![],
                false,
                Some(1),
            ),
        ],
        outcome: ChainOutcome::Clean,
        duration_ms: 8020,
        model_text: String::new(),
    });
    p.wait(900).await?;

    // ---- Turn 4: finish with the task's final checks.
    p.turn(4, 1100, 15_300, 13_900, 260).await?;
    p.finish_turn(4, 1300);
    let c4 = chain(
        r#"{"note":"Run the final checks and finish","steps":[
        {"id":"s1","do":"finish","summary":"Expired tokens now refresh before login; refresh is exempt from rate limiting"}]}"#,
    );
    p.emit(Event::ChainParsed {
        chain_id: "c4".into(),
        chain: c4,
    });
    p.wait(500).await?;
    p.start("c4", "s1", "finish");
    p.output(
        "c4",
        "s1",
        &[
            "$ pytest -q",
            "48 passed in 6.28s",
            "$ ruff check src",
            "All checks passed!",
        ],
        600,
    )
    .await?;
    p.finished(
        "c4",
        rep(
            "s1",
            StepKind::Finish,
            "",
            StepStatus::Passed,
            6900,
            vec![],
            false,
            None,
        ),
    );
    p.wait(600).await?;
    p.chain_done(ChainReport {
        chain_id: "c4".into(),
        note: String::new(),
        atomic: false,
        steps: vec![rep(
            "s1",
            StepKind::Finish,
            "",
            StepStatus::Passed,
            6900,
            vec![],
            false,
            None,
        )],
        outcome: ChainOutcome::Finished {
            summary: "done".into(),
            checks_passed: true,
        },
        duration_ms: 6950,
        model_text: String::new(),
    });
    p.wait(700).await?;
    p.emit(Event::ChainLengthAdjusted {
        from: 6,
        to: 8,
        clean_rate: 0.75,
    });
    p.stats.max_chain_len = 8;
    p.wait(900).await?;
    p.stats.wall_ms = 54_300;
    p.emit(Event::TaskFinished {
        summary: "Expired tokens now refresh before login; refresh is exempt from rate limiting."
            .into(),
        stats: p.stats.clone(),
    });
    p.wait(1800).await?;
    Ok(())
}
