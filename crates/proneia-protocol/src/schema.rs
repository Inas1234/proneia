//! JSON schema of a chain, delivered as the `run_chain` tool input (tier A)
//! or as the response format (tier B). Hand-written so it stays small and
//! readable by weak models.

use serde_json::{Value, json};

use crate::extension::ToolSpec;

pub const RUN_CHAIN_TOOL: &str = "run_chain";

pub const RUN_CHAIN_DESCRIPTION: &str = "Run an ordered chain of steps. Every step that changes files needs an `expect` \
with at least one predicate. The harness runs steps in order, checks each expectation in code, and stops at the \
first failed expectation (a surprise), restoring the workspace. You see buffered read/observe output and one status \
line when the chain ends.";

fn expect_schema() -> Value {
    json!({
        "type": "object",
        "description": "Predicates that must all hold for the step to pass.",
        "properties": {
            "exit": {"type": "integer", "description": "shell: exit code equals"},
            "exit_nonzero": {"type": "boolean", "description": "shell: exit code is not 0"},
            "contains": {"description": "output contains (string or list of strings)", "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]},
            "not_contains": {"description": "output lacks (string or list of strings)", "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]},
            "matches": {"type": "string", "description": "output matches this regex"},
            "tests": {"type": "object", "properties": {
                "pass": {"type": "array", "items": {"type": "string"}},
                "fail": {"type": "array", "items": {"type": "string"}}
            }, "description": "named tests passed/failed (pytest, jest, go test, junit xml)"},
            "applied": {"type": "integer", "description": "edit: find text matched exactly this many times (default 1)"},
            "file_exists": {"description": "true/false for the step's path, or a path that must exist", "anyOf": [{"type": "boolean"}, {"type": "string"}]},
            "max_lines_changed": {"type": "integer", "description": "edit/write: diff stays within this many lines"}
        },
        "additionalProperties": true
    })
}

/// Schema for a chain, including any extension tools as extra `do` values.
pub fn chain_schema(custom_tools: &[ToolSpec]) -> Value {
    let mut verbs: Vec<Value> =
        ["read", "shell", "edit", "write", "finish", "logs", "stop"].iter().map(|v| json!(v)).collect();
    verbs.extend(custom_tools.iter().map(|t| json!(t.name)));
    json!({
        "type": "object",
        "properties": {
            "note": {"type": "string", "description": "one line of intent"},
            "atomic": {"type": "boolean", "description": "roll back every step if any expectation fails"},
            "steps": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "description": "short id unique in the chain, e.g. s1"},
                        "do": {"type": "string", "enum": verbs},
                        "path": {"type": "string"},
                        "lines": {"type": "string", "description": "read: line range like 1-80; logs: how many recent lines, e.g. 40"},
                        "cmd": {"type": "string", "description": "shell: command to run"},
                        "observe": {"type": "boolean", "description": "shell: return output to you; expect becomes optional"},
                        "background": {"type": "string", "description": "shell: run as a long-lived background process with this name"},
                        "ready": {"type": "object", "description": "background shell: when it is ready", "properties": {
                            "output": {"type": "string", "description": "regex its output must match"},
                            "port": {"type": "integer", "description": "local TCP port that must accept connections"},
                            "url": {"type": "string", "description": "URL that must answer"},
                            "timeout_secs": {"type": "integer", "description": "how long to wait (default 60)"}
                        }},
                        "name": {"type": "string", "description": "logs/stop: background process name"},
                        "find": {"type": "string", "description": "edit: exact text to replace"},
                        "replace": {"type": "string", "description": "edit: replacement text"},
                        "edits": {"type": "array", "description": "edit: several find/replace pairs for one file, applied in order, all or none (instead of find/replace)", "items": {"type": "object", "properties": {
                            "find": {"type": "string"},
                            "replace": {"type": "string"},
                            "all": {"type": "boolean", "description": "replace every match instead of exactly one"}
                        }, "required": ["find", "replace"]}},
                        "content": {"type": "string", "description": "write: full file content"},
                        "summary": {"type": "string", "description": "finish: what was done"},
                        "expect": expect_schema()
                    },
                    "required": ["id", "do"],
                    "additionalProperties": true
                }
            }
        },
        "required": ["steps"]
    })
}
