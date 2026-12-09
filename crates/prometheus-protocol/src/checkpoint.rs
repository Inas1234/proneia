//! Checkpoint backends: `snapshot() -> id` and `restore(id)`, swappable.
//! v1 ships a hidden-git-ref backend in `prometheus-checkpoint`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CheckpointId(pub String);

impl std::fmt::Display for CheckpointId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub files_restored: usize,
    pub files_removed: usize,
}

#[async_trait]
pub trait CheckpointBackend: Send + Sync {
    /// Prepare the private namespace for a task (e.g. `refs/prometheus/<task>/`).
    async fn begin_task(&self, task_id: &str) -> anyhow::Result<()>;
    /// Snapshot the workspace, untracked files included. `label` is
    /// `<chain>-<step>`, e.g. `c3-s1`.
    async fn snapshot(&self, label: &str) -> anyhow::Result<CheckpointId>;
    /// Restore the workspace to exactly the snapshot.
    async fn restore(&self, id: &CheckpointId) -> anyhow::Result<RestoreSummary>;
    /// Drop the namespace. The user's branches, index and stash are untouched.
    async fn end_task(&self) -> anyhow::Result<()>;
}
