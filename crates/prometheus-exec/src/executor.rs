use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prometheus_protocol::config::{ModeCell, PermissionMode};
use prometheus_protocol::event::NoticeLevel;
use prometheus_protocol::validate::{ValidationContext, validate, validate_step};
use prometheus_protocol::{
    Action, Chain, ChainOutcome, ChainReport, ChainRunner, CheckpointBackend, Classifier, Config,
    EditPair, Event, Expect, ExpectationChecker, Extension, FeedItem, FileExists, HookDecision, LineRange,
    Observation, PredicateResult, RunContext, SideEffect, Step, StepFeed, StepKind, StepOutput,
    StepReport, StepStatus, StreamedRun, ToolSpec,
};
use tokio::time::Instant;

use crate::classify::GlobClassifier;
use crate::edits;
use crate::output::{head_tail, lines_changed, write_log};
use crate::paths::{absolute, resolve};
use crate::procs::{DEFAULT_READY_SECS, LOGS_TOOL, Processes, STOP_TOOL};
use crate::render::{self, Observed, SurpriseText};
use crate::shell::{End, Shell, detect_shell, run_shell};

/// A `read` shows at most this many lines; the model can ask for a range.
pub const READ_MAX_LINES: usize = 2000;

/// Runs chains. See the crate docs.
pub struct Executor {
    workspace: PathBuf,
    config: Config,
    checker: Arc<dyn ExpectationChecker>,
    checkpoints: Arc<dyn CheckpointBackend>,
    extensions: Vec<Arc<dyn Extension>>,
    classifier: GlobClassifier,
    /// Tool name -> (extension index, spec). First registration wins.
    tools: HashMap<String, (usize, ToolSpec)>,
    /// Predicate name -> extension index. First registration wins.
    predicates: HashMap<String, usize>,
    tool_names: Vec<String>,
    predicate_names: Vec<String>,
    shell: Shell,
    mode: ModeCell,
    /// The mode seen at the start of the previous chain, to log changes.
    last_mode: Mutex<Option<PermissionMode>>,
    /// Background processes started by `shell` steps with `background`.
    procs: Processes,
}

impl Executor {
    /// Fails only on an invalid glob in `config.safety`.
    pub fn new(
        workspace: impl Into<PathBuf>,
        config: Config,
        checker: Arc<dyn ExpectationChecker>,
        checkpoints: Arc<dyn CheckpointBackend>,
        extensions: Vec<Arc<dyn Extension>>,
    ) -> anyhow::Result<Self> {
        let workspace = absolute(&workspace.into());
        let mut tools = HashMap::new();
        let mut predicates = HashMap::new();
        for (i, ext) in extensions.iter().enumerate() {
            for t in ext.tools() {
                tools.entry(t.name.clone()).or_insert((i, t));
            }
            for p in ext.predicates() {
                predicates.entry(p.name).or_insert(i);
            }
        }
        let specs: Vec<ToolSpec> = tools.values().map(|(_, t)| t.clone()).collect();
        let classifier = GlobClassifier::new(&config.safety, &specs)?.with_workspace(&workspace);
        let mut tool_names: Vec<String> = tools.keys().cloned().collect();
        for t in [LOGS_TOOL, STOP_TOOL] {
            if !tools.contains_key(t) {
                tool_names.push(t.to_owned());
            }
        }
        tool_names.sort();
        let mut predicate_names: Vec<String> = predicates.keys().cloned().collect();
        predicate_names.sort();
        let mode = ModeCell::new(config.safety.mode);
        let shell = detect_shell().clone();
        let procs = Processes::new(workspace.clone(), shell.clone());
        Ok(Self {
            workspace,
            config,
            checker,
            checkpoints,
            extensions,
            classifier,
            tools,
            predicates,
            tool_names,
            predicate_names,
            shell,
            mode,
            last_mode: Mutex::new(None),
            procs,
        })
    }

    /// Share `cell` as the permission mode, so it can be switched while the
    /// executor runs. The next chain picks the new value up.
    pub fn with_mode(mut self, cell: ModeCell) -> Self {
        self.mode = cell;
        self
    }

    /// The live permission mode (a handle to the shared cell).
    pub fn mode(&self) -> ModeCell {
        self.mode.clone()
    }

    /// Log a mode switch once, at the start of the first chain that runs
    /// under the new mode. The first value seen is recorded silently.
    fn note_mode(&self, cx: &RunContext<'_>) {
        let now = self.mode.get();
        let prev = self.last_mode.lock().unwrap().replace(now);
        if prev.is_some_and(|p| p != now) {
            cx.events.emit(Event::PermissionModeChanged { mode: now });
        }
    }

    /// Tell the UI where a step lands: for an edit, the line its `find`
    /// text starts on, matched the way `edit` does (including its CRLF
    /// tolerance), silent when the file or the text cannot be found; for a
    /// write, whether the target exists. Called before approval and again
    /// right before the step runs, as earlier steps may have moved things.
    fn locate(&self, step: &Step, cx: &RunContext<'_>) {
        let (path, find) = match &step.action {
            Action::Edit { path, find, .. } => (path, find),
            Action::MultiEdit { path, edits } => match edits.first() {
                Some(first) => (path, &first.find),
                None => return,
            },
            Action::Write { path, .. } => {
                cx.events.emit(Event::WriteLocated {
                    chain_id: cx.chain_id.to_owned(),
                    step_id: step.id.clone(),
                    exists: resolve(&self.workspace, path).exists(),
                });
                return;
            }
            _ => return,
        };
        if find.is_empty() {
            return;
        }
        let Ok(content) = std::fs::read_to_string(resolve(&self.workspace, path)) else {
            return;
        };
        let mut at = content.find(find.as_str());
        if at.is_none()
            && content.contains("\r\n")
            && find.contains('\n')
            && !find.contains("\r\n")
        {
            at = content.find(find.replace('\n', "\r\n").as_str());
        }
        if let Some(at) = at {
            let line = 1 + content[..at].matches('\n').count() as u32;
            cx.events.emit(Event::EditLocated {
                chain_id: cx.chain_id.to_owned(),
                step_id: step.id.clone(),
                line,
            });
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn classifier(&self) -> &GlobClassifier {
        &self.classifier
    }

    /// The background processes of this session (for the UI and shutdown).
    pub fn processes(&self) -> &Processes {
        &self.procs
    }

    /// Stop every background process; one line per process stopped.
    pub async fn stop_background(&self) -> Vec<String> {
        self.procs.stop_all().await
    }

    /// After a cancelled chain, stop the background processes too.
    async fn after_run(&self, cancel: &prometheus_protocol::Cancel, events: &dyn prometheus_protocol::EventSink) {
        if !cancel.is_cancelled() || self.procs.list().is_empty() {
            return;
        }
        let stopped = self.procs.stop_all().await;
        events.emit(Event::Notice {
            level: NoticeLevel::Info,
            message: format!("cancelled: {}", stopped.join("; ")),
        });
    }

    /// Name of the shell `shell` steps run in (`bash`, `powershell` or `sh`).
    pub fn shell_name(&self) -> String {
        self.shell.name()
    }

    fn max_steps(&self, cx_max: u32) -> u32 {
        [cx_max, self.config.chain.max_steps]
            .into_iter()
            .filter(|&n| n > 0)
            .min()
            .unwrap_or(u32::MAX)
    }

    fn is_observe(&self, step: &Step) -> bool {
        match &step.action {
            Action::Custom { tool, .. } if tool == LOGS_TOOL => true,
            Action::Custom { tool, .. } => self.tools.get(tool).is_some_and(|(_, t)| t.observe),
            a => a.is_observe(),
        }
    }

    fn approval_reason(&self, chain: &Chain, classes: &[SideEffect]) -> Option<String> {
        let list = |pred: &dyn Fn(SideEffect) -> bool| -> Vec<String> {
            chain
                .steps
                .iter()
                .zip(classes)
                .filter(|(_, c)| pred(**c))
                .map(|(s, _)| format!("{} {}", s.id, render::one_line(&s.action.summary(), 80)))
                .collect()
        };
        match self.mode.get() {
            PermissionMode::Autonomous => None,
            PermissionMode::AskIrreversible => {
                let l = list(&|c| c == SideEffect::Irreversible);
                (!l.is_empty()).then(|| format!("irreversible: {}", l.join("; ")))
            }
            PermissionMode::AskMutating => {
                let l = list(&|c| c.is_mutating());
                (!l.is_empty()).then(|| format!("changes the workspace: {}", l.join("; ")))
            }
        }
    }

    /// A report for a chain that never ran (rejected, declined, blocked).
    fn unrun(
        &self,
        cx: &RunContext<'_>,
        chain: &Chain,
        outcome: ChainOutcome,
        started: std::time::Instant,
    ) -> ChainReport {
        let model_text = match &outcome {
            ChainOutcome::Rejected { errors } => render::rejected(cx.chain_id, errors),
            ChainOutcome::Declined { reason } => render::declined(cx.chain_id, reason),
            _ => String::new(),
        };
        let steps = chain
            .steps
            .iter()
            .map(|s| {
                let mut r = pending_report(s);
                r.status = StepStatus::Skipped;
                r
            })
            .collect();
        let report = ChainReport {
            chain_id: cx.chain_id.to_owned(),
            note: chain.note.clone(),
            atomic: chain.atomic,
            steps,
            outcome,
            duration_ms: started.elapsed().as_millis() as u64,
            model_text,
        };
        cx.events.emit(Event::ChainFinished {
            report: report.clone(),
        });
        report
    }

    async fn run_chain(
        &self,
        chain: Chain,
        classes: Vec<SideEffect>,
        cx: &RunContext<'_>,
        started: std::time::Instant,
    ) -> ChainReport {
        let deadline = Instant::now() + self.chain_limit();
        let mut run = ChainRun::new(&chain);
        for (i, step) in chain.steps.iter().enumerate() {
            // Earlier steps may have moved an edit's text since approval.
            self.locate(step, cx);
            if self
                .run_one(i, step, classes[i], &mut run, deadline, cx)
                .await
            {
                break;
            }
        }
        self.conclude(&chain, &classes, run, cx, started).await
    }

    fn chain_limit(&self) -> Duration {
        Duration::from_secs(self.config.chain.timeout_secs.max(1))
    }

    /// Run the step at `i`: checkpoint, run, log, check, emit. Returns true
    /// on a surprise (recorded in `run`).
    async fn run_one(
        &self,
        i: usize,
        step: &Step,
        class: SideEffect,
        st: &mut ChainRun,
        deadline: Instant,
        cx: &RunContext<'_>,
    ) -> bool {
        let chain_id = cx.chain_id;
        let limit = self.chain_limit();
        let reports = &mut st.reports;
        let t0 = std::time::Instant::now();
        reports[i].status = StepStatus::Running;
        cx.events.emit(Event::StepStarted {
            chain_id: chain_id.to_owned(),
            step_id: step.id.clone(),
            summary: step.action.summary(),
        });

        let pre_failure = if cx.cancel.is_cancelled() {
            Some("cancelled by the user before it ran".to_owned())
        } else if Instant::now() >= deadline {
            Some(format!(
                "not started: the chain's {}s time limit was reached",
                limit.as_secs()
            ))
        } else {
            None
        };

        let mut pre_failure = pre_failure;
        if pre_failure.is_none() && class.is_mutating() {
            match self
                .checkpoints
                .snapshot(&format!("{chain_id}-{}", step.id))
                .await
            {
                Ok(cp) => {
                    cx.events.emit(Event::Checkpointed {
                        chain_id: chain_id.to_owned(),
                        step_id: step.id.clone(),
                        checkpoint: cp.clone(),
                    });
                    reports[i].checkpoint = Some(cp);
                }
                Err(e) => pre_failure = Some(format!("not run: checkpoint failed: {e:#}")),
            }
        }

        let run = match pre_failure {
            Some(why) => StepRun::failed(why),
            None => self.run_step(step, chain_id, deadline, limit, cx).await,
        };

        // Output, logs.
        let log_path = if run.log_path.is_some() {
            run.log_path.clone()
        } else if run.log && !run.output.is_empty() {
            match write_log(&self.workspace, chain_id, &step.id, &run.output) {
                Ok(p) => Some(p),
                Err(e) => {
                    cx.events.emit(Event::Notice {
                        level: NoticeLevel::Warn,
                        message: format!("could not write log for {chain_id}-{}: {e}", step.id),
                    });
                    None
                }
            }
        } else {
            None
        };
        let display = run.shown.as_deref().unwrap_or(&run.output);
        let shown = if run.shown.is_some() {
            crate::output::Shown {
                text: display.to_owned(),
                total_lines: display.lines().count(),
                truncated: run.capped,
            }
        } else {
            head_tail(
                display,
                self.config.output.head_lines,
                self.config.output.tail_lines,
            )
        };
        if !display.is_empty() || run.exit_code.is_some() || !run.images.is_empty() {
            reports[i].output = Some(StepOutput {
                shown: shown.text.clone(),
                total_lines: shown.total_lines,
                truncated: shown.truncated,
                log_path: log_path.clone(),
                exit_code: run.exit_code,
                images: run.images.clone(),
            });
        }

        // Expectations.
        let predicates = self.check(step, &run).await;
        let failed = predicates.iter().any(|p| !p.passed);
        let has_expect = step.expect.as_ref().is_some_and(|e| !e.is_empty());
        reports[i].status = if failed {
            StepStatus::Surprised
        } else if !has_expect && self.is_observe(step) {
            StepStatus::Observed
        } else {
            StepStatus::Passed
        };
        reports[i].predicates = predicates;
        reports[i].duration_ms = t0.elapsed().as_millis() as u64;

        if self.is_observe(step) && !failed {
            st.observed.push(Observed {
                header: observe_header(step, &shown, log_path.as_deref(), run.note.as_deref()),
                text: shown.text.clone(),
            });
        }
        cx.events.emit(Event::StepFinished {
            chain_id: chain_id.to_owned(),
            report: st.reports[i].clone(),
        });

        if let Action::Finish { summary } = &step.action {
            st.finish = Some((summary.clone(), run.checks.clone()));
        }
        if let Some(a) = &run.advice {
            st.advice.push(format!("note: {} {a}", step.id));
        }
        if let (Some(line), false) = (&run.extra, failed) {
            st.extra.push(line.clone());
        }
        if failed {
            st.surprise = Some(Surprised {
                index: i,
                output: run.output.clone(),
                log_path,
            });
        }
        failed
    }

    /// Outcome and model text for a chain that ran (to the end or to its
    /// first surprise); emits `ChainFinished`.
    async fn conclude(
        &self,
        chain: &Chain,
        classes: &[SideEffect],
        st: ChainRun,
        cx: &RunContext<'_>,
        started: std::time::Instant,
    ) -> ChainReport {
        let chain_id = cx.chain_id;
        let ChainRun {
            mut reports,
            observed,
            surprise,
            finish,
            advice,
            extra: step_extra,
        } = st;
        let (outcome, mut model_text) = match surprise {
            None => {
                let mut extra = step_extra;
                let outcome = match finish {
                    Some((summary, checks)) => {
                        extra.push(if checks.is_empty() {
                            "finish: no final checks configured".to_owned()
                        } else {
                            format!("finish: final checks passed ({})", checks.join(", "))
                        });
                        ChainOutcome::Finished {
                            summary,
                            checks_passed: true,
                        }
                    }
                    None => ChainOutcome::Clean,
                };
                extra.extend(advice.iter().cloned());
                (
                    outcome,
                    render::clean(chain_id, &reports, &extra, &observed),
                )
            }
            Some(s) => {
                self.handle_surprise(chain, classes, &mut reports, s, &observed, cx)
                    .await
            }
        };
        if matches!(outcome, ChainOutcome::Surprise { .. }) {
            for a in &advice {
                model_text.push('\n');
                model_text.push_str(a);
            }
        }

        let report = ChainReport {
            chain_id: chain_id.to_owned(),
            note: chain.note.clone(),
            atomic: chain.atomic,
            steps: reports,
            outcome,
            duration_ms: started.elapsed().as_millis() as u64,
            model_text,
        };
        cx.events.emit(Event::ChainFinished {
            report: report.clone(),
        });
        report
    }

    /// Restore the workspace, set statuses, emit `Surprise`/`RolledBack` and
    /// render the surprise report.
    async fn handle_surprise(
        &self,
        chain: &Chain,
        classes: &[SideEffect],
        reports: &mut [StepReport],
        s: Surprised,
        observed: &[Observed],
        cx: &RunContext<'_>,
    ) -> (ChainOutcome, String) {
        let chain_id = cx.chain_id;
        let k = s.index;
        let step = &chain.steps[k];
        let (expected, got) = expected_got(&reports[k].predicates);
        cx.events.emit(Event::Surprise {
            chain_id: chain_id.to_owned(),
            step_id: step.id.clone(),
            expected: expected.clone(),
            got: got.clone(),
        });

        let target = if chain.atomic {
            (0..=k).find_map(|j| reports[j].checkpoint.clone().map(|c| (j, c)))
        } else {
            reports[k].checkpoint.clone().map(|c| (k, c))
        };
        let label = |j: usize| format!("{} {}", chain.steps[j].id, chain.steps[j].action.verb());
        let kept: Vec<String> = (0..k)
            .filter(|&j| {
                classes[j].is_mutating()
                    && matches!(reports[j].status, StepStatus::Passed | StepStatus::Observed)
            })
            .map(label)
            .collect();
        let kept_note = |prefix: &str| {
            if kept.is_empty() {
                prefix.to_owned()
            } else {
                format!("{prefix} ({} kept)", kept.join(", "))
            }
        };

        let workspace = match target {
            None => {
                if kept.is_empty() || chain.atomic {
                    "unchanged".to_owned()
                } else {
                    format!("not changed by {} ({} kept)", step.id, kept.join(", "))
                }
            }
            Some((j, cp)) => match self.checkpoints.restore(&cp).await {
                Ok(sum) => {
                    let text = if chain.atomic {
                        let rolled: Vec<String> = (j..k)
                            .filter(|&x| {
                                matches!(
                                    reports[x].status,
                                    StepStatus::Passed | StepStatus::Observed
                                )
                            })
                            .collect::<Vec<_>>()
                            .into_iter()
                            .inspect(|&x| reports[x].status = StepStatus::RolledBack)
                            .filter(|&x| classes[x].is_mutating())
                            .map(label)
                            .collect();
                        if rolled.is_empty() {
                            "restored to chain start".to_owned()
                        } else {
                            format!(
                                "restored to chain start ({} rolled back)",
                                rolled.join(", ")
                            )
                        }
                    } else {
                        kept_note(&format!("restored to before {}", step.id))
                    };
                    cx.events.emit(Event::RolledBack {
                        chain_id: chain_id.to_owned(),
                        to: cp,
                        description: format!(
                            "{text}; {} file(s) restored, {} removed",
                            sum.files_restored, sum.files_removed
                        ),
                    });
                    text
                }
                Err(e) => {
                    let text = format!(
                        "NOT restored (restoring the checkpoint before {} failed: {e:#}); files may be partly changed",
                        chain.steps[j].id
                    );
                    cx.events.emit(Event::Error {
                        message: format!("{chain_id}: {text}"),
                    });
                    text
                }
            },
        };

        let mut not_run = Vec::new();
        for (j, r) in reports.iter_mut().enumerate().skip(k + 1) {
            r.status = StepStatus::Skipped;
            not_run.push(chain.steps[j].id.clone());
        }

        let text = render::surprise(
            &SurpriseText {
                chain_id,
                step,
                expected,
                got,
                output: &s.output,
                log_path: s.log_path.as_deref(),
                tail: self.config.output.tail_lines,
                workspace: workspace.clone(),
                not_run,
            },
            observed,
        );
        let outcome = match &step.action {
            Action::Finish { summary } => ChainOutcome::Finished {
                summary: summary.clone(),
                checks_passed: false,
            },
            _ => ChainOutcome::Surprise {
                step_id: step.id.clone(),
                workspace,
            },
        };
        (outcome, text)
    }

    /// Extension hooks. `Err` carries the chain and why it was blocked.
    async fn hooks(&self, chain: Chain, cx: &RunContext<'_>) -> Result<Chain, (Chain, String)> {
        let mut chain = chain;
        let mut replaced_by = Vec::new();
        for ext in &self.extensions {
            match ext.before_chain(&chain).await {
                HookDecision::Continue => {}
                HookDecision::Replace { chain: c } => {
                    chain = c;
                    replaced_by.push(ext.name().to_owned());
                }
                HookDecision::Block { reason } => {
                    let reason = format!("blocked by {}: {reason}", ext.name());
                    return Err((chain, reason));
                }
            }
        }
        if !replaced_by.is_empty() {
            cx.events.emit(Event::Notice {
                level: NoticeLevel::Info,
                message: format!(
                    "chain {} rewritten by {}",
                    cx.chain_id,
                    replaced_by.join(", ")
                ),
            });
            cx.events.emit(Event::ChainParsed {
                chain_id: cx.chain_id.to_owned(),
                chain: chain.clone(),
            });
        }
        Ok(chain)
    }

    fn validation_context(&self, cx: &RunContext<'_>) -> ValidationContext<'_> {
        ValidationContext {
            classifier: &self.classifier,
            max_steps: self.max_steps(cx.max_steps),
            custom_tools: &self.tool_names,
            custom_predicates: &self.predicate_names,
        }
    }

    /// Validation, classification, approval, then the run.
    async fn run_checked(
        &self,
        chain: Chain,
        cx: &RunContext<'_>,
        started: std::time::Instant,
    ) -> ChainReport {
        // 2. Validation.
        if let Err(errors) = validate(&chain, &self.validation_context(cx)) {
            cx.events.emit(Event::ChainRejected {
                chain_id: cx.chain_id.to_owned(),
                errors: errors.clone(),
            });
            return self.unrun(cx, &chain, ChainOutcome::Rejected { errors }, started);
        }

        // 3. Classification and approval.
        let classes: Vec<SideEffect> = chain
            .steps
            .iter()
            .map(|s| self.classifier.classify(s))
            .collect();
        for step in &chain.steps {
            self.locate(step, cx);
        }
        if let Some(reason) = self.approval_reason(&chain, &classes) {
            let request_id = format!("{}-approval", cx.chain_id);
            cx.events.emit(Event::ApprovalRequested {
                request_id: request_id.clone(),
                chain_id: cx.chain_id.to_owned(),
                reason: reason.clone(),
            });
            let approved = cx.approver.approve(cx.chain_id, &chain, &reason).await;
            cx.events.emit(Event::ApprovalResolved {
                request_id,
                approved,
            });
            if !approved {
                let reason = format!("the user declined it ({reason})");
                return self.unrun(cx, &chain, ChainOutcome::Declined { reason }, started);
            }
        }
        if cx.cancel.is_cancelled() {
            return self.unrun(
                cx,
                &chain,
                ChainOutcome::Declined {
                    reason: "cancelled by the user".into(),
                },
                started,
            );
        }

        // 4. Run.
        self.run_chain(chain, classes, cx, started).await
    }

    /// Whether steps may start before the whole chain is known: nothing may
    /// need approval up front, and no extension may rewrite the chain.
    fn starts_early(&self) -> bool {
        !matches!(self.mode.get(), PermissionMode::AskMutating)
            && self.extensions.iter().all(|e| !e.rewrites_chains())
    }

    /// May this streamed step start before the chain is complete? `finish`
    /// and irreversible steps wait for the whole chain (chain-level rules
    /// and approval apply to them), as do steps past the cap.
    fn may_start_early(step: &Step, index: usize, class: SideEffect, cap: u32) -> bool {
        (index as u32) < cap
            && !matches!(step.action, Action::Finish { .. })
            && class != SideEffect::Irreversible
    }

    /// Run a chain whose steps arrive one by one (see `run_streamed`).
    async fn stream_chain(&self, feed: &mut dyn StepFeed, cx: RunContext<'_>) -> StreamedRun {
        let started = std::time::Instant::now();
        let cap = self.max_steps(cx.max_steps);
        let mut fed: Vec<Step> = Vec::new();
        let mut classes: Vec<SideEffect> = Vec::new();
        let mut seen = HashSet::new();
        let mut st = ChainRun {
            reports: Vec::new(),
            observed: Vec::new(),
            surprise: None,
            finish: None,
            advice: Vec::new(),
            extra: Vec::new(),
        };
        let mut deadline: Option<Instant> = None;
        // Once a step is held back (it may not start early, fails its own
        // checks, or surprised), nothing after it starts until the end.
        let mut halted = false;

        let done = loop {
            let step = match feed.next().await {
                FeedItem::Done(r) => break r,
                FeedItem::Step(step) => step,
            };
            let i = fed.len();
            fed.push(step.clone());
            if halted {
                continue;
            }
            let class = self.classifier.classify(&step);
            let errors = validate_step(&step, i, &mut seen, &self.validation_context(&cx));
            if !errors.is_empty()
                || !Self::may_start_early(&step, i, class, cap)
                || cx.cancel.is_cancelled()
            {
                halted = true;
                continue;
            }
            let dl = *deadline.get_or_insert_with(|| Instant::now() + self.chain_limit());
            st.reports.push(pending_report(&step));
            classes.push(class);
            self.locate(&step, &cx);
            if self.run_one(i, &step, class, &mut st, dl, &cx).await {
                halted = true;
            }
        };

        let ran = st.reports.len();
        let chain = match done {
            Err(_) if ran == 0 => return StreamedRun::NoChain { report: None },
            Err(error) => {
                let steps = Chain {
                    note: String::new(),
                    atomic: false,
                    steps: fed,
                };
                let report = self
                    .reject_after_run(&steps, &classes, st, vec![error], &cx, started)
                    .await;
                return StreamedRun::NoChain {
                    report: Some(report),
                };
            }
            Ok(chain) => chain,
        };
        if ran == 0 {
            return StreamedRun::Chain(self.run(chain, cx).await);
        }

        // What ran must be what the model meant. If the whole chain says
        // otherwise, undo it and run the chain as sent.
        if chain.steps.get(..ran) != Some(&fed[..ran]) {
            self.restore_ran(&fed, &classes, &mut st.reports, &cx).await;
            cx.events.emit(Event::Notice {
                level: NoticeLevel::Warn,
                message: format!(
                    "chain {}: the steps that started early differ from the finished chain; running it again from the start",
                    cx.chain_id
                ),
            });
            return StreamedRun::Chain(self.run(chain, cx).await);
        }

        // Hooks see the whole chain. Extensions that start steps early say
        // they never rewrite or block; if one does, undo and honor it.
        let chain = match self.hooks(chain.clone(), &cx).await {
            Ok(c) if c == chain => c,
            Ok(c) => {
                self.restore_ran(&chain.steps, &classes, &mut st.reports, &cx)
                    .await;
                return StreamedRun::Chain(self.run_checked(c, &cx, started).await);
            }
            Err((c, reason)) => {
                self.restore_ran(&chain.steps, &classes, &mut st.reports, &cx)
                    .await;
                return StreamedRun::Chain(self.unrun(
                    &cx,
                    &c,
                    ChainOutcome::Declined { reason },
                    started,
                ));
            }
        };

        if let Err(errors) = validate(&chain, &self.validation_context(&cx)) {
            let report = self
                .reject_after_run(&chain, &classes, st, errors, &cx, started)
                .await;
            return StreamedRun::Chain(report);
        }
        let all: Vec<SideEffect> = chain
            .steps
            .iter()
            .map(|s| self.classifier.classify(s))
            .collect();
        if self.approval_reason(&chain, &all).is_some() {
            // Early starts skip irreversible steps, so this is reached when
            // the mode was switched to ask while the chain streamed in.
            // Approval must never be skipped: undo and ask for all of it.
            self.restore_ran(&chain.steps, &classes, &mut st.reports, &cx)
                .await;
            return StreamedRun::Chain(self.run_checked(chain, &cx, started).await);
        }

        // Run the rest.
        st.reports
            .extend(chain.steps[ran..].iter().map(pending_report));
        if st.surprise.is_none() {
            let dl = deadline.unwrap_or_else(|| Instant::now() + self.chain_limit());
            for (i, step) in chain.steps.iter().enumerate().skip(ran) {
                self.locate(step, &cx);
                if self.run_one(i, step, all[i], &mut st, dl, &cx).await {
                    break;
                }
            }
        }
        StreamedRun::Chain(self.conclude(&chain, &all, st, &cx, started).await)
    }

    /// Restore the workspace to before the first step of `steps` that took
    /// a checkpoint and mark every step that ran as rolled back. Returns the
    /// workspace line for the report.
    async fn restore_ran(
        &self,
        steps: &[Step],
        classes: &[SideEffect],
        reports: &mut [StepReport],
        cx: &RunContext<'_>,
    ) -> String {
        let ran: Vec<usize> = (0..reports.len())
            .filter(|&j| !matches!(reports[j].status, StepStatus::Pending | StepStatus::Skipped))
            .collect();
        for &j in &ran {
            reports[j].status = StepStatus::RolledBack;
        }
        let Some((j, cp)) = ran
            .iter()
            .find_map(|&j| reports[j].checkpoint.clone().map(|c| (j, c)))
        else {
            return "unchanged".into();
        };
        match self.checkpoints.restore(&cp).await {
            Ok(sum) => {
                let rolled: Vec<String> = ran
                    .iter()
                    .filter(|&&x| classes.get(x).is_some_and(|c| c.is_mutating()))
                    .map(|&x| format!("{} {}", steps[x].id, steps[x].action.verb()))
                    .collect();
                let text = if rolled.is_empty() {
                    "restored to chain start".to_owned()
                } else {
                    format!(
                        "restored to chain start ({} rolled back)",
                        rolled.join(", ")
                    )
                };
                cx.events.emit(Event::RolledBack {
                    chain_id: cx.chain_id.to_owned(),
                    to: cp,
                    description: format!(
                        "{text}; {} file(s) restored, {} removed",
                        sum.files_restored, sum.files_removed
                    ),
                });
                text
            }
            Err(e) => {
                let text = format!(
                    "NOT restored (restoring the checkpoint before {} failed: {e:#}); files may be partly changed",
                    steps[j].id
                );
                cx.events.emit(Event::Error {
                    message: format!("{}: {text}", cx.chain_id),
                });
                text
            }
        }
    }

    /// A streamed chain that may not run after all (it failed validation,
    /// or the model never finished it) after some of its steps ran: undo
    /// them and report a rejection.
    async fn reject_after_run(
        &self,
        chain: &Chain,
        classes: &[SideEffect],
        st: ChainRun,
        errors: Vec<String>,
        cx: &RunContext<'_>,
        started: std::time::Instant,
    ) -> ChainReport {
        let mut reports = st.reports;
        let workspace = self
            .restore_ran(&chain.steps, classes, &mut reports, cx)
            .await;
        reports.extend(chain.steps[reports.len()..].iter().map(|s| {
            let mut r = pending_report(s);
            r.status = StepStatus::Skipped;
            r
        }));
        cx.events.emit(Event::ChainRejected {
            chain_id: cx.chain_id.to_owned(),
            errors: errors.clone(),
        });
        let report = ChainReport {
            chain_id: cx.chain_id.to_owned(),
            note: chain.note.clone(),
            atomic: chain.atomic,
            steps: reports,
            model_text: render::rejected_after_run(cx.chain_id, &errors, &workspace),
            outcome: ChainOutcome::Rejected { errors },
            duration_ms: started.elapsed().as_millis() as u64,
        };
        cx.events.emit(Event::ChainFinished {
            report: report.clone(),
        });
        report
    }

    async fn check(&self, step: &Step, run: &StepRun) -> Vec<PredicateResult> {
        if let Some(why) = &run.failure {
            // A multi-edit's `applied` is its pair count, whatever was written.
            let shown = match &step.action {
                Action::MultiEdit { .. } => effective_expect(step),
                _ => step.expect.clone(),
            };
            let expected = shown
                .as_ref()
                .map(describe_expect)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "step runs".into());
            return vec![PredicateResult::fail("run", expected, why.clone())];
        }
        let mut preds = Vec::new();
        if let Some(f) = &run.final_failure {
            preds.push(PredicateResult::fail(
                "final_checks",
                format!("final checks pass ({})", run.checks.join(", ")),
                f.clone(),
            ));
        } else if !run.checks.is_empty() {
            preds.push(PredicateResult::pass(
                "final_checks",
                format!("final checks pass ({})", run.checks.join(", ")),
                "",
            ));
        }
        let Some(expect) = effective_expect(step) else {
            return preds;
        };
        if expect.is_empty() {
            return preds;
        }
        let obs = Observation {
            kind: step.action.kind(),
            output: run.output.clone(),
            exit_code: run.exit_code,
            applied: run.applied,
            lines_changed: run.lines_changed,
            workspace: self.workspace.clone(),
            path: run.path.clone(),
            junit_reports: Vec::new(),
        };
        let mut builtin = expect.clone();
        let custom = std::mem::take(&mut builtin.custom);
        if !builtin.is_empty() {
            preds.extend(self.checker.check(&builtin, &obs).await);
        }
        for (name, arg) in &custom {
            let r = match self
                .predicates
                .get(name)
                .and_then(|&i| self.extensions.get(i))
            {
                Some(ext) => match ext.check_predicate(name, arg, &obs).await {
                    Ok(r) => r,
                    Err(e) => PredicateResult::fail(
                        name,
                        format!("{name}: {arg}"),
                        format!("error: {e:#}"),
                    ),
                },
                None => PredicateResult::fail(name, format!("{name}: {arg}"), "unknown predicate"),
            };
            preds.push(r);
        }
        // An edit whose match count is off never applied; make sure that
        // reads as a surprise even if the checker skipped `applied`.
        match (&step.action, expect.applied, run.applied) {
            (Action::Edit { .. } | Action::MultiEdit { .. }, Some(want), Some(got))
                if want != got && preds.iter().all(|p| p.passed) =>
            {
                preds.push(PredicateResult::fail(
                    "applied",
                    format!("applied {want}"),
                    format!("applied {got}"),
                ));
            }
            _ => {}
        }
        preds
    }

    async fn run_step(
        &self,
        step: &Step,
        chain_id: &str,
        deadline: Instant,
        limit: Duration,
        cx: &RunContext<'_>,
    ) -> StepRun {
        match &step.action {
            Action::Read { path, lines } => self.read(path, *lines),
            Action::Edit {
                path,
                find,
                replace,
            } => {
                let want = step.expect.as_ref().and_then(|e| e.applied).unwrap_or(1);
                self.edit(path, find, replace, want)
            }
            Action::MultiEdit { path, edits } => self.multi_edit(path, edits),
            Action::Write { path, content } => self.write(path, content),
            Action::Shell {
                cmd,
                timeout_secs,
                background: Some(bg),
                ..
            } => {
                let secs = bg
                    .ready
                    .as_ref()
                    .and_then(|r| r.timeout_secs)
                    .or(*timeout_secs)
                    .unwrap_or(DEFAULT_READY_SECS)
                    .max(1);
                let step_deadline = deadline.min(Instant::now() + Duration::from_secs(secs));
                let events = cx.events;
                let mut on_line = |line: &str| {
                    events.emit(Event::StepOutputDelta {
                        chain_id: chain_id.to_owned(),
                        step_id: step.id.clone(),
                        text: format!("{line}\n"),
                    })
                };
                let s = self
                    .procs
                    .start(&bg.name, cmd, bg.ready.as_ref(), step_deadline, cx.cancel, &mut on_line)
                    .await;
                StepRun {
                    output: s.output,
                    failure: s.failure,
                    log_path: (!s.log_path.is_empty()).then_some(s.log_path),
                    extra: Some(s.status),
                    ..StepRun::default()
                }
            }
            Action::Custom { tool, args } if tool == LOGS_TOOL => self.logs(args),
            Action::Custom { tool, args } if tool == STOP_TOOL => self.stop(args).await,
            Action::Shell {
                cmd, timeout_secs, ..
            } => {
                let step_deadline = match timeout_secs {
                    Some(t) => deadline.min(Instant::now() + Duration::from_secs((*t).max(1))),
                    None => deadline,
                };
                let r = self.shell(cmd, chain_id, &step.id, step_deadline, cx).await;
                let mut run =
                    StepRun::from_shell(r, step_deadline == deadline, limit, *timeout_secs);
                run.log = true;
                run
            }
            Action::Finish { .. } => self.finish(chain_id, &step.id, deadline, limit, cx).await,
            Action::Custom { tool, args } => self.custom(tool, args, deadline, limit, cx).await,
        }
    }

    /// `{"do":"logs","name":"web","lines":40}`: recent output of a
    /// background process. `name` may be left out when only one exists.
    fn logs(&self, args: &serde_json::Map<String, serde_json::Value>) -> StepRun {
        let name = match proc_name(args) {
            Some(n) => n,
            None => match self.procs.list().as_slice() {
                [only] => only.name.clone(),
                [] => return StepRun::failed("no background process is running".into()),
                many => {
                    let names: Vec<&str> = many.iter().map(|p| p.name.as_str()).collect();
                    return StepRun::failed(format!("`logs` needs a `name` ({})", names.join(", ")));
                }
            },
        };
        let lines = match args.get("lines") {
            Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(50) as usize,
            Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(50),
            _ => 50,
        };
        match self.procs.logs(&name, lines) {
            Ok(l) => StepRun {
                output: l.text,
                note: Some(l.header),
                ..StepRun::default()
            },
            Err(why) => StepRun::failed(why),
        }
    }

    /// `{"do":"stop","name":"web"}`; without a name (or `"*"`) stops all.
    async fn stop(&self, args: &serde_json::Map<String, serde_json::Value>) -> StepRun {
        let lines = match proc_name(args).filter(|n| n != "*") {
            Some(name) => match self.procs.stop(&name).await {
                Some(line) => vec![line],
                None => vec![format!("no background process named `{name}` was running")],
            },
            None => {
                let all = self.procs.stop_all().await;
                if all.is_empty() {
                    vec!["no background process was running".to_owned()]
                } else {
                    all
                }
            }
        };
        let output = lines.join("\n");
        StepRun {
            extra: Some(output.clone()),
            output,
            ..StepRun::default()
        }
    }

    async fn shell(
        &self,
        cmd: &str,
        chain_id: &str,
        step_id: &str,
        deadline: Instant,
        cx: &RunContext<'_>,
    ) -> std::io::Result<crate::shell::ShellRun> {
        let events = cx.events;
        let mut on_line = |line: &str| {
            events.emit(Event::StepOutputDelta {
                chain_id: chain_id.to_owned(),
                step_id: step_id.to_owned(),
                text: format!("{line}\n"),
            })
        };
        run_shell(
            &self.shell,
            cmd,
            &self.workspace,
            deadline,
            cx.cancel,
            &mut on_line,
        )
        .await
    }

    fn read(&self, path: &str, lines: Option<LineRange>) -> StepRun {
        let abs = resolve(&self.workspace, path);
        let mut run = StepRun {
            path: Some(abs.clone()),
            ..StepRun::default()
        };
        if abs.is_dir() {
            let mut names: Vec<String> = match std::fs::read_dir(&abs) {
                Ok(rd) => rd
                    .filter_map(|e| e.ok())
                    .map(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        if e.path().is_dir() {
                            format!("{n}/")
                        } else {
                            n
                        }
                    })
                    .collect(),
                Err(e) => return StepRun::failed(format!("cannot list {path}: {e}")),
            };
            names.sort();
            run.output = names.join("\n");
            return run;
        }
        let bytes = match std::fs::read(&abs) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return StepRun::failed(format!("file not found: {path}"));
            }
            Err(e) => return StepRun::failed(format!("cannot read {path}: {e}")),
        };
        if bytes.iter().take(8192).any(|&b| b == 0) {
            run.output = format!("(binary file, {} bytes)", bytes.len());
            return run;
        }
        let text = String::from_utf8_lossy(&bytes);
        let all: Vec<&str> = text.lines().collect();
        let total = all.len();
        let (start, mut end) = match lines {
            Some(r) => (r.start as usize, (r.end as usize).min(total)),
            None => (1, total),
        };
        if total == 0 {
            run.shown = Some("(empty file)".into());
            return run;
        }
        if start > total {
            run.shown = Some(format!(
                "(file has {total} lines; nothing at {start}-{})",
                lines.map(|r| r.end).unwrap_or(0)
            ));
            return run;
        }
        if end + 1 - start > READ_MAX_LINES {
            end = start + READ_MAX_LINES - 1;
            run.capped = true;
            run.note = Some(format!(
                "lines {start}-{end} of {total}; read with \"lines\" for more"
            ));
        }
        let width = end.to_string().len();
        let selected = &all[start - 1..end];
        run.output = if lines.is_none() && !run.capped {
            text.to_string()
        } else {
            selected.join("\n")
        };
        run.shown = Some(
            selected
                .iter()
                .enumerate()
                .map(|(n, l)| format!("{:>width$}\t{l}", start + n))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        run
    }

    fn edit(&self, path: &str, find: &str, replace: &str, want: u32) -> StepRun {
        let abs = resolve(&self.workspace, path);
        let content = match std::fs::read_to_string(&abs) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return StepRun::failed(format!("file not found: {path}"));
            }
            Err(e) => return StepRun::failed(format!("cannot read {path}: {e}")),
        };
        if find.is_empty() {
            return StepRun::failed("`find` is empty".into());
        }
        let (mut find, mut replace) = (find.to_owned(), replace.to_owned());
        let mut count = content.matches(&find).count();
        // Models write `\n`; tolerate a CRLF file.
        if count == 0 && content.contains("\r\n") && find.contains('\n') && !find.contains("\r\n") {
            let f2 = find.replace('\n', "\r\n");
            let c2 = content.matches(&f2).count();
            if c2 > 0 {
                find = f2;
                replace = replace.replace("\r\n", "\n").replace('\n', "\r\n");
                count = c2;
            }
        }
        let mut run = StepRun {
            path: Some(abs.clone()),
            applied: Some(count as u32),
            ..StepRun::default()
        };
        if count as u32 == want && count > 0 {
            let new = content.replace(&find, &replace);
            if let Err(e) = std::fs::write(&abs, &new) {
                return StepRun::failed(format!("cannot write {path}: {e}"));
            }
            let changed = lines_changed(&content, &new);
            run.lines_changed = Some(changed);
            run.output = format!(
                "replaced {count} match{} in {path} ({changed} lines changed)",
                if count == 1 { "" } else { "es" }
            );
        } else {
            run.lines_changed = Some(0);
            run.output =
                format!("`find` matched {count} time(s), expected {want}; {path} left unchanged");
            if let Some(hint) = match_hint(&content, &find, count) {
                run.output.push('\n');
                run.output.push_str(&hint);
            }
        }
        run
    }

    fn write(&self, path: &str, content: &str) -> StepRun {
        let abs = resolve(&self.workspace, path);
        if abs.is_dir() {
            return StepRun::failed(format!("{path} is a directory"));
        }
        let old = std::fs::read_to_string(&abs).ok();
        if let Err(e) = abs.parent().map_or(Ok(()), std::fs::create_dir_all) {
            return StepRun::failed(format!("cannot create the parent directory of {path}: {e}"));
        }
        if let Err(e) = std::fs::write(&abs, content) {
            return StepRun::failed(format!("cannot write {path}: {e}"));
        }
        let changed = lines_changed(old.as_deref().unwrap_or(""), content);
        let n = content.lines().count();
        let large = old
            .as_deref()
            .and_then(|o| edits::large_write(path, o, content));
        let output = match (&old, &large) {
            (None, _) => format!("created {path} ({n} lines)"),
            (Some(_), Some((size, _))) => {
                format!("wrote {path} ({n} lines, {changed} changed; {size})")
            }
            (Some(_), None) => format!("wrote {path} ({n} lines, {changed} changed)"),
        };
        StepRun {
            path: Some(abs),
            lines_changed: Some(changed),
            output,
            advice: large.and_then(|(_, a)| a),
            ..StepRun::default()
        }
    }

    /// Apply every pair or none, then write the file once.
    fn multi_edit(&self, path: &str, pairs: &[EditPair]) -> StepRun {
        let abs = resolve(&self.workspace, path);
        let content = match std::fs::read_to_string(&abs) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return StepRun::failed(format!("file not found: {path}"));
            }
            Err(e) => return StepRun::failed(format!("cannot read {path}: {e}")),
        };
        let done = match edits::apply(&content, pairs) {
            Ok(done) => done,
            Err(e) => {
                return StepRun {
                    path: Some(abs),
                    applied: Some(0),
                    lines_changed: Some(0),
                    output: e.detail,
                    failure: Some(format!("{}; {path} left unchanged", e.got)),
                    ..StepRun::default()
                };
            }
        };
        if let Err(e) = std::fs::write(&abs, &done.text) {
            return StepRun::failed(format!("cannot write {path}: {e}"));
        }
        let changed = lines_changed(&content, &done.text);
        let n = pairs.len();
        StepRun {
            path: Some(abs),
            applied: Some(n as u32),
            lines_changed: Some(changed),
            output: format!(
                "applied {n} edit{} to {path} ({} replacement{}, {changed} lines changed)",
                if n == 1 { "" } else { "s" },
                done.replacements,
                if done.replacements == 1 { "" } else { "s" },
            ),
            ..StepRun::default()
        }
    }

    async fn finish(
        &self,
        chain_id: &str,
        step_id: &str,
        deadline: Instant,
        limit: Duration,
        cx: &RunContext<'_>,
    ) -> StepRun {
        let mut run = StepRun {
            log: true,
            checks: self.config.final_checks.clone(),
            ..StepRun::default()
        };
        for check in &self.config.final_checks {
            run.output.push_str(&format!("$ {check}\n"));
            cx.events.emit(Event::StepOutputDelta {
                chain_id: chain_id.to_owned(),
                step_id: step_id.to_owned(),
                text: format!("$ {check}\n"),
            });
            match self.shell(check, chain_id, step_id, deadline, cx).await {
                Err(e) => {
                    run.failure = Some(format!("could not run final check `{check}`: {e}"));
                    return run;
                }
                Ok(r) => {
                    run.output.push_str(&r.output);
                    if !r.output.ends_with('\n') && !r.output.is_empty() {
                        run.output.push('\n');
                    }
                    match r.end {
                        End::TimedOut => {
                            run.failure = Some(format!(
                                "final check `{check}` timed out (chain limit {}s)",
                                limit.as_secs()
                            ));
                            return run;
                        }
                        End::Cancelled => {
                            run.failure =
                                Some(format!("final check `{check}` cancelled by the user"));
                            return run;
                        }
                        End::Exited => {}
                    }
                    run.exit_code = r.exit_code;
                    if r.exit_code != Some(0) {
                        let code = r
                            .exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "none".into());
                        run.final_failure = Some(format!("`{check}` exit {code}"));
                        return run;
                    }
                }
            }
        }
        run
    }

    async fn custom(
        &self,
        tool: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        deadline: Instant,
        limit: Duration,
        cx: &RunContext<'_>,
    ) -> StepRun {
        let Some(ext) = self
            .tools
            .get(tool)
            .and_then(|(i, _)| self.extensions.get(*i))
        else {
            return StepRun::failed(format!("no extension provides `{tool}`"));
        };
        let fut = ext.run_tool(tool, args, &self.workspace);
        tokio::pin!(fut);
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        let result = loop {
            tokio::select! {
                r = &mut fut => break Ok(r),
                _ = tokio::time::sleep_until(deadline) => break Err(format!("timed out (chain limit {}s)", limit.as_secs())),
                _ = ticker.tick() => if cx.cancel.is_cancelled() { break Err("cancelled by the user".to_owned()) },
            }
        };
        match result {
            Ok(Ok(out)) => {
                let mut run = StepRun {
                    output: out.output,
                    exit_code: out.exit_code,
                    images: out.images,
                    log: true,
                    ..StepRun::default()
                };
                // An observe tool comes back like a `read`: whole up to
                // READ_MAX_LINES, not cut to the shell's head and tail.
                if self.tools.get(tool).is_some_and(|(_, t)| t.observe) {
                    let total = run.output.lines().count();
                    if total > READ_MAX_LINES {
                        let head: Vec<&str> = run.output.lines().take(READ_MAX_LINES).collect();
                        run.shown = Some(head.join("\n"));
                        run.capped = true;
                        run.note = Some(format!("first {READ_MAX_LINES} of {total} lines"));
                    } else {
                        run.shown = Some(run.output.clone());
                    }
                }
                run
            }
            Ok(Err(e)) => StepRun::failed(format!("{tool} failed: {e:#}")),
            Err(why) => StepRun::failed(why),
        }
    }
}

#[async_trait]
impl ChainRunner for Executor {
    async fn begin_task(&self, task_id: &str) -> anyhow::Result<()> {
        self.checkpoints.begin_task(task_id).await
    }

    async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport {
        self.note_mode(&cx);
        let started = std::time::Instant::now();
        // 1. Extension hooks: rewrite or block.
        let chain = match self.hooks(chain, &cx).await {
            Ok(c) => c,
            Err((chain, reason)) => {
                return self.unrun(&cx, &chain, ChainOutcome::Declined { reason }, started);
            }
        };
        let report = self.run_checked(chain, &cx, started).await;
        self.after_run(cx.cancel, cx.events).await;
        report
    }

    async fn run_streamed(&self, feed: &mut dyn StepFeed, cx: RunContext<'_>) -> StreamedRun {
        let (cancel, events) = (cx.cancel, cx.events);
        let run = self.run_streamed_inner(feed, cx).await;
        self.after_run(cancel, events).await;
        run
    }

    async fn end_task(&self) -> anyhow::Result<()> {
        self.checkpoints.end_task().await
    }
}

impl Executor {
    async fn run_streamed_inner(&self, feed: &mut dyn StepFeed, cx: RunContext<'_>) -> StreamedRun {
        self.note_mode(&cx);
        if !self.starts_early() {
            loop {
                match feed.next().await {
                    FeedItem::Step(_) => {}
                    FeedItem::Done(Ok(chain)) => {
                        return StreamedRun::Chain(self.run(chain, cx).await);
                    }
                    FeedItem::Done(Err(_)) => return StreamedRun::NoChain { report: None },
                }
            }
        }
        self.stream_chain(feed, cx).await
    }
}

/// Per-step state of a chain while it runs.
struct ChainRun {
    reports: Vec<StepReport>,
    observed: Vec<Observed>,
    surprise: Option<Surprised>,
    /// A `finish` step ran: its summary and the final checks.
    finish: Option<(String, Vec<String>)>,
    /// Lines for the model about how steps were written (large rewrites).
    advice: Vec<String>,
    /// Lines for the clean report (background processes started/stopped).
    extra: Vec<String>,
}

impl ChainRun {
    fn new(chain: &Chain) -> Self {
        Self {
            reports: chain.steps.iter().map(pending_report).collect(),
            observed: Vec::new(),
            surprise: None,
            finish: None,
            advice: Vec::new(),
            extra: Vec::new(),
        }
    }
}

struct Surprised {
    index: usize,
    output: String,
    log_path: Option<String>,
}

/// What running one step produced.
#[derive(Default)]
struct StepRun {
    /// Full output; predicates check this.
    output: String,
    /// Display form when it differs from `output` (numbered `read` lines).
    shown: Option<String>,
    /// The display was capped (long `read`).
    capped: bool,
    /// Extra note for the observe header.
    note: Option<String>,
    exit_code: Option<i32>,
    applied: Option<u32>,
    lines_changed: Option<u32>,
    path: Option<PathBuf>,
    /// The step could not run or did not finish: the `got` text.
    failure: Option<String>,
    /// Write the full output to a log file.
    log: bool,
    /// Final checks (finish) and the first failing one.
    checks: Vec<String>,
    final_failure: Option<String>,
    /// A line for the model's report, e.g. a large file rewritten in full.
    advice: Option<String>,
    /// Log to point at instead of writing one (background processes).
    log_path: Option<String>,
    /// One line for the clean chain report.
    extra: Option<String>,
    /// Images from a custom tool, for the model.
    images: Vec<prometheus_protocol::Image>,
}

impl StepRun {
    fn failed(why: String) -> Self {
        Self {
            failure: Some(why),
            ..Self::default()
        }
    }

    fn from_shell(
        r: std::io::Result<crate::shell::ShellRun>,
        chain_limited: bool,
        limit: Duration,
        step_timeout: Option<u64>,
    ) -> Self {
        match r {
            Err(e) => Self::failed(format!("could not start the shell: {e}")),
            Ok(r) => {
                let failure = match r.end {
                    End::Exited => None,
                    End::Cancelled => Some("cancelled by the user".to_owned()),
                    End::TimedOut if chain_limited => {
                        Some(format!("timed out (chain limit {}s)", limit.as_secs()))
                    }
                    End::TimedOut => Some(format!(
                        "timed out after {}s (step timeout_secs)",
                        step_timeout.unwrap_or(0)
                    )),
                };
                Self {
                    output: r.output,
                    exit_code: r.exit_code,
                    failure,
                    ..Self::default()
                }
            }
        }
    }
}

/// The `name` argument of `logs`/`stop`.
fn proc_name(args: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    args.get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn pending_report(s: &Step) -> StepReport {
    StepReport {
        id: s.id.clone(),
        kind: s.action.kind(),
        verb: s.action.verb().to_owned(),
        summary: s.action.summary(),
        status: StepStatus::Pending,
        predicates: Vec::new(),
        duration_ms: 0,
        checkpoint: None,
        output: None,
    }
}

/// The step's expectation with spec defaults filled in: `applied: 1` for
/// edits, `file_exists: true` for writes.
fn effective_expect(step: &Step) -> Option<Expect> {
    let mut e = step.expect.clone()?;
    // A multi-edit applies all its pairs or none, so `applied` counts pairs,
    // whatever number the model wrote out of `edit` habit.
    if let Action::MultiEdit { edits, .. } = &step.action {
        e.applied = Some(edits.len() as u32);
        return Some(e);
    }
    match step.action.kind() {
        StepKind::Edit if e.applied.is_none() => e.applied = Some(1),
        StepKind::Write if e.file_exists.is_none() => e.file_exists = Some(FileExists::Flag(true)),
        _ => {}
    }
    Some(e)
}

fn expected_got(preds: &[PredicateResult]) -> (String, String) {
    if let Some(r) = preds.iter().find(|p| p.name == "run" && !p.passed) {
        return (r.expected.clone(), r.got.clone());
    }
    let expected: Vec<&str> = preds
        .iter()
        .map(|p| p.expected.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    let got: Vec<&str> = preds
        .iter()
        .filter(|p| !p.passed)
        .map(|p| p.got.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    (expected.join(", "), got.join(", "))
}

/// Human form of an expectation, for reports of steps that never produced
/// an observation (errors, timeouts, cancellation).
fn describe_expect(e: &Expect) -> String {
    let mut parts = Vec::new();
    if let Some(x) = e.exit {
        parts.push(format!("exit {x}"));
    }
    if e.exit_nonzero == Some(true) {
        parts.push("exit nonzero".into());
    }
    if let Some(c) = &e.contains {
        parts.extend(c.items().iter().map(|s| format!("contains {s:?}")));
    }
    if let Some(c) = &e.not_contains {
        parts.extend(c.items().iter().map(|s| format!("not_contains {s:?}")));
    }
    if let Some(m) = &e.matches {
        parts.push(format!("matches /{m}/"));
    }
    if let Some(t) = &e.tests {
        if !t.pass.is_empty() {
            parts.push(format!("tests pass [{}]", t.pass.join(", ")));
        }
        if !t.fail.is_empty() {
            parts.push(format!("tests fail [{}]", t.fail.join(", ")));
        }
    }
    if let Some(a) = e.applied {
        parts.push(format!("applied {a}"));
    }
    match &e.file_exists {
        Some(FileExists::Flag(b)) => parts.push(format!("file_exists {b}")),
        Some(FileExists::Path(p)) => parts.push(format!("file_exists {p}")),
        None => {}
    }
    if let Some(m) = e.max_lines_changed {
        parts.push(format!("max_lines_changed {m}"));
    }
    for (k, v) in &e.custom {
        parts.push(format!("{k}: {v}"));
    }
    parts.join(", ")
}

fn observe_header(
    step: &Step,
    shown: &crate::output::Shown,
    log: Option<&str>,
    note: Option<&str>,
) -> String {
    let base = format!(
        "{} {}",
        step.id,
        render::one_line(&step.action.summary(), 120)
    );
    if let Some(n) = note {
        return format!("{base} ({n})");
    }
    if shown.truncated {
        let log = log
            .map(|p| format!("; full output in {p}"))
            .unwrap_or_default();
        return format!(
            "{base} ({} lines, first and last shown{log})",
            shown.total_lines
        );
    }
    base
}

/// Where `find` (or its first line) occurs, to help the model fix an edit.
fn match_hint(content: &str, find: &str, count: usize) -> Option<String> {
    let line_of = |byte: usize| content[..byte].matches('\n').count() + 1;
    if count > 0 {
        let lines: Vec<String> = content
            .match_indices(find)
            .take(10)
            .map(|(b, _)| line_of(b).to_string())
            .collect();
        return Some(format!("matches start at line(s) {}", lines.join(", ")));
    }
    let first = find.lines().map(str::trim).find(|l| !l.is_empty())?;
    let hits: Vec<String> = content
        .lines()
        .enumerate()
        .filter(|(_, l)| l.contains(first))
        .take(5)
        .map(|(i, _)| (i + 1).to_string())
        .collect();
    Some(if hits.is_empty() {
        format!(
            "the first line of `find` ({:?}) does not appear in the file either",
            render::one_line(first, 60)
        )
    } else {
        format!(
            "the first line of `find` appears at line(s) {}",
            hits.join(", ")
        )
    })
}
