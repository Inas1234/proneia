//! Session persistence: `<ws>/.prometheus/sessions/<id>.jsonl`.
//!
//! Every line is one JSON object of one of three shapes:
//! - `{"header": SessionHeader}`: first line; holds the rendered system prompt
//!   so a resumed session sends the exact same cached prefix;
//! - `{"event": "...", ...}`: an [`Event`], exactly as emitted;
//! - `{"log": Message}`: a message appended to the model-facing log.
//!
//! Event-only readers (replay, demo) can skip lines without an `"event"` key;
//! [`read_events`] does that.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use prometheus_protocol::{Event, Message};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub session_id: String,
    pub model: String,
    pub workspace: String,
    pub created_unix: u64,
    /// The rendered system prompt, reused verbatim on resume.
    pub system: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionRecord {
    Header(SessionHeader),
    Event(Event),
    Log(Message),
}

pub fn sessions_dir(workspace: &Path) -> PathBuf {
    workspace.join(".prometheus").join("sessions")
}

pub fn session_path(workspace: &Path, session_id: &str) -> PathBuf {
    sessions_dir(workspace).join(format!("{session_id}.jsonl"))
}

/// Session ids in the workspace, most recently modified first.
pub fn list_sessions(workspace: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(sessions_dir(workspace)) else {
        return Vec::new();
    };
    let mut v: Vec<(std::time::SystemTime, String)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".jsonl")?.to_string();
            let t = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((t, id))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    v.into_iter().map(|(_, id)| id).collect()
}

/// Append-only JSONL writer. Deltas are buffered; everything else is flushed
/// right away so a crash loses at most some streamed text.
pub struct SessionLog {
    path: PathBuf,
    out: Mutex<Option<BufWriter<File>>>,
}

impl SessionLog {
    /// Open (creating if needed) for appending.
    pub fn open(path: PathBuf) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let f = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            out: Mutex::new(Some(BufWriter::new(f))),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn header(&self, h: &SessionHeader) {
        self.line(&serde_json::json!({ "header": h }), true);
    }

    pub fn event(&self, e: &Event) {
        let flush = !matches!(
            e,
            Event::ModelTextDelta { .. }
                | Event::ModelThinkingDelta { .. }
                | Event::StepOutputDelta { .. }
        );
        match serde_json::to_value(e) {
            Ok(v) => self.line(&v, flush),
            Err(err) => tracing::warn!("session log: cannot serialize event: {err}"),
        }
    }

    pub fn message(&self, m: &Message) {
        self.line(&serde_json::json!({ "log": m }), true);
    }

    pub fn flush(&self) {
        if let Ok(mut g) = self.out.lock()
            && let Some(w) = g.as_mut()
        {
            let _ = w.flush();
        }
    }

    fn line(&self, v: &Value, flush: bool) {
        let Ok(mut g) = self.out.lock() else { return };
        let Some(w) = g.as_mut() else { return };
        let res = serde_json::to_writer(&mut *w, v)
            .map_err(io::Error::from)
            .and_then(|_| w.write_all(b"\n"));
        let res = if flush {
            res.and_then(|_| w.flush())
        } else {
            res
        };
        if let Err(e) = res {
            // Logging must never take the agent down; stop writing instead.
            tracing::warn!("session log {} disabled: {e}", self.path.display());
            *g = None;
        }
    }
}

impl Drop for SessionLog {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Parse one line. Unknown or malformed lines yield `None`.
pub fn parse_record(line: &str) -> Option<SessionRecord> {
    let v: Value = serde_json::from_str(line).ok()?;
    let obj = v.as_object()?;
    if obj.contains_key("event") {
        return serde_json::from_value(v).ok().map(SessionRecord::Event);
    }
    if let Some(h) = obj.get("header") {
        return serde_json::from_value(h.clone())
            .ok()
            .map(SessionRecord::Header);
    }
    if let Some(m) = obj.get("log") {
        return serde_json::from_value(m.clone())
            .ok()
            .map(SessionRecord::Log);
    }
    None
}

pub fn read_records(path: &Path) -> Result<Vec<SessionRecord>> {
    let f = File::open(path).with_context(|| format!("opening session {}", path.display()))?;
    let mut out = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line.with_context(|| format!("reading {}", path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        // A torn last line from a crash is skipped, not fatal.
        if let Some(r) = parse_record(&line) {
            out.push(r);
        }
    }
    Ok(out)
}

/// Only the events of a session, in order (for replay).
pub fn read_events(path: &Path) -> Result<Vec<Event>> {
    Ok(read_records(path)?
        .into_iter()
        .filter_map(|r| match r {
            SessionRecord::Event(e) => Some(e),
            _ => None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_all_record_kinds() {
        let ws = tempfile::tempdir().unwrap();
        let p = session_path(ws.path(), "abc");
        {
            let log = SessionLog::open(p.clone()).unwrap();
            log.header(&SessionHeader {
                session_id: "abc".into(),
                model: "m".into(),
                workspace: "/ws".into(),
                created_unix: 1,
                system: "sys\nprompt".into(),
            });
            log.event(&Event::UserMessage { text: "hi".into() });
            log.event(&Event::ModelTextDelta { text: "x".into() });
            log.message(&Message::user("hi"));
        }
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{\"torn\":")
            .unwrap();
        let recs = read_records(&p).unwrap();
        assert_eq!(recs.len(), 4);
        assert!(matches!(&recs[0], SessionRecord::Header(h) if h.system == "sys\nprompt"));
        assert_eq!(recs[3], SessionRecord::Log(Message::user("hi")));
        assert_eq!(read_events(&p).unwrap().len(), 2);
        assert_eq!(list_sessions(ws.path()), vec!["abc".to_string()]);
    }
}
