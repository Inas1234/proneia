//! Observation masking for long tasks. When the estimated context passes
//! `context.mask_threshold × context_window`, old chain results keep their
//! status line (and surprise summary lines) and lose their bulky output,
//! which becomes a one-line stub. The system prefix is never touched, and the
//! most recent results stay whole.
//!
//! Images on chain results (screenshots) go the same way: a masked result
//! keeps a one-line note with the image's saved path instead. Because images
//! are heavy, they are also dropped from all but the recent results as soon
//! as more than [`MAX_LIVE_IMAGES`] are in the log, below the threshold too.

use prometheus_protocol::{Image, Message, MessageContent};

/// Chain results at the end of the log that are never masked.
pub const KEEP_RECENT: usize = 3;
/// Images one chain result carries at most.
pub const MAX_RESULT_IMAGES: usize = 8;
/// Images the log may hold before old ones are dropped regardless of the
/// context threshold.
pub const MAX_LIVE_IMAGES: usize = 8;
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
        MessageContent::ChainResult { text, images, .. } => {
            text.len() + images.iter().map(|i| i.estimated_tokens() as usize * 4).sum::<usize>()
        }
    }
}

/// Images still in the log.
pub fn live_images(log: &[Message]) -> usize {
    log.iter()
        .map(|m| match &m.content {
            MessageContent::ChainResult { images, .. } => images.len(),
            _ => 0,
        })
        .sum()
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
    let images = drop_images(log, &result_idx[..cut]);
    res.entries += images.entries;
    res.tokens_freed += images.tokens_freed;
    res
}

/// Drop the images of every chain result except the last `keep_recent`,
/// leaving a note with their saved paths.
pub fn mask_old_images(log: &mut [Message], keep_recent: usize) -> MaskResult {
    let result_idx: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m.content, MessageContent::ChainResult { .. }))
        .map(|(i, _)| i)
        .collect();
    let cut = result_idx.len().saturating_sub(keep_recent);
    drop_images(log, &result_idx[..cut])
}

fn drop_images(log: &mut [Message], at: &[usize]) -> MaskResult {
    let mut res = MaskResult::default();
    for &i in at {
        if let MessageContent::ChainResult { text, images, .. } = &mut log[i].content
            && !images.is_empty()
        {
            let note = Image::text_note(images, "older images are dropped to save context");
            res.entries += 1;
            res.tokens_freed += images.iter().map(Image::estimated_tokens).sum::<u64>();
            res.tokens_freed = res.tokens_freed.saturating_sub((note.len() / 4) as u64 + 1);
            images.clear();
            text.push('\n');
            text.push_str(&note);
        }
    }
    res
}

const STUB_PREFIX: &str = "[output masked:";

/// A line left by [`drop_images`] (or an adapter): keeps the saved path.
fn is_image_note(line: &str) -> bool {
    line.starts_with('[') && line.contains(" not shown (")
}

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
                || is_image_note(l)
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
                images: Vec::new(),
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

    fn shot(path: &str) -> Image {
        Image {
            media_type: "image/jpeg".into(),
            data: "QUJD".into(),
            width: 1280,
            height: 800,
            path: Some(path.into()),
        }
    }

    fn with_images(text: &str, images: Vec<Image>) -> Message {
        let mut m = result(text);
        if let MessageContent::ChainResult { images: i, .. } = &mut m.content {
            *i = images;
        }
        m
    }

    #[test]
    fn images_count_toward_the_estimate_and_old_ones_are_masked() {
        let mut log = vec![Message::user("task")];
        for n in 0..5 {
            log.push(Message::assistant("x"));
            log.push(with_images("chain c1: 1/1 steps as expected (screenshot s1)", vec![shot(&format!("s{n}.png"))]));
        }
        assert_eq!(live_images(&log), 5);
        let before = estimate_tokens("sys", &log);
        assert!(before >= 5 * 1365);
        let r = mask_old_outputs(&mut log, 3);
        assert_eq!(r.entries, 2, "the two old results lose their images");
        assert_eq!(live_images(&log), 3);
        assert!(estimate_tokens("sys", &log) < before - 2 * 1300);
        let MessageContent::ChainResult { text, images, .. } = &log[2].content else { panic!() };
        assert!(images.is_empty());
        assert!(text.ends_with("[1 image not shown (older images are dropped to save context); saved at s0.png]"), "{text}");
        let MessageContent::ChainResult { images, .. } = &log[10].content else { panic!() };
        assert_eq!(images.len(), 1);
        assert_eq!(mask_old_outputs(&mut log, 3), MaskResult::default(), "idempotent");
    }

    #[test]
    fn mask_old_images_leaves_text_alone() {
        let mut log = vec![
            with_images(&big(50), vec![shot("a.png"), shot("a.png")]),
            with_images("chain c2", vec![shot("b.png")]),
        ];
        let r = mask_old_images(&mut log, 1);
        assert_eq!(r.entries, 1);
        let MessageContent::ChainResult { text, images, .. } = &log[0].content else { panic!() };
        assert!(images.is_empty());
        assert!(text.starts_with(&big(50)));
        assert!(text.ends_with("[2 images not shown (older images are dropped to save context); saved at a.png]"));
        assert_eq!(live_images(&log), 1);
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
