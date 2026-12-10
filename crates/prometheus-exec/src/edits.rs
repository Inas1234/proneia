//! Multi-edit: several find/replace pairs applied in order to one file's
//! text, all or none, and the size report for large `write`s.

use prometheus_protocol::EditPair;

use crate::render::one_line;

/// A `write` over an existing file at least this big reports how much of
/// it actually changed.
pub const LARGE_WRITE_BYTES: usize = 8 * 1024;

/// Every pair applied.
#[derive(Debug, PartialEq)]
pub struct Applied {
    pub text: String,
    /// Replacements made, summed over the pairs.
    pub replacements: usize,
}

/// A pair that did not apply; nothing was changed.
#[derive(Debug, PartialEq)]
pub struct PairFailed {
    /// One line for the surprise's `got:`.
    pub got: String,
    /// Where the text is, or what is near it.
    pub detail: String,
}

/// Apply `edits` to `content` in order, each to the text the earlier pairs
/// left. A pair must match exactly once, or at least once with `all`.
/// Tolerates `\n` in `find` against a CRLF file, as `edit` does.
pub fn apply(content: &str, edits: &[EditPair]) -> Result<Applied, PairFailed> {
    let mut text = content.to_owned();
    let mut replacements = 0;
    let n = edits.len();
    for (i, pair) in edits.iter().enumerate() {
        let which = if n > 1 {
            format!("pair {} of {n}", i + 1)
        } else {
            "find".to_owned()
        };
        if pair.find.is_empty() {
            return Err(PairFailed {
                got: format!("{which}: `find` is empty; nothing changed"),
                detail: String::new(),
            });
        }
        let (find, replace) = crlf_tolerant(&text, &pair.find, &pair.replace);
        let count = text.matches(find.as_str()).count();
        let ok = if pair.all { count > 0 } else { count == 1 };
        if !ok {
            let short = one_line(&pair.find, 60);
            let got = if count == 0 {
                format!("{which} ({short:?}) matched 0 times")
            } else {
                format!("{which} ({short:?}) matched {count} times, expected 1")
            };
            // Nothing is written, so point at the file as it is on disk;
            // fall back to the text the earlier pairs made.
            let after = || {
                format!("\n(lines of the text after pairs 1-{i}, which were not written either)")
            };
            let detail = if count > 0 {
                let mut d = ambiguous(&text, &find);
                if i > 0 {
                    d.push_str(&after());
                }
                d
            } else {
                // Exact first line before similar lines; the file on disk
                // before the earlier pairs' text.
                [false, true]
                    .into_iter()
                    .find_map(|fuzzy| {
                        nearby(content, &pair.find, fuzzy).or_else(|| {
                            (i > 0)
                                .then(|| nearby(&text, &pair.find, fuzzy).map(|d| d + &after()))
                                .flatten()
                        })
                    })
                    .unwrap_or_else(|| {
                        "neither the first line of `find` nor any line close to it is in the file"
                            .into()
                    })
            };
            return Err(PairFailed { got, detail });
        }
        text = text.replace(find.as_str(), &replace);
        replacements += count;
    }
    Ok(Applied { text, replacements })
}

/// `find`/`replace` with `\n` turned into `\r\n` when only that form
/// matches a CRLF text.
fn crlf_tolerant(text: &str, find: &str, replace: &str) -> (String, String) {
    if !text.contains(find)
        && text.contains("\r\n")
        && find.contains('\n')
        && !find.contains("\r\n")
    {
        let f2 = find.replace('\n', "\r\n");
        if text.contains(f2.as_str()) {
            return (f2, replace.replace("\r\n", "\n").replace('\n', "\r\n"));
        }
    }
    (find.to_owned(), replace.to_owned())
}

fn ambiguous(text: &str, find: &str) -> String {
    let lines: Vec<String> = text
        .match_indices(find)
        .take(10)
        .map(|(b, _)| (text[..b].matches('\n').count() + 1).to_string())
        .collect();
    format!(
        "matches start at line(s) {}; add surrounding text so it matches once, or set \"all\": true",
        lines.join(", ")
    )
}

/// The lines around where `find` most likely was meant to go: where its
/// first line (trimmed) is or, with `fuzzy`, the most similar line. Lines
/// keep their indentation so the model can copy them.
fn nearby(text: &str, find: &str, fuzzy: bool) -> Option<String> {
    let first = find.lines().map(str::trim).find(|l| !l.is_empty())?;
    let lines: Vec<&str> = text.lines().collect();
    let (at, how) = if fuzzy {
        (
            closest(&lines, first)?,
            "no line has the first line of `find`; the most similar is",
        )
    } else {
        (
            lines.iter().position(|l| l.contains(first))?,
            "the first line of `find` is at",
        )
    };
    let from = at.saturating_sub(2);
    let to = (at + 3).min(lines.len());
    let width = to.to_string().len();
    let mut out = format!("{how} line {}:", at + 1);
    for (n, l) in lines[from..to].iter().enumerate() {
        out.push_str(&format!("\n{:>width$}\t{}", from + n + 1, clip(l, 200)));
    }
    Some(out)
}

fn clip(line: &str, max: usize) -> String {
    if line.chars().count() > max {
        let cut: String = line.chars().take(max - 3).collect();
        format!("{cut}...")
    } else {
        line.to_owned()
    }
}

/// The line most like `want`, if any is reasonably close.
fn closest(lines: &[&str], want: &str) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (i, l) in lines.iter().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.len() > want.len() * 3 + 40 {
            continue;
        }
        let r = similar::TextDiff::from_chars(l, want).ratio();
        if best.is_none_or(|(_, b)| r > b) {
            best = Some((i, r));
        }
    }
    best.filter(|&(_, r)| r >= 0.6).map(|(i, _)| i)
}

/// Bytes of `new` that sit on lines unchanged from `old`.
pub fn unchanged_bytes(old: &str, new: &str) -> usize {
    similar::TextDiff::from_lines(old, new)
        .iter_all_changes()
        .filter(|c| c.tag() == similar::ChangeTag::Equal)
        .map(|c| c.value().len())
        .sum()
}

/// `45 KB`, `9.5 KB`.
pub fn kb(bytes: usize) -> String {
    let k = bytes as f64 / 1024.0;
    if k >= 10.0 {
        format!("{} KB", k.round() as u64)
    } else {
        format!("{k:.1} KB")
    }
}

/// For a `write` that replaced an existing file of at least
/// [`LARGE_WRITE_BYTES`]: the size clause for the step output and, when
/// most of the file came back unchanged, advice for the model.
pub fn large_write(path: &str, old: &str, new: &str) -> Option<(String, Option<String>)> {
    if old.len() < LARGE_WRITE_BYTES {
        return None;
    }
    let pct = if new.is_empty() {
        0
    } else {
        unchanged_bytes(old, new) * 100 / new.len()
    };
    let size = format!("rewrote {}, {pct}% unchanged", kb(new.len()));
    let advice = (pct >= 50).then(|| {
        format!(
            "write rewrote {path} in full ({}) though {pct}% of it was unchanged; \
             change an existing file with `edit` (several pairs go in one step as \"edits\"), \
             which sends only the changed text",
            kb(new.len())
        )
    });
    Some((size, advice))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(f: &str, r: &str) -> EditPair {
        EditPair {
            find: f.into(),
            replace: r.into(),
            all: false,
        }
    }

    #[test]
    fn applies_every_pair_in_order() {
        let a = apply("a b c", &[pair("a", "A"), pair("c", "C")]).unwrap();
        assert_eq!(
            a,
            Applied {
                text: "A b C".into(),
                replacements: 2
            }
        );
    }

    #[test]
    fn later_pairs_see_earlier_results() {
        // Pair 2 matches text pair 1 produced; pair 3 overlaps it.
        let a = apply(
            "fn old() {}",
            &[
                pair("old", "new_name"),
                pair("new_name()", "renamed(x)"),
                pair("d(x) {}", "d(x) { x }"),
            ],
        )
        .unwrap();
        assert_eq!(a.text, "fn renamed(x) { x }");
    }

    #[test]
    fn a_missing_pair_changes_nothing_and_shows_nearby_text() {
        let text = "line one\n<div class=\"hero\">\n  <h1>Hi</h1>\n</div>\nend\n";
        let e = apply(
            text,
            &[
                pair("one", "1"),
                pair("<div class=\"hero\" id=\"x\">\n", ""),
            ],
        )
        .unwrap_err();
        assert!(e.got.starts_with("pair 2 of 2"), "{}", e.got);
        assert!(e.got.ends_with("matched 0 times"), "{}", e.got);
        assert!(e.detail.contains("most similar is line 2"), "{}", e.detail);
        // Shown from the file as it is, which pair 1 did not touch.
        assert!(
            e.detail
                .contains("1\tline one\n2\t<div class=\"hero\">\n3\t  <h1>Hi</h1>"),
            "{}",
            e.detail
        );
        assert!(!e.detail.contains("pairs 1-1"), "{}", e.detail);
    }

    #[test]
    fn a_pair_aimed_at_an_earlier_pairs_text_is_shown_in_that_text() {
        let e = apply(
            "let a = 1;\n",
            &[pair("a = 1", "b = 2"), pair("let b = 2;\nlet c", "")],
        )
        .unwrap_err();
        assert!(e.detail.contains("1\tlet b = 2;"), "{}", e.detail);
        assert!(e.detail.contains("after pairs 1-1"), "{}", e.detail);
        let e = apply("abc\n", &[pair("zzzzzzzz", "")]).unwrap_err();
        assert!(
            e.detail.contains("nor any line close to it"),
            "{}",
            e.detail
        );
    }

    #[test]
    fn an_ambiguous_pair_names_its_lines() {
        let e = apply("x\ny\nx\n", &[pair("x", "z")]).unwrap_err();
        assert_eq!(e.got, "find (\"x\") matched 2 times, expected 1");
        assert!(e.detail.contains("line(s) 1, 3"), "{}", e.detail);
        assert!(e.detail.contains("\"all\": true"));
    }

    #[test]
    fn all_replaces_every_match_but_needs_one() {
        let mut p = pair("x", "z");
        p.all = true;
        let a = apply("x x x", std::slice::from_ref(&p)).unwrap();
        assert_eq!(
            a,
            Applied {
                text: "z z z".into(),
                replacements: 3
            }
        );
        assert!(apply("y", &[p]).is_err());
    }

    #[test]
    fn tolerates_lf_find_in_crlf_text() {
        let a = apply("a\r\nb\r\nc\r\n", &[pair("a\nb", "A\nB")]).unwrap();
        assert_eq!(a.text, "A\r\nB\r\nc\r\n");
    }

    #[test]
    fn empty_find_fails() {
        assert!(
            apply("abc", &[pair("", "x")])
                .unwrap_err()
                .got
                .contains("empty")
        );
    }

    #[test]
    fn large_write_reports_how_much_changed() {
        let old: String = (0..1000)
            .map(|i| format!("<p>paragraph {i}</p>\n"))
            .collect();
        assert!(old.len() > LARGE_WRITE_BYTES);
        let new = old.replace("<p>paragraph 7</p>", "<p>changed</p>");
        let (size, advice) = large_write("index.html", &old, &new).unwrap();
        assert_eq!(size, format!("rewrote {}, 99% unchanged", kb(new.len())));
        let advice = advice.unwrap();
        assert!(advice.contains("index.html in full"), "{advice}");
        assert!(advice.contains("99% of it was unchanged"), "{advice}");
        // A genuine rewrite gets the numbers but no advice.
        let fresh: String = (0..1000).map(|i| format!("<li>{i}</li>\n")).collect();
        let (size, advice) = large_write("index.html", &old, &fresh).unwrap();
        assert!(size.ends_with(", 0% unchanged"), "{size}");
        assert!(advice.is_none());
        // Small files are left alone.
        assert!(large_write("a.txt", "x\n", "y\n").is_none());
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(kb(45 * 1024 + 100), "45 KB");
        assert_eq!(kb(9 * 1024 + 512), "9.5 KB");
    }
}
