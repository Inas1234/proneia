//! Observation masking for long tasks. When the estimated context passes
//! `context.mask_threshold × context_window`, old chain results keep their
//! status line (and surprise summary lines) and lose their bulky output,
//! which becomes a one-line stub. The system prefix is never touched, and the
//! most recent results stay whole.

use prometheus_protocol::{Message, MessageContent};

/// Chain results at the end of the log that are never masked.
pub const KEEP_RECENT: usize = 3;
/// Results whose masked form would save less than this are left alone.
const MIN_SAVING: usize = 200;

/// Rough token estimate: characters / 4.
pub fn estimate_tokens(system: &str, log: &[Message]) -> u64 {
    let chars: usize = system.len() + log.iter().map(message_chars).sum::<usize>();
    (chars / 4) as u64
}

fn message_chars(m: &Message) -> usize {
    match &m.content {
        MessageContent::Text { text } => text.len(),
        MessageContent::ChainCall { input, .. } => {
            serde_json::to_string(input).map(|s| s.len()).unwrap_or(0)
        }
        MessageContent::ChainResult { text, .. } => text.len(),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaskResult {
    pub entries: u32,
    pub tokens_freed: u64,
}

/// Mask every chain result except the last `keep_recent`. Results already
/// masked are skipped, so calling this repeatedly is cheap and stable.
pub fn mask_old_outputs(log: &mut [Message], keep_recent: usize) -> MaskResult {
    let result_idx: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m.content, MessageContent::ChainResult { .. }))
        .map(|(i, _)| i)
        .collect();
    let cut = result_idx.len().saturating_sub(keep_recent);
    let mut res = MaskResult::default();
    let mut chars = 0usize;
    for &i in &result_idx[..cut] {
        if let MessageContent::ChainResult { text, .. } = &mut log[i].content
            && let Some(masked) = mask_text(text)
        {
            res.entries += 1;
            chars += text.len() - masked.len();
            *text = masked;
        }
    }
    res.tokens_freed = (chars / 4) as u64;
    res
}

const STUB_PREFIX: &str = "[output masked:";

/// The masked form of one result, or `None` if masking would not help.
pub fn mask_text(text: &str) -> Option<String> {
    let mut lines = text.lines();
    let first = lines.next()?;
    let rest: Vec<&str> = lines.collect();
    if rest.iter().any(|l| l.starts_with(STUB_PREFIX)) {
        return None;
    }
    // Keep the lines that summarise a surprise; drop the outputs.
    let keep: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|l| {
            ["expected:", "got:", "workspace:", "not run:", "[harness]"]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .collect();
    let dropped = rest.len() - keep.len();
    if dropped == 0 {
        return None;
    }
    let mut out = String::from(first);
    for l in keep {
        out.push('\n');
        out.push_str(l);
    }
    out.push_str(&format!(
        "\n{STUB_PREFIX} {dropped} lines of old output; read or re-run to see it again]"
    ));
    (text.len() >= out.len() + MIN_SAVING).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_protocol::Role;

    fn result(text: &str) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: None,
                text: text.into(),
                is_error: false,
            },
        }
    }

    fn big(n: usize) -> String {
        let body: Vec<String> = (0..n)
            .map(|i| format!("line {i} of some file content here"))
            .collect();
        format!(
            "chain c1: 1/1 steps as expected (read s1)\n--- s1 read a.rs ---\n{}",
            body.join("\n")
        )
    }

    #[test]
    fn masks_old_results_only_and_is_idempotent() {
        let mut log = vec![Message::user("task")];
        for _ in 0..5 {
            log.push(Message::assistant("x"));
            log.push(result(&big(50)));
        }
        let before = estimate_tokens("sys", &log);
        let r = mask_old_outputs(&mut log, 3);
        assert_eq!(r.entries, 2);
        assert!(r.tokens_freed > 0);
        assert!(estimate_tokens("sys", &log).abs_diff(before - r.tokens_freed) <= 1);
        let MessageContent::ChainResult { text, .. } = &log[2].content else {
            panic!()
        };
        assert_eq!(
            text,
            "chain c1: 1/1 steps as expected (read s1)\n[output masked: 51 lines of old output; read or re-run to see it again]"
        );
        let MessageContent::ChainResult { text, .. } = &log[10].content else {
            panic!()
        };
        assert_eq!(text, &big(50));
        assert_eq!(mask_old_outputs(&mut log, 3), MaskResult::default());
    }

    #[test]
    fn surprise_summary_lines_survive() {
        let t = format!(
            "SURPRISE in chain c4 at s2 (shell: pytest -q)\nexpected: exit 0\ngot:      exit 1\noutput (last 40 of 212 lines):\n{}\nworkspace: restored to before s2\nnot run: s3",
            "  E boom happened here\n".repeat(30)
        );
        let m = mask_text(&t).unwrap();
        assert!(m.starts_with("SURPRISE in chain c4 at s2"));
        assert!(m.contains("\nexpected: exit 0\ngot:      exit 1\nworkspace: restored to before s2\nnot run: s3\n[output masked:"));
        assert!(!m.contains("boom"));
        assert_eq!(mask_text("chain c1: 2/2 steps as expected"), None);
        assert_eq!(mask_text("chain c1\nshort"), None, "not worth masking");
    }
}
