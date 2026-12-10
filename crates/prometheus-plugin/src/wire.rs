//! Wire shapes of the plugin protocol: JSON-RPC 2.0 envelopes and the
//! params/results of each method. Plugin answers are parsed leniently (a
//! bare string for a tool output, a bare bool for a predicate, ...) so small
//! plugins in any language stay small.

use std::path::Path;

use prometheus_protocol::chain::StepKind;
use prometheus_protocol::event::NoticeLevel;
use prometheus_protocol::expect::{Observation, PredicateResult};
use prometheus_protocol::extension::{HookDecision, PredicateSpec, ToolOutput, ToolSpec};
use prometheus_protocol::side_effect::SideEffect;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Version of the plugin protocol this host speaks. Sent in `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// JSON-RPC error code: the method does not exist.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// One line on the wire, classified.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

/// Classify one JSON line from a plugin.
pub fn parse_incoming(line: &str) -> Result<Incoming, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    let Value::Object(mut obj) = v else {
        return Err("not a JSON object".into());
    };
    let id = obj.remove("id");
    if let Some(Value::String(method)) = obj.remove("method") {
        let params = obj.remove("params").unwrap_or(Value::Null);
        return Ok(match id {
            None | Some(Value::Null) => Incoming::Notification { method, params },
            Some(id) => Incoming::Request { id, method, params },
        });
    }
    let id = match id {
        Some(Value::Number(n)) => n.as_u64().ok_or("response id is not a u64")?,
        Some(Value::String(s)) => s.parse().map_err(|_| "response id is not numeric")?,
        _ => return Err("response without an id".into()),
    };
    if let Some(err) = obj.remove("error").filter(|e| !e.is_null()) {
        let err: RpcError =
            serde_json::from_value(err).map_err(|e| format!("bad error object: {e}"))?;
        return Ok(Incoming::Response {
            id,
            result: Err(err),
        });
    }
    Ok(Incoming::Response {
        id,
        result: Ok(obj.remove("result").unwrap_or(Value::Null)),
    })
}

pub fn request_line(id: u64, method: &str, params: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

pub fn notification_line(method: &str, params: &Value) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

pub fn error_response_line(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

pub fn result_response_line(id: &Value, result: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

// --- initialize -------------------------------------------------------------

/// `initialize` params.
#[derive(Debug, Clone, Serialize)]
pub struct InitializeParams<'a> {
    pub protocol: u32,
    pub workspace: &'a Path,
    /// Per-plugin settings (from `HostOptions::settings`); `{}` if none.
    pub config: &'a Value,
    pub host: HostInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostInfo {
    pub name: &'static str,
    pub version: &'static str,
}

/// A command as declared in the handshake: a bare name or `{name, description}`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum CommandDecl {
    Name(String),
    Full {
        name: String,
        #[serde(default)]
        description: String,
    },
}

impl CommandDecl {
    pub fn name(&self) -> &str {
        match self {
            CommandDecl::Name(n) | CommandDecl::Full { name: n, .. } => n,
        }
    }
    pub fn description(&self) -> &str {
        match self {
            CommandDecl::Name(_) => "",
            CommandDecl::Full { description, .. } => description,
        }
    }
}

/// A tool as declared in the handshake. `side_effect` is accepted as
/// `readonly`, `read_only` or `read-only`; it defaults to `compensable`.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolDecl {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, alias = "args")]
    pub args_schema: Value,
    #[serde(default)]
    pub side_effect: Option<String>,
    #[serde(default)]
    pub observe: bool,
}

impl ToolDecl {
    pub fn into_spec(self) -> Result<ToolSpec, String> {
        let side_effect = match self.side_effect.as_deref() {
            None => SideEffect::Compensable,
            Some(s) => parse_side_effect(s)
                .ok_or_else(|| format!("tool {}: unknown side_effect `{s}`", self.name))?,
        };
        Ok(ToolSpec {
            name: self.name,
            description: self.description,
            args_schema: self.args_schema,
            side_effect,
            observe: self.observe,
        })
    }
}

pub fn parse_side_effect(s: &str) -> Option<SideEffect> {
    match s.to_ascii_lowercase().replace(['_', '-'], "").as_str() {
        "readonly" => Some(SideEffect::ReadOnly),
        "reversible" => Some(SideEffect::Reversible),
        "compensable" => Some(SideEffect::Compensable),
        "irreversible" => Some(SideEffect::Irreversible),
        _ => None,
    }
}

/// `initialize` result.
#[derive(Debug, Clone, Deserialize)]
pub struct InitializeResult {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    /// Protocol version the plugin speaks; absent means 1.
    #[serde(default)]
    pub protocol: Option<u32>,
    #[serde(default)]
    pub tools: Vec<ToolDecl>,
    #[serde(default)]
    pub predicates: Vec<PredicateSpec>,
    #[serde(default)]
    pub commands: Vec<CommandDecl>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Event names to receive (`["*"]` for all). Absent or empty: none.
    #[serde(default)]
    pub events: Vec<String>,
    /// Hooks the plugin implements, e.g. `["before_chain"]`. Absent means
    /// "unknown": the host calls `before_chain` and stops after a
    /// method-not-found error.
    #[serde(default)]
    pub hooks: Option<Vec<String>>,
    /// If true, a failed or timed-out `before_chain` blocks the chain
    /// instead of letting it continue (use for guards).
    #[serde(default)]
    pub fail_closed: bool,
}

// --- other methods ----------------------------------------------------------

/// `Observation` as sent in `check_predicate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireObservation {
    pub kind: StepKind,
    pub output: String,
    pub exit_code: Option<i32>,
    pub applied: Option<u32>,
    pub lines_changed: Option<u32>,
    pub workspace: String,
    pub path: Option<String>,
    pub junit_reports: Vec<String>,
}

impl From<&Observation> for WireObservation {
    fn from(o: &Observation) -> Self {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        WireObservation {
            kind: o.kind,
            output: o.output.clone(),
            exit_code: o.exit_code,
            applied: o.applied,
            lines_changed: o.lines_changed,
            workspace: s(&o.workspace),
            path: o.path.as_deref().map(s),
            junit_reports: o.junit_reports.iter().map(|p| s(p)).collect(),
        }
    }
}

/// `run_tool` result: `{output, exit_code?, images?}` or a bare string.
pub fn parse_tool_output(v: Value) -> Result<ToolOutput, String> {
    match v {
        Value::String(output) => Ok(ToolOutput::text(output)),
        Value::Null => Ok(ToolOutput::text(String::new())),
        Value::Object(mut m) => {
            let output = match m.remove("output") {
                Some(Value::String(s)) => s,
                None | Some(Value::Null) => String::new(),
                Some(other) => other.to_string(),
            };
            let exit_code = m
                .remove("exit_code")
                .or_else(|| m.remove("exitCode"))
                .and_then(|v| v.as_i64())
                .map(|c| c as i32);
            let images = match m.remove("images") {
                None | Some(Value::Null) => Vec::new(),
                Some(v) => serde_json::from_value(v)
                    .map_err(|e| format!("run_tool `images` must be [{{media_type, data, ...}}]: {e}"))?,
            };
            Ok(ToolOutput {
                output,
                exit_code,
                images,
            })
        }
        other => Err(format!(
            "run_tool must return {{output, exit_code?}}, got {other}"
        )),
    }
}

/// `check_predicate` result: a full `PredicateResult`, a partial
/// `{passed, expected?, got?}`, or a bare bool.
pub fn parse_predicate_result(
    name: &str,
    arg: &Value,
    v: Value,
) -> Result<PredicateResult, String> {
    let default_expected = || match arg {
        Value::Bool(true) => name.to_string(),
        Value::String(s) => format!("{name} {s:?}"),
        other => format!("{name} {other}"),
    };
    match v {
        Value::Bool(passed) => Ok(PredicateResult {
            name: name.into(),
            expected: default_expected(),
            got: String::new(),
            passed,
        }),
        Value::Object(mut m) => {
            let passed = m
                .remove("passed")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| "predicate result needs a boolean `passed`".to_string())?;
            let text = |v: Option<Value>| match v {
                Some(Value::String(s)) => Some(s),
                Some(Value::Null) | None => None,
                Some(other) => Some(other.to_string()),
            };
            Ok(PredicateResult {
                name: text(m.remove("name")).unwrap_or_else(|| name.into()),
                expected: text(m.remove("expected")).unwrap_or_else(default_expected),
                got: text(m.remove("got")).unwrap_or_default(),
                passed,
            })
        }
        other => Err(format!(
            "check_predicate must return {{passed, expected?, got?}} or a bool, got {other}"
        )),
    }
}

/// `before_chain` result: a `HookDecision`; `null` means continue.
pub fn parse_hook_decision(v: Value) -> Result<HookDecision, String> {
    if v.is_null() {
        return Ok(HookDecision::Continue);
    }
    serde_json::from_value(v).map_err(|e| format!("bad before_chain decision: {e}"))
}

/// `run_command` result: `{output}` or a bare string.
pub fn parse_command_output(v: Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s),
        Value::Null => Ok(String::new()),
        Value::Object(mut m) => match m.remove("output") {
            Some(Value::String(s)) => Ok(s),
            None | Some(Value::Null) => Ok(String::new()),
            Some(other) => Ok(other.to_string()),
        },
        other => Err(format!("run_command must return {{output}}, got {other}")),
    }
}

/// `log` / `notice` params from a plugin.
#[derive(Debug, Clone, Deserialize)]
pub struct LogParams {
    #[serde(default)]
    pub level: Option<String>,
    #[serde(default)]
    pub message: String,
}

pub fn notice_level(level: Option<&str>) -> NoticeLevel {
    match level.map(str::to_ascii_lowercase).as_deref() {
        Some("warn" | "warning" | "error") => NoticeLevel::Warn,
        _ => NoticeLevel::Info,
    }
}

pub fn tool_params(tool: &str, args: &Map<String, Value>, workspace: &Path) -> Value {
    json!({"tool": tool, "args": args, "workspace": workspace})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_lines() {
        assert_eq!(
            parse_incoming(r#"{"jsonrpc":"2.0","id":3,"result":{"x":1}}"#).unwrap(),
            Incoming::Response {
                id: 3,
                result: Ok(json!({"x":1}))
            }
        );
        match parse_incoming(r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32601,"message":"nope"}}"#)
            .unwrap()
        {
            Incoming::Response {
                id: 4,
                result: Err(e),
            } => assert_eq!(e.code, METHOD_NOT_FOUND),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","method":"log","params":{"message":"hi"}}"#)
                .unwrap(),
            Incoming::Notification { .. }
        ));
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","id":"a","method":"ping"}"#).unwrap(),
            Incoming::Request { .. }
        ));
        assert!(parse_incoming("hello").is_err());
        assert!(parse_incoming(r#"{"result":1}"#).is_err());
    }

    #[test]
    fn lenient_results() {
        assert_eq!(parse_tool_output(json!("x")).unwrap().output, "x");
        assert_eq!(
            parse_tool_output(json!({"output":"y","exitCode":2}))
                .unwrap()
                .exit_code,
            Some(2)
        );
        let r = parse_predicate_result("json_valid", &json!(true), json!(false)).unwrap();
        assert!(!r.passed);
        assert_eq!(r.expected, "json_valid");
        let r = parse_predicate_result("p", &json!(3), json!({"passed":true,"got":"ok"})).unwrap();
        assert_eq!(
            (
                r.name.as_str(),
                r.expected.as_str(),
                r.got.as_str(),
                r.passed
            ),
            ("p", "p 3", "ok", true)
        );
        assert!(parse_predicate_result("p", &json!(1), json!({})).is_err());
        assert_eq!(
            parse_hook_decision(Value::Null).unwrap(),
            HookDecision::Continue
        );
        assert_eq!(
            parse_hook_decision(json!({"decision":"block","reason":"no"})).unwrap(),
            HookDecision::Block {
                reason: "no".into()
            }
        );
        assert_eq!(
            parse_command_output(json!({"output":"done"})).unwrap(),
            "done"
        );
    }

    #[test]
    fn tool_decl_side_effects() {
        let d: ToolDecl =
            serde_json::from_value(json!({"name":"lint","side_effect":"read_only","observe":true}))
                .unwrap();
        assert_eq!(d.into_spec().unwrap().side_effect, SideEffect::ReadOnly);
        let d: ToolDecl = serde_json::from_value(json!({"name":"x"})).unwrap();
        assert_eq!(d.into_spec().unwrap().side_effect, SideEffect::Compensable);
        let d: ToolDecl =
            serde_json::from_value(json!({"name":"x","side_effect":"weird"})).unwrap();
        assert!(d.into_spec().is_err());
    }

    #[test]
    fn command_decls() {
        let v: Vec<CommandDecl> =
            serde_json::from_value(json!(["a", {"name":"b","description":"B"}])).unwrap();
        assert_eq!(v[0].name(), "a");
        assert_eq!(v[1].description(), "B");
    }
}
