//! Checkpoint backends. Owner: exec session.
//!
//! - [`GitCheckpoints`]: the v1 backend. Snapshots the working tree into
//!   hidden refs (`refs/proneia/<task-id>/<label>`) through a private
//!   temporary index, so the user's index, branches, HEAD and stash are never
//!   touched. Non-git workspaces get a shadow repository in a temp directory.
//! - [`NoopCheckpoints`]: does nothing; for tests and dry runs.
//!
//! Both implement [`proneia_protocol::CheckpointBackend`].

mod git;
mod noop;

pub use git::{DEFAULT_EXCLUDES, GitCheckpoints};
pub use noop::NoopCheckpoints;
