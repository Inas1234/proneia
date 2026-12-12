//! `.mcp.json` files: the project's `<ws>/.mcp.json` (the format Claude Code
//! and other MCP clients read) and the user's `~/.proneia/mcp.json`, both
//! `{"mcpServers": {"<name>": {...}}}`. A project server replaces a user
//! server of the same name. Keys Proneia does not know are kept on rewrite.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// `<ws>/.mcp.json`
    Project,
    /// `~/.proneia/mcp.json`
    User,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::User => "user",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpFile {
    #[serde(rename = "mcpServers", default)]
    pub servers: BTreeMap<String, ServerConfig>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One server. `command` (+ `args`, `env`) starts a stdio server; `url`
/// (+ `headers`) reaches a streamable HTTP server. Strings may use
/// `${VAR}` and `${VAR:-default}` for environment variables.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    /// `stdio` or `http`; inferred when left out.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Proneia only: keep the server configured but do not start it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    /// Proneia only: tools to treat as read-only even when the server does
    /// not say so (`"*"` for all of them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only: Vec<String>,
    /// Proneia only: seconds a tool call may take (default 300).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport<'a> {
    Stdio { command: &'a str },
    Http { url: &'a str },
}

impl ServerConfig {
    pub fn transport(&self) -> Result<Transport<'_>> {
        let inferred = if self.url.is_some() && self.command.is_none() {
            "http"
        } else {
            "stdio"
        };
        match self.kind.as_deref().unwrap_or(inferred) {
            "stdio" => {
                let command = self.command.as_deref().filter(|c| !c.trim().is_empty());
                Ok(Transport::Stdio {
                    command: command.context("a stdio server needs a `command`")?,
                })
            }
            "http" | "streamable-http" | "streamableHttp" => {
                let url = self.url.as_deref().filter(|u| !u.trim().is_empty());
                Ok(Transport::Http {
                    url: url.context("an http server needs a `url`")?,
                })
            }
            "sse" => bail!(
                "the old SSE transport is not supported; use the server's streamable HTTP endpoint (often the same host, ending in /mcp) with \"type\": \"http\""
            ),
            other => bail!("unknown transport type `{other}` (use stdio or http)"),
        }
    }

    /// `npx -y pkg` or the URL, for listings.
    pub fn summary(&self) -> String {
        match self.transport() {
            Ok(Transport::Http { url }) => url.to_string(),
            _ => {
                let mut s = self.command.clone().unwrap_or_default();
                for a in &self.args {
                    s.push(' ');
                    s.push_str(a);
                }
                s
            }
        }
    }

    /// A copy with `${VAR}` references filled in from the environment.
    pub fn expanded(&self) -> ServerConfig {
        let env = |k: &str| std::env::var(k).ok();
        let x = |s: &String| expand(s, &env);
        ServerConfig {
            command: self.command.as_ref().map(x),
            args: self.args.iter().map(x).collect(),
            env: self.env.iter().map(|(k, v)| (k.clone(), x(v))).collect(),
            url: self.url.as_ref().map(x),
            headers: self
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), x(v)))
                .collect(),
            ..self.clone()
        }
    }
}

/// Replace `${VAR}` and `${VAR:-default}`. A missing variable with no
/// default becomes empty; an unclosed `${` is kept as written.
pub fn expand(s: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after[..end];
        let (var, default) = match inner.split_once(":-") {
            Some((v, d)) => (v, Some(d)),
            None => (inner, None),
        };
        out.push_str(
            &env(var)
                .or_else(|| default.map(str::to_string))
                .unwrap_or_default(),
        );
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Letters, digits, `-` and `_`, at most 48 characters.
pub fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn project_file(workspace: &Path) -> PathBuf {
    workspace.join(".mcp.json")
}

pub fn user_file(home: &Path) -> PathBuf {
    home.join("mcp.json")
}

/// A missing or empty file is an empty config.
pub fn read_file(path: &Path) -> Result<McpFile> {
    if !path.exists() {
        return Ok(McpFile::default());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(McpFile::default());
    }
    serde_json::from_str(&text)
        .with_context(|| format!("{} is not a valid MCP config", path.display()))
}

pub fn write_file(path: &Path, file: &McpFile) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut text = serde_json::to_string_pretty(file)?;
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerEntry {
    pub name: String,
    pub scope: Scope,
    pub config: ServerConfig,
}

/// Every configured server, user ones first. Returns warnings for files
/// that could not be read.
pub fn load(home: Option<&Path>, workspace: &Path) -> (Vec<ServerEntry>, Vec<String>) {
    let mut out: Vec<ServerEntry> = Vec::new();
    let mut warnings = Vec::new();
    let mut layers = Vec::new();
    if let Some(h) = home {
        layers.push((Scope::User, user_file(h)));
    }
    layers.push((Scope::Project, project_file(workspace)));
    for (scope, path) in layers {
        match read_file(&path) {
            Ok(file) => {
                for (name, config) in file.servers {
                    out.retain(|e| e.name != name);
                    out.push(ServerEntry {
                        name,
                        scope,
                        config,
                    });
                }
            }
            Err(e) => warnings.push(format!("{e:#}")),
        }
    }
    (out, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expands_env_references() {
        let env = |k: &str| (k == "TOKEN").then(|| "abc".to_string());
        assert_eq!(expand("Bearer ${TOKEN}", &env), "Bearer abc");
        assert_eq!(expand("${MISSING:-dflt}/x", &env), "dflt/x");
        assert_eq!(expand("${MISSING}", &env), "");
        assert_eq!(expand("a ${unclosed", &env), "a ${unclosed");
    }

    #[test]
    fn transports() {
        let stdio: ServerConfig =
            serde_json::from_value(json!({"command": "npx", "args": ["-y", "x"]})).unwrap();
        assert!(matches!(
            stdio.transport(),
            Ok(Transport::Stdio { command: "npx" })
        ));
        assert_eq!(stdio.summary(), "npx -y x");
        let http: ServerConfig = serde_json::from_value(json!({"url": "https://h/mcp"})).unwrap();
        assert!(matches!(
            http.transport(),
            Ok(Transport::Http {
                url: "https://h/mcp"
            })
        ));
        let sse: ServerConfig =
            serde_json::from_value(json!({"type": "sse", "url": "https://h/sse"})).unwrap();
        assert!(sse.transport().is_err());
    }

    #[test]
    fn files_keep_unknown_keys_and_project_wins() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            user_file(home.path()),
            r#"{"mcpServers": {"a": {"command": "user-a"}, "b": {"command": "user-b"}}}"#,
        )
        .unwrap();
        std::fs::write(
            project_file(ws.path()),
            r#"{"mcpServers": {"a": {"command": "proj-a", "cwd": "x"}}, "keep": 1}"#,
        )
        .unwrap();
        let (entries, warnings) = load(Some(home.path()), ws.path());
        assert!(warnings.is_empty(), "{warnings:?}");
        let got: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.name.as_str(),
                    e.scope,
                    e.config.command.as_deref().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("b", Scope::User, "user-b"),
                ("a", Scope::Project, "proj-a")
            ]
        );
        let file = read_file(&project_file(ws.path())).unwrap();
        write_file(&project_file(ws.path()), &file).unwrap();
        let text = std::fs::read_to_string(project_file(ws.path())).unwrap();
        assert!(
            text.contains("\"keep\": 1") && text.contains("\"cwd\": \"x\""),
            "{text}"
        );
    }
}
