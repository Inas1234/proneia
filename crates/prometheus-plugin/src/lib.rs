//! Out-of-process plugins for Prometheus.
//!
//! A plugin is any executable that speaks newline-delimited JSON-RPC 2.0 on
//! stdin/stdout (see `docs/plugins.md`). [`PluginHost`] starts the plugins
//! listed in `Config.plugins`, handshakes with each, and wraps each one as an
//! `Arc<dyn Extension>` ([`PluginExtension`]) so the rest of the agent treats
//! plugins and in-process Rust extensions the same way.
//!
//! Plugins fail soft. One that crashes, hangs past its timeout, or answers
//! nonsense is disabled, and a warning goes out on the notice stream
//! ([`PluginHost::take_notices`] / [`PluginHost::forward_notices`]); the
//! agent keeps running.
//!
//! ```no_run
//! # async fn demo(config: prometheus_protocol::Config, ws: &std::path::Path, sink: std::sync::Arc<dyn prometheus_protocol::EventSink>) {
//! use prometheus_plugin::PluginHost;
//! let host = PluginHost::from_config(&config, ws).await;
//! host.forward_notices(sink);
//! let extensions = host.extensions(); // hand these to the executor / agent
//! # drop(extensions);
//! host.shutdown().await;
//! # }
//! ```

mod connection;
mod error;
mod host;
mod plugin;
pub mod wire;

pub use connection::PluginNotice;
pub use error::PluginError;
pub use host::{
    BUILTIN_PREDICATES, BUILTIN_TOOLS, HostOptions, PluginHost, Timeouts, find_name_clashes,
    valid_name,
};
pub use plugin::{PluginExtension, PluginInfo};
pub use wire::PROTOCOL_VERSION;
