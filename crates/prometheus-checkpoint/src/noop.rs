use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use prometheus_protocol::{CheckpointBackend, CheckpointId, RestoreSummary};

/// A backend that records nothing and restores nothing. Snapshot ids are
/// `noop-<n>-<label>`; `restore` always reports zero files changed.
#[derive(Debug, Default)]
pub struct NoopCheckpoints {
    counter: AtomicU64,
}

impl NoopCheckpoints {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CheckpointBackend for NoopCheckpoints {
    async fn begin_task(&self, _task_id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn snapshot(&self, label: &str) -> anyhow::Result<CheckpointId> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(CheckpointId(format!("noop-{n}-{label}")))
    }

    async fn restore(&self, _id: &CheckpointId) -> anyhow::Result<RestoreSummary> {
        Ok(RestoreSummary::default())
    }

    async fn end_task(&self) -> anyhow::Result<()> {
        Ok(())
    }
}
