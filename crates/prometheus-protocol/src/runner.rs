//! Seams between the agent loop (`prometheus-core`) and the executor
//! (`prometheus-exec`), so each can be built and tested against mocks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use crate::chain::{Chain, Step};
use crate::event::EventSink;
use crate::expect::{Expect, Observation, PredicateResult};
use crate::report::ChainReport;

/// Checks an expectation against an observation. Implemented by
/// `prometheus-expect`, extended with extension predicates by the executor.
#[async_trait]
pub trait ExpectationChecker: Send + Sync {
    async fn check(&self, expect: &Expect, obs: &Observation) -> Vec<PredicateResult>;
}

/// Asks the user (or a policy) whether a chain may run.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, chain_id: &str, chain: &Chain, reason: &str) -> bool;
}

/// Approves everything (autonomous mode, tests).
pub struct AutoApprove;
#[async_trait]
impl Approver for AutoApprove {
    async fn approve(&self, _: &str, _: &Chain, _: &str) -> bool {
        true
    }
}

/// Cooperative cancellation flag (Ctrl-C).
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);
impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst)
    }
    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct RunContext<'a> {
    /// `c1`, `c2`, ...
    pub chain_id: &'a str,
    /// Current adaptive cap on steps per chain.
    pub max_steps: u32,
    pub events: &'a dyn EventSink,
    pub approver: &'a dyn Approver,
    pub cancel: &'a Cancel,
}

/// Validates, classifies, checkpoints and runs one chain to the end or to
/// the first surprise. Never calls a model.
#[async_trait]
pub trait ChainRunner: Send + Sync {
    /// Called once at session start (creates the checkpoint namespace).
    async fn begin_task(&self, task_id: &str) -> anyhow::Result<()>;
    async fn run(&self, chain: Chain, cx: RunContext<'_>) -> ChainReport;
    /// Called once at session end.
    async fn end_task(&self) -> anyhow::Result<()>;

    /// Run a chain whose steps arrive while the model is still writing it.
    /// A runner may start steps before the feed is done. The default waits
    /// for the whole chain and calls `run`.
    async fn run_streamed(&self, feed: &mut dyn StepFeed, cx: RunContext<'_>) -> StreamedRun {
        loop {
            match feed.next().await {
                FeedItem::Step(_) => {}
                FeedItem::Done(Ok(chain)) => return StreamedRun::Chain(self.run(chain, cx).await),
                FeedItem::Done(Err(_)) => return StreamedRun::NoChain { report: None },
            }
        }
    }
}

/// One item of a chain that arrives while the model is still writing it.
// One item per step: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum FeedItem {
    /// The next complete step, already normalized (ids and default
    /// expectations filled in) the way the whole chain will be.
    Step(Step),
    /// The model is done. `Ok` carries the whole chain exactly as `run`
    /// would get it (normalized, cut to the cap); it normally starts with
    /// the steps fed so far, but a runner that started steps early checks
    /// that. `Err` means no chain came: the model call failed or was
    /// cancelled, or its output did not parse. Nothing follows `Done`.
    Done(Result<Chain, String>),
}

/// The source of a streamed chain (see [`ChainRunner::run_streamed`]).
#[async_trait]
pub trait StepFeed: Send {
    async fn next(&mut self) -> FeedItem;
}

/// What [`ChainRunner::run_streamed`] produced.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamedRun {
    /// The feed delivered a whole chain; its report, as `run` returns it.
    Chain(ChainReport),
    /// The feed ended with `Done(Err)`. If steps had already run, they were
    /// rolled back and `report` (a `Rejected` outcome) says so; the runner
    /// then emitted `ChainRejected` and `ChainFinished` for it. With
    /// `report: None` nothing ran and the runner emitted nothing.
    NoChain { report: Option<ChainReport> },
}
