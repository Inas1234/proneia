//! Side-effect classes decide what may run inside a multi-step chain.

use serde::{Deserialize, Serialize};

use crate::chain::Step;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SideEffect {
    /// `read`, `ls`, `grep`, `git diff`, most test runs. Runs freely.
    ReadOnly,
    /// `edit`, `write`, workspace file moves/deletes. Checkpointed first.
    Reversible,
    /// Package installs, local migrations, edits in ignored paths. Sandbox only.
    Compensable,
    /// `git push`, deploys, network writes. Never inside a multi-step chain.
    Irreversible,
}

impl SideEffect {
    pub fn is_mutating(self) -> bool {
        self != SideEffect::ReadOnly
    }
}

pub trait Classifier: Send + Sync {
    fn classify(&self, step: &Step) -> SideEffect;
}
