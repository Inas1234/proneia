use thiserror::Error;

/// Why a call into a plugin failed.
#[derive(Debug, Clone, Error)]
pub enum PluginError {
    /// The plugin is disabled (it crashed, hung, failed its handshake or
    /// was shut down). Calls fail fast until the host is restarted.
    #[error("plugin {plugin} is disabled: {reason}")]
    Disabled { plugin: String, reason: String },
    /// The plugin did not answer in time; it has been disabled.
    #[error("plugin {plugin} did not answer `{method}` within {secs:.1}s; it has been disabled")]
    Timeout {
        plugin: String,
        method: String,
        secs: f64,
    },
    /// The plugin process went away while the request was in flight.
    #[error("plugin {plugin} crashed during `{method}`: {reason}")]
    Crashed {
        plugin: String,
        method: String,
        reason: String,
    },
    /// The plugin answered with a JSON-RPC error.
    #[error("plugin {plugin} failed `{method}`: {message} (code {code})")]
    Remote {
        plugin: String,
        method: String,
        code: i64,
        message: String,
    },
    /// The plugin answered with something the host could not use.
    #[error("plugin {plugin} sent a bad answer to `{method}`: {detail}")]
    Protocol {
        plugin: String,
        method: String,
        detail: String,
    },
    /// The plugin could not be started.
    #[error("plugin {plugin} could not start: {reason}")]
    Spawn { plugin: String, reason: String },
}

impl PluginError {
    /// True when the plugin answered "method not found" (-32601).
    pub fn is_method_not_found(&self) -> bool {
        matches!(self, PluginError::Remote { code, .. } if *code == crate::wire::METHOD_NOT_FOUND)
    }
}
