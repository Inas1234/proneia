//! Model calls made outside the agent's own turns, such as the parallel
//! generation calls a `generate` step makes. Whoever makes such a call
//! records it here; the agent folds the records into its session stats after
//! each chain, so "model calls", tokens and cost stay honest.

use std::sync::Mutex;

use prometheus_protocol::Usage;

/// One side call.
#[derive(Debug, Clone, PartialEq)]
pub struct SideCall {
    pub usage: Usage,
    pub latency_ms: u64,
    /// What it was for, e.g. `generate index.html (logic)`.
    pub label: String,
}

/// Shared between the agent and anything that calls a model on its behalf.
#[derive(Debug, Default)]
pub struct UsageMeter {
    calls: Mutex<Vec<SideCall>>,
}

impl UsageMeter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, usage: Usage, latency_ms: u64, label: impl Into<String>) {
        let call = SideCall {
            usage,
            latency_ms,
            label: label.into(),
        };
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(call);
    }

    /// Everything recorded since the last drain, oldest first.
    pub fn drain(&self) -> Vec<SideCall> {
        std::mem::take(&mut *self.calls.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
