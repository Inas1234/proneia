//! `generate`: write a big new file (or several new files) as parts that
//! separate model calls write in parallel, then assemble and write them.
//!
//! Most of a run's wall time is one model call writing a large file. A
//! `generate` step splits that output: every part gets the shared `contract`,
//! the file `template` (if any) and its own `spec`, all parts are generated
//! concurrently, and the files are written only when every part succeeded.
//! Each call is recorded on the [`UsageMeter`] so session stats stay honest.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use prometheus_protocol::{
    Extension, Message, ModelAdapter, ModelError, ModelOutput, ModelRequest, NullSink, SideEffect,
    ToolOutput, ToolSpec,
};
use serde_json::{Map, Value, json};
use tokio::task::JoinSet;

use crate::meter::UsageMeter;

/// The tool name, as used in `{"do": "generate"}`.
pub const TOOL: &str = "generate";

/// Default output limit of one part's model call.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_000;

/// At most this many parts per step.
pub const MAX_PARTS: usize = 16;

/// System prompt of every part's model call.
pub const GEN_SYSTEM: &str = "You write one part of a file, or one file of a set, that a coding harness assembles \
from several parts. The other parts are written at the same time by separate calls that cannot see your output, so \
follow the contract exactly: use the ids, names, signatures, globals and data shapes it gives, and do not write what \
other parts own. Write complete, working code with no placeholders or TODOs. Reply with only the code for your part \
in one fenced code block, with no explanation before or after it.";

const SYSTEM_PROMPT: &str = r#"A big new file is slow to write in one reply. `generate` splits it into parts that separate model calls write in parallel; the harness then assembles and writes the files. Use it for a new file of roughly 150+ lines, or several new files that can be written independently. Do not use it for small files or to change existing code: use `write` or `edit`.

- Parts cannot see each other. Each knows only the `contract`, the `template` and its own `spec`, so the `contract` must name everything they share: element ids, function names and signatures, globals, data shapes, events, file names.
- Each `spec` is self-contained: what this part contains and does, in enough detail to write it alone.
- One file: give `path` and `template`, the file's skeleton (markup, element ids, structure) with a `{{name}}` placeholder where each part's code goes; every part is used exactly once. Several files: give each part its own `path` and leave out `template`. Part names use letters, digits, `_` and `-`.
- Give the step `"expect": {"file_exists": "<path>"}` and follow it in the same chain with checks (a `read` with `contains` for key ids and functions, a syntax check or the tests) and `finish`.

{"id": "s1", "do": "generate", "path": "index.html", "contract": "ids #game (canvas), #score; globals: const state = {score: 0}; functions update(dt), draw()", "template": "<!DOCTYPE html>\n<html><head><style>\n{{css}}\n</style></head>\n<body><canvas id=\"game\"></canvas><div id=\"score\"></div>\n<script>\n{{logic}}\n{{render}}\n</script></body></html>\n", "parts": [{"name": "css", "spec": "..."}, {"name": "logic", "spec": "..."}, {"name": "render", "spec": "..."}], "expect": {"file_exists": "index.html"}}"#;

/// The `generate` step. See the module docs.
///
/// Its model must not be the main conversation's adapter instance: adapters
/// may keep per-conversation state (the Anthropic adapter replays thinking).
pub struct GenerateTool {
    model: RwLock<Option<Arc<dyn ModelAdapter>>>,
    meter: Arc<UsageMeter>,
    max_output_tokens: u32,
    retry_delay: Duration,
}

impl GenerateTool {
    pub fn new(model: Arc<dyn ModelAdapter>, meter: Arc<UsageMeter>) -> Self {
        let t = Self::idle(meter);
        t.set_model(Some(model));
        t
    }

    /// Without a model yet: steps fail with a clear error until
    /// [`set_model`](Self::set_model) provides one.
    pub fn idle(meter: Arc<UsageMeter>) -> Self {
        Self {
            model: RwLock::new(None),
            meter,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            retry_delay: Duration::from_secs(2),
        }
    }

    /// Output limit of each part's model call.
    pub fn with_max_output_tokens(mut self, n: u32) -> Self {
        self.max_output_tokens = n.max(1);
        self
    }

    /// Wait before retrying a part after a retryable error.
    pub fn with_retry_delay(mut self, d: Duration) -> Self {
        self.retry_delay = d;
        self
    }

    /// Switch the generation model (e.g. after `/model`); `None` disables it.
    pub fn set_model(&self, model: Option<Arc<dyn ModelAdapter>>) {
        *self.model.write().unwrap_or_else(|e| e.into_inner()) = model;
    }

    pub fn model(&self) -> Option<Arc<dyn ModelAdapter>> {
        self.model.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    async fn run(&self, args: &Map<String, Value>, workspace: &Path) -> anyhow::Result<ToolOutput> {
        let job = Job::parse(args)
            .map_err(|errs| anyhow!("invalid generate step: {}", errs.join("; ")))?;
        let Some(model) = self.model() else {
            bail!(
                "parallel generation is not available with the current model; write the file with `write` instead"
            );
        };
        let started = Instant::now();
        let codes = self
            .generate_all(&job, model)
            .await
            .map_err(|e| anyhow!("{e}; nothing was written"))?;
        let elapsed = started.elapsed();
        let files = job.assemble(&codes);
        for f in &files {
            let full = workspace.join(&f.path);
            if let Some(dir) = full.parent() {
                tokio::fs::create_dir_all(dir)
                    .await
                    .map_err(|e| anyhow!("creating {}: {e}", dir.display()))?;
            }
            tokio::fs::write(&full, &f.content)
                .await
                .map_err(|e| anyhow!("writing {}: {e}", f.path))?;
        }
        Ok(ToolOutput {
            output: summary(&job, &files, &codes, elapsed),
            exit_code: Some(0),
            images: Vec::new(),
        })
    }

    /// Every part's code, in part order. Stops at the first failed part.
    async fn generate_all(
        &self,
        job: &Job,
        model: Arc<dyn ModelAdapter>,
    ) -> Result<Vec<String>, String> {
        let mut set = JoinSet::new();
        for (i, part) in job.parts.iter().enumerate() {
            let call = PartCall {
                model: model.clone(),
                meter: self.meter.clone(),
                prompt: job.prompt(i),
                label: format!("generate {} ({})", job.target_path(i), part.name),
                max_output_tokens: self.max_output_tokens,
                retry_delay: self.retry_delay,
            };
            set.spawn(async move { (i, call.run().await) });
        }
        let mut codes: Vec<Option<String>> = vec![None; job.parts.len()];
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((i, Ok(code))) => codes[i] = Some(code),
                Ok((i, Err(e))) => {
                    set.abort_all();
                    return Err(format!("part `{}` failed: {e}", job.parts[i].name));
                }
                Err(e) => {
                    set.abort_all();
                    return Err(format!("a part's task failed: {e}"));
                }
            }
        }
        codes
            .into_iter()
            .enumerate()
            .map(|(i, c)| c.ok_or_else(|| format!("part `{}` produced nothing", job.parts[i].name)))
            .collect()
    }
}

/// One part's model call, with one retry after a retryable error.
struct PartCall {
    model: Arc<dyn ModelAdapter>,
    meter: Arc<UsageMeter>,
    prompt: String,
    label: String,
    max_output_tokens: u32,
    retry_delay: Duration,
}

impl PartCall {
    async fn run(self) -> Result<String, String> {
        let log = [Message::user(self.prompt.as_str())];
        let schema = Value::Null;
        let mut retried = false;
        loop {
            let t0 = Instant::now();
            let req = ModelRequest {
                system: GEN_SYSTEM,
                log: &log,
                chain_schema: &schema,
                max_output_tokens: self.max_output_tokens,
            };
            let result = self.model.complete(req, &NullSink).await;
            let ms = t0.elapsed().as_millis() as u64;
            let resp = match result {
                Ok(r) => r,
                Err(e) if e.is_retryable() && !retried => {
                    retried = true;
                    tokio::time::sleep(retry_wait(&e, self.retry_delay)).await;
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            self.meter
                .record(resp.usage.clone(), ms, self.label.as_str());
            let text = match resp.output {
                ModelOutput::Text { text } => text,
                ModelOutput::ToolCall { .. } => {
                    return Err("the model answered with a tool call instead of code".into());
                }
            };
            if matches!(resp.stop_reason.as_deref(), Some("max_tokens" | "length")) {
                return Err(format!(
                    "the reply hit the output limit ({} tokens) and is cut off; split this part into smaller parts",
                    self.max_output_tokens
                ));
            }
            return extract_code(&text).ok_or_else(|| "the model's reply was empty".to_string());
        }
    }
}

fn retry_wait(e: &ModelError, default: Duration) -> Duration {
    match e {
        ModelError::RateLimited {
            retry_after_secs: Some(s),
        } => Duration::from_secs((*s).min(30)).max(default),
        _ => default,
    }
}

/// The code of a model reply: the body of the first fenced block (with or
/// without a language tag), else the trimmed text. `None` when empty.
///
/// Fences inside the block that carry an info string (```` ```sh ````) open
/// a nested block, so a markdown file with code samples stays whole; a fence
/// shorter than the opening one never closes it.
pub fn extract_code(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let body = match lines
        .iter()
        .position(|l| fence_len(l.trim_start()).is_some())
    {
        None => text.trim().to_string(),
        Some(open) => {
            let n = fence_len(lines[open].trim_start()).unwrap_or(3);
            let mut depth = 0usize;
            let mut end = lines.len();
            for (j, l) in lines.iter().enumerate().skip(open + 1) {
                let t = l.trim();
                let Some(m) = fence_len(t).filter(|&m| m >= n) else {
                    continue;
                };
                if !t[m..].trim().is_empty() {
                    depth += 1;
                } else if depth > 0 {
                    depth -= 1;
                } else {
                    end = j;
                    break;
                }
            }
            let mut body: Vec<&str> = lines[open + 1..end].to_vec();
            while body.first().is_some_and(|l| l.trim().is_empty()) {
                body.remove(0);
            }
            body.join("\n").trim_end().to_string()
        }
    };
    (!body.trim().is_empty()).then_some(body)
}

fn fence_len(line: &str) -> Option<usize> {
    let n = line.chars().take_while(|&c| c == '`').count();
    (n >= 3).then_some(n)
}

/// A fence longer than any backtick run in `text`.
fn fence_for(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    "`".repeat((longest + 1).max(3))
}

fn placeholder(name: &str) -> String {
    format!("{{{{{name}}}}}")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `{{name}}` placeholders in a template: (start, end, name).
fn placeholders(template: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = template[i..].find("{{") {
        let start = i + off;
        let rest = &template[start + 2..];
        if let Some(close) = rest.find("}}")
            && valid_name(&rest[..close])
        {
            let end = start + 2 + close + 2;
            out.push((start, end, &rest[..close]));
            i = end;
            continue;
        }
        // `{` is one byte, so this stays on a char boundary.
        i = start + 1;
    }
    out
}

/// A workspace-relative path with `.` and `..` resolved, or `None` if it is
/// absolute, empty or leaves the workspace.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in Path::new(path.trim()).components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[derive(Debug)]
struct Part {
    name: String,
    spec: String,
    /// Its own file; `None` fills a template placeholder.
    path: Option<String>,
}

/// A validated `generate` step.
#[derive(Debug)]
struct Job {
    contract: String,
    /// `(path, template)` in template mode.
    template: Option<(String, String)>,
    parts: Vec<Part>,
}

struct OutFile {
    path: String,
    content: String,
}

impl Job {
    /// Every problem at once, so one rejected step fixes them all.
    fn parse(args: &Map<String, Value>) -> Result<Job, Vec<String>> {
        let mut errs = Vec::new();
        let path_of = |raw: &str, errs: &mut Vec<String>| -> Option<String> {
            let p = normalize(raw);
            if p.is_none() {
                errs.push(format!(
                    "path `{raw}` must be relative and stay inside the workspace"
                ));
            }
            p
        };
        let string = |k: &str, errs: &mut Vec<String>| -> Option<String> {
            match args.get(k) {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    errs.push(format!("`{k}` must be a string"));
                    None
                }
            }
        };

        let contract = string("contract", &mut errs).unwrap_or_default();
        if contract.trim().is_empty() {
            errs.push(
                "`contract` is required: name every id, function, global and data shape the parts share".into(),
            );
        }
        let top_raw = string("path", &mut errs);
        let top_path = top_raw.as_deref().and_then(|p| path_of(p, &mut errs));
        let template = string("template", &mut errs);

        let mut parts = Vec::new();
        match args.get("parts").and_then(Value::as_array) {
            Some(list) if !list.is_empty() => {
                if list.len() > MAX_PARTS {
                    errs.push(format!(
                        "at most {MAX_PARTS} parts per step, got {}",
                        list.len()
                    ));
                }
                let mut seen = HashSet::new();
                for (i, p) in list.iter().enumerate() {
                    let field = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_owned);
                    let Some(name) = field("name") else {
                        errs.push(format!("part {} has no `name`", i + 1));
                        continue;
                    };
                    if !valid_name(&name) {
                        errs.push(format!("part name `{name}` must match [A-Za-z0-9_-]+"));
                    } else if !seen.insert(name.clone()) {
                        errs.push(format!("duplicate part name `{name}`"));
                    }
                    let spec = field("spec").unwrap_or_default();
                    if spec.trim().is_empty() {
                        errs.push(format!("part `{name}` has no `spec`"));
                    }
                    let path = field("path").and_then(|raw| path_of(&raw, &mut errs));
                    parts.push(Part { name, spec, path });
                }
            }
            _ => errs.push(
                "generate needs `parts`: a non-empty list of {\"name\", \"spec\"} objects".into(),
            ),
        }

        let inline: Vec<&Part> = parts.iter().filter(|p| p.path.is_none()).collect();
        let template = match (top_path, template) {
            (Some(path), Some(t)) => {
                let mut counts: HashMap<&str, usize> = HashMap::new();
                for (_, _, name) in placeholders(&t) {
                    *counts.entry(name).or_default() += 1;
                }
                let mut names: Vec<(&str, usize)> = counts.iter().map(|(k, v)| (*k, *v)).collect();
                names.sort();
                for (name, n) in names {
                    match parts.iter().find(|p| p.name == name) {
                        None => errs.push(format!(
                            "template placeholder {} has no part",
                            placeholder(name)
                        )),
                        Some(p) if p.path.is_some() => errs.push(format!(
                            "part `{name}` has its own `path` but the template also uses {}",
                            placeholder(name)
                        )),
                        Some(_) if n > 1 => errs.push(format!(
                            "{} appears {n} times in the template; use each placeholder once",
                            placeholder(name)
                        )),
                        Some(_) => {}
                    }
                }
                for p in &inline {
                    if !counts.contains_key(p.name.as_str()) {
                        errs.push(format!(
                            "part `{}` is not used: put {} in the template or give the part its own `path`",
                            p.name,
                            placeholder(&p.name)
                        ));
                    }
                }
                Some((path, t))
            }
            // An invalid `path` was already reported.
            (None, _) if top_raw.is_some() => None,
            (None, Some(_)) => {
                errs.push("`template` needs a `path`: the file it is written to".into());
                None
            }
            (Some(_), None) => {
                errs.push(
                    "`path` needs a `template`; for separate files give each part its own `path`"
                        .into(),
                );
                None
            }
            (None, None) => {
                if !inline.is_empty() {
                    let names: Vec<String> =
                        inline.iter().map(|p| format!("`{}`", p.name)).collect();
                    errs.push(format!(
                        "parts without their own `path` ({}) need a top-level `path` and `template`",
                        names.join(", ")
                    ));
                }
                None
            }
        };

        let mut outputs = HashSet::new();
        let targets = template
            .iter()
            .map(|(p, _)| p)
            .chain(parts.iter().filter_map(|p| p.path.as_ref()));
        for p in targets {
            if !outputs.insert(p.clone()) {
                errs.push(format!("more than one part writes `{p}`"));
            }
        }

        if errs.is_empty() {
            Ok(Job {
                contract,
                template,
                parts,
            })
        } else {
            Err(errs)
        }
    }

    /// The file part `i` ends up in.
    fn target_path(&self, i: usize) -> &str {
        match (&self.parts[i].path, &self.template) {
            (Some(p), _) => p,
            (None, Some((p, _))) => p,
            (None, None) => "",
        }
    }

    /// What part `i` writes, e.g. "the code that replaces {{css}} in `index.html`".
    fn target(&self, i: usize) -> String {
        match &self.parts[i].path {
            Some(p) => format!("the whole file `{p}`"),
            None => format!(
                "the code that replaces {} in `{}`",
                placeholder(&self.parts[i].name),
                self.target_path(i)
            ),
        }
    }

    /// The user prompt of part `i`'s model call.
    fn prompt(&self, i: usize) -> String {
        let part = &self.parts[i];
        let mut s = format!(
            "Write part `{}` of a {}-part job: {}.\n\nContract shared by every part (follow it exactly):\n{}\n\n",
            part.name,
            self.parts.len(),
            self.target(i),
            self.contract.trim()
        );
        if let Some((path, t)) = &self.template {
            let fence = fence_for(t);
            s.push_str(&format!(
                "`{path}` is assembled from this template; each {{{{name}}}} placeholder is replaced verbatim by one part's code:\n{fence}\n{t}\n{fence}\n\n"
            ));
        }
        if self.parts.len() > 1 {
            s.push_str("Other parts, written at the same time by others (do not write them):\n");
            for (j, other) in self.parts.iter().enumerate().filter(|(j, _)| *j != i) {
                s.push_str(&format!(
                    "- `{}`, {}: {}\n",
                    other.name,
                    self.target(j),
                    one_line(&other.spec, 300)
                ));
            }
            s.push('\n');
        }
        s.push_str(&format!(
            "Your part, `{}`:\n{}\n\n",
            part.name,
            part.spec.trim()
        ));
        s.push_str(&format!(
            "Reply with only {} in one fenced code block, no explanation.",
            match &part.path {
                Some(p) => format!("the content of `{p}`"),
                None => format!("the code for {}", placeholder(&part.name)),
            }
        ));
        s
    }

    /// The files to write, template file first.
    fn assemble(&self, codes: &[String]) -> Vec<OutFile> {
        let mut out = Vec::new();
        if let Some((path, t)) = &self.template {
            let mut content =
                String::with_capacity(t.len() + codes.iter().map(String::len).sum::<usize>());
            let mut at = 0;
            for (start, end, name) in placeholders(t) {
                content.push_str(&t[at..start]);
                if let Some(i) = self.parts.iter().position(|p| p.name == name) {
                    content.push_str(&codes[i]);
                }
                at = end;
            }
            content.push_str(&t[at..]);
            out.push(OutFile {
                path: path.clone(),
                content,
            });
        }
        for (part, code) in self.parts.iter().zip(codes) {
            if let Some(p) = &part.path {
                let mut content = code.clone();
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                out.push(OutFile {
                    path: p.clone(),
                    content,
                });
            }
        }
        out
    }
}

/// e.g. `wrote index.html (412 lines): css 80 lines, logic 250 lines; 2 parts generated in parallel in 14.2s`.
fn summary(job: &Job, files: &[OutFile], codes: &[String], elapsed: Duration) -> String {
    let mut pieces = Vec::new();
    let mut separate = files;
    if let Some((path, _)) = &job.template {
        let detail: Vec<String> = job
            .parts
            .iter()
            .zip(codes)
            .filter(|(p, _)| p.path.is_none())
            .map(|(p, c)| format!("{} {} lines", p.name, c.lines().count()))
            .collect();
        let lines = files.first().map_or(0, |f| f.content.lines().count());
        pieces.push(format!(
            "wrote {path} ({lines} lines): {}",
            detail.join(", ")
        ));
        separate = &files[1.min(files.len())..];
    }
    if !separate.is_empty() {
        let list: Vec<String> = separate
            .iter()
            .map(|f| format!("{} ({} lines)", f.path, f.content.lines().count()))
            .collect();
        if separate.len() == 1 {
            pieces.push(format!("wrote {}", list[0]));
        } else {
            pieces.push(format!(
                "wrote {} files: {}",
                separate.len(),
                list.join(", ")
            ));
        }
    }
    let n = job.parts.len();
    let how = if n == 1 {
        "1 part generated".to_string()
    } else {
        format!("{n} parts generated in parallel")
    };
    format!(
        "{}; {how} in {:.1}s",
        pieces.join("; "),
        elapsed.as_secs_f64()
    )
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let cut: String = flat.chars().take(max).collect();
        format!("{cut}...")
    }
}

fn args_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "one-file mode: the file the template is written to"},
            "contract": {"type": "string", "description": "everything the parts share: element ids, function names and signatures, globals, data shapes, file names"},
            "template": {"type": "string", "description": "one-file mode: the file skeleton with one {{name}} placeholder per part"},
            "parts": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_PARTS,
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "pattern": "^[A-Za-z0-9_-]+$"},
                        "spec": {"type": "string", "description": "self-contained description of this part"},
                        "path": {"type": "string", "description": "write this part as its own file instead of into the template"}
                    },
                    "required": ["name", "spec"]
                }
            }
        },
        "required": ["contract", "parts"]
    })
}

#[async_trait]
impl Extension for GenerateTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn system_prompt(&self) -> Option<String> {
        Some(SYSTEM_PROMPT.to_string())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: TOOL.into(),
            description: "write a big new file, or several new files, fast: separate model calls write the parts \
                          in parallel from a shared `contract`, then the harness assembles and writes them"
                .into(),
            args_schema: args_schema(),
            side_effect: SideEffect::Reversible,
            observe: false,
        }]
    }

    fn rewrites_chains(&self) -> bool {
        false
    }

    /// Fails (an `Err`, so the step fails whatever its `expect` says) on
    /// invalid args, a missing model or a failed part; nothing is written
    /// then.
    async fn run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        workspace: &Path,
    ) -> anyhow::Result<ToolOutput> {
        if tool != TOOL {
            bail!("extension {TOOL} has no tool {tool}");
        }
        self.run(args, workspace).await
    }
}

#[cfg(test)]
mod tests;
