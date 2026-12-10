//! The chain: an ordered list of steps the model emits in one turn.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::expect::Expect;

/// One turn's worth of work. A chain of length 1 is a classic agent turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chain {
    /// One line of intent, kept in the log.
    #[serde(default)]
    pub note: String,
    /// All-or-nothing: on a surprise every step is rolled back to chain start.
    #[serde(default)]
    pub atomic: bool,
    pub steps: Vec<Step>,
}

impl Chain {
    /// Parse a chain from a JSON value (tool-call input or parsed text).
    pub fn from_value(v: Value) -> Result<Chain, serde_json::Error> {
        serde_json::from_value(v)
    }

    pub fn ends_with_finish(&self) -> bool {
        matches!(self.steps.last().map(|s| &s.action), Some(Action::Finish { .. }))
    }
}

/// One tool action plus the expectation that gates it.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// Short id unique within the chain; surprise reports refer to it.
    pub id: String,
    pub action: Action,
    /// Machine-checked predicates. `None` is only valid on non-mutating steps.
    pub expect: Option<Expect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Read,
    Shell,
    Edit,
    Write,
    Finish,
    /// A step provided by an extension/plugin.
    Custom,
}

impl StepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StepKind::Read => "read",
            StepKind::Shell => "shell",
            StepKind::Edit => "edit",
            StepKind::Write => "write",
            StepKind::Finish => "finish",
            StepKind::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Read { path: String, lines: Option<LineRange> },
    /// `observe: true` means the model needs the output; it is buffered and
    /// returned when the chain ends, and the expectation becomes optional.
    Shell { cmd: String, observe: bool, timeout_secs: Option<u64> },
    Edit { path: String, find: String, replace: String },
    /// Several find/replace pairs applied in order to one file, all or none:
    /// `{"do": "edit", "path": ..., "edits": [{"find", "replace", "all"?}]}`.
    /// A single `edit` with `"all": true` parses to this too.
    MultiEdit { path: String, edits: Vec<EditPair> },
    Write { path: String, content: String },
    Finish { summary: String },
    /// `"do": "<tool>"` for a tool registered by an extension. All other
    /// fields of the step object are passed through as `args`.
    Custom { tool: String, args: Map<String, Value> },
}

impl Action {
    pub fn kind(&self) -> StepKind {
        match self {
            Action::Read { .. } => StepKind::Read,
            Action::Shell { .. } => StepKind::Shell,
            Action::Edit { .. } | Action::MultiEdit { .. } => StepKind::Edit,
            Action::Write { .. } => StepKind::Write,
            Action::Finish { .. } => StepKind::Finish,
            Action::Custom { .. } => StepKind::Custom,
        }
    }

    /// The `do` string as the model wrote it.
    pub fn verb(&self) -> &str {
        match self {
            Action::Custom { tool, .. } => tool,
            other => other.kind().as_str(),
        }
    }

    /// Short human summary, e.g. `edit src/auth.py` or `shell pytest -q`.
    pub fn summary(&self) -> String {
        match self {
            Action::Read { path, lines: Some(r) } => format!("read {path} [{}-{}]", r.start, r.end),
            Action::Read { path, lines: None } => format!("read {path}"),
            Action::Shell { cmd, .. } => format!("shell {cmd}"),
            Action::Edit { path, .. } => format!("edit {path}"),
            Action::MultiEdit { path, edits } if edits.len() > 1 => {
                format!("edit {path} ({} changes)", edits.len())
            }
            Action::MultiEdit { path, .. } => format!("edit {path}"),
            Action::Write { path, .. } => format!("write {path}"),
            Action::Finish { summary } => format!("finish {summary}"),
            Action::Custom { tool, .. } => tool.clone(),
        }
    }

    /// Is this an observe step (its output must reach the model)?
    pub fn is_observe(&self) -> bool {
        matches!(self, Action::Read { .. } | Action::Shell { observe: true, .. })
    }
}

/// One find/replace pair of a multi-edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPair {
    pub find: String,
    pub replace: String,
    /// Replace every match (there must be at least one) instead of exactly one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// 1-based inclusive line range. Accepts `"1-80"`, `[1, 80]` or `{"start":1,"end":80}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

impl<'de> Deserialize<'de> for LineRange {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Str(String),
            Pair([u32; 2]),
            Obj { start: u32, end: u32 },
        }
        let (start, end) = match Raw::deserialize(d)? {
            Raw::Pair([a, b]) => (a, b),
            Raw::Obj { start, end } => (start, end),
            Raw::Str(s) => {
                let (a, b) = s
                    .split_once('-')
                    .ok_or_else(|| D::Error::custom("lines must look like \"1-80\""))?;
                let a = a.trim().parse().map_err(D::Error::custom)?;
                let b = b.trim().parse().map_err(D::Error::custom)?;
                (a, b)
            }
        };
        if start == 0 || end < start {
            return Err(D::Error::custom("lines must be 1-based with start <= end"));
        }
        Ok(LineRange { start, end })
    }
}

// --- Step (de)serialization: flat objects keyed by "do", unknown fields ignored.

impl<'de> Deserialize<'de> for Step {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut obj = Map::<String, Value>::deserialize(d)?;
        let id = match obj.remove("id") {
            Some(Value::String(s)) => s,
            Some(Value::Number(n)) => n.to_string(),
            _ => return Err(D::Error::custom("step is missing a string `id`")),
        };
        let verb = match obj.remove("do") {
            Some(Value::String(s)) => s,
            _ => return Err(D::Error::custom(format!("step {id} is missing `do`"))),
        };
        let expect = match obj.remove("expect") {
            None | Some(Value::Null) => None,
            Some(v) => Some(serde_json::from_value(v).map_err(D::Error::custom)?),
        };
        let take_str = |obj: &mut Map<String, Value>, k: &str| -> Result<String, D::Error> {
            match obj.remove(k) {
                Some(Value::String(s)) => Ok(s),
                Some(_) => Err(D::Error::custom(format!("step {id}: `{k}` must be a string"))),
                None => Err(D::Error::custom(format!("step {id}: `{verb}` needs `{k}`"))),
            }
        };
        let action = match verb.as_str() {
            "read" => {
                let path = take_str(&mut obj, "path")?;
                let lines = match obj.remove("lines") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(serde_json::from_value(v).map_err(D::Error::custom)?),
                };
                Action::Read { path, lines }
            }
            "shell" => Action::Shell {
                cmd: take_str(&mut obj, "cmd")?,
                observe: obj.remove("observe").and_then(|v| v.as_bool()).unwrap_or(false),
                timeout_secs: obj.remove("timeout_secs").and_then(|v| v.as_u64()),
            },
            "edit" => {
                let path = take_str(&mut obj, "path")?;
                let all = obj.remove("all").and_then(|v| v.as_bool()).unwrap_or(false);
                match obj.remove("edits") {
                    None | Some(Value::Null) if !all => Action::Edit {
                        path,
                        find: take_str(&mut obj, "find")?,
                        replace: take_str(&mut obj, "replace")?,
                    },
                    raw => {
                        let mut edits: Vec<EditPair> = match raw {
                            None | Some(Value::Null) => Vec::new(),
                            Some(v) => serde_json::from_value(v).map_err(|e| {
                                D::Error::custom(format!(
                                    "step {id}: `edits` must be a list of {{\"find\", \"replace\"}} objects: {e}"
                                ))
                            })?,
                        };
                        // A top-level find/replace next to `edits` (or with
                        // `all`) is one more pair, applied first.
                        if obj.contains_key("find") || edits.is_empty() {
                            edits.insert(
                                0,
                                EditPair {
                                    find: take_str(&mut obj, "find")?,
                                    replace: take_str(&mut obj, "replace")?,
                                    all,
                                },
                            );
                        }
                        Action::MultiEdit { path, edits }
                    }
                }
            }
            "write" => Action::Write {
                path: take_str(&mut obj, "path")?,
                content: take_str(&mut obj, "content")?,
            },
            "finish" => Action::Finish {
                summary: obj
                    .remove("summary")
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
            },
            _ => Action::Custom { tool: verb, args: obj },
        };
        Ok(Step { id, action, expect })
    }
}

impl Serialize for Step {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = Map::new();
        m.insert("id".into(), Value::String(self.id.clone()));
        m.insert("do".into(), Value::String(self.action.verb().to_owned()));
        match &self.action {
            Action::Read { path, lines } => {
                m.insert("path".into(), path.clone().into());
                if let Some(r) = lines {
                    m.insert("lines".into(), format!("{}-{}", r.start, r.end).into());
                }
            }
            Action::Shell { cmd, observe, timeout_secs } => {
                m.insert("cmd".into(), cmd.clone().into());
                if *observe {
                    m.insert("observe".into(), true.into());
                }
                if let Some(t) = timeout_secs {
                    m.insert("timeout_secs".into(), (*t).into());
                }
            }
            Action::Edit { path, find, replace } => {
                m.insert("path".into(), path.clone().into());
                m.insert("find".into(), find.clone().into());
                m.insert("replace".into(), replace.clone().into());
            }
            Action::MultiEdit { path, edits } => {
                m.insert("path".into(), path.clone().into());
                m.insert(
                    "edits".into(),
                    serde_json::to_value(edits).map_err(serde::ser::Error::custom)?,
                );
            }
            Action::Write { path, content } => {
                m.insert("path".into(), path.clone().into());
                m.insert("content".into(), content.clone().into());
            }
            Action::Finish { summary } => {
                m.insert("summary".into(), summary.clone().into());
            }
            Action::Custom { args, .. } => {
                for (k, v) in args {
                    m.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(e) = &self.expect {
            m.insert("expect".into(), serde_json::to_value(e).map_err(serde::ser::Error::custom)?);
        }
        m.serialize(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC_EXAMPLE: &str = r#"{
      "note": "Fix login: session helper returns None for expired tokens",
      "atomic": false,
      "steps": [
        {"id": "s1", "do": "edit", "path": "src/auth.py",
         "find": "return session", "replace": "return session or refresh(token)",
         "expect": {"applied": 1}},
        {"id": "s2", "do": "shell", "cmd": "pytest tests/test_login.py -q",
         "expect": {"exit": 0, "contains": "passed"}},
        {"id": "s3", "do": "shell", "cmd": "pytest -q",
         "expect": {"exit": 0, "not_contains": "FAILED"}},
        {"id": "s4", "do": "finish", "summary": "Expired tokens now refresh before login"}
      ]
    }"#;

    #[test]
    fn parses_spec_example_and_round_trips() {
        let c: Chain = serde_json::from_str(SPEC_EXAMPLE).unwrap();
        assert_eq!(c.steps.len(), 4);
        assert_eq!(c.steps[0].action.kind(), StepKind::Edit);
        assert_eq!(c.steps[0].expect.as_ref().unwrap().applied, Some(1));
        assert!(c.ends_with_finish());
        let again: Chain = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(c, again);
    }

    #[test]
    fn unknown_verb_becomes_custom_and_unknown_fields_are_ignored() {
        let c: Chain = serde_json::from_str(
            r#"{"steps":[{"id":"a","do":"http_get","url":"x","expect":{"contains":"ok"}},
                         {"id":"b","do":"read","path":"f","lines":"3-9","mystery":1}]}"#,
        )
        .unwrap();
        match &c.steps[0].action {
            Action::Custom { tool, args } => {
                assert_eq!(tool, "http_get");
                assert_eq!(args["url"], "x");
            }
            _ => panic!(),
        }
        assert_eq!(c.steps[1].action, Action::Read { path: "f".into(), lines: Some(LineRange { start: 3, end: 9 }) });
    }

    #[test]
    fn multi_edit_parses_and_round_trips() {
        let c: Chain = serde_json::from_str(
            r#"{"steps":[
              {"id":"s1","do":"edit","path":"a.html","edits":[
                {"find":"x","replace":"y"},{"find":"old","replace":"new","all":true}],
               "expect":{"applied":2}},
              {"id":"s2","do":"edit","path":"b","find":"p","replace":"q","all":true},
              {"id":"s3","do":"edit","path":"c","find":"k","replace":"v"}]}"#,
        )
        .unwrap();
        let pair = |f: &str, r: &str, all| EditPair {
            find: f.into(),
            replace: r.into(),
            all,
        };
        assert_eq!(
            c.steps[0].action,
            Action::MultiEdit {
                path: "a.html".into(),
                edits: vec![pair("x", "y", false), pair("old", "new", true)]
            }
        );
        assert_eq!(c.steps[0].action.kind(), StepKind::Edit);
        assert_eq!(c.steps[0].action.verb(), "edit");
        assert_eq!(c.steps[0].action.summary(), "edit a.html (2 changes)");
        // `all` on the single form becomes a one-pair multi-edit.
        assert_eq!(
            c.steps[1].action,
            Action::MultiEdit {
                path: "b".into(),
                edits: vec![pair("p", "q", true)]
            }
        );
        assert_eq!(c.steps[1].action.summary(), "edit b");
        // The plain single form is unchanged.
        assert!(matches!(c.steps[2].action, Action::Edit { .. }));
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v["steps"][0]["edits"][0],
            serde_json::json!({"find": "x", "replace": "y"})
        );
        let again: Chain = serde_json::from_value(v).unwrap();
        assert_eq!(c, again);
    }

    #[test]
    fn multi_edit_rejects_bad_pairs() {
        let bad = |s: &str| serde_json::from_str::<Chain>(s).unwrap_err().to_string();
        assert!(
            bad(r#"{"steps":[{"id":"s1","do":"edit","path":"a","edits":[{"find":"x"}]}]}"#)
                .contains("`edits` must be a list")
        );
        assert!(
            bad(r#"{"steps":[{"id":"s1","do":"edit","path":"a","edits":[]}]}"#)
                .contains("needs `find`")
        );
    }
}
