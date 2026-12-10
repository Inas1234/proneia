//! HTTP GET with a size cap, and turning the body into text for the model.

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Url;
use reqwest::header::CONTENT_TYPE;

use crate::html;

/// A response as received (body possibly cut at the cap).
#[derive(Debug, Clone)]
pub struct Fetched {
    pub requested: Url,
    pub final_url: Url,
    pub status: u16,
    pub reason: String,
    /// The `Content-Type` header, if any.
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    /// The body was longer than the cap and was cut.
    pub cut: bool,
}

/// What the body was, after conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Html,
    Json,
    Text,
}

impl Kind {
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Html => "md",
            Kind::Json => "json",
            Kind::Text => "txt",
        }
    }
}

/// The readable form of a response.
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    pub kind: Kind,
    pub title: Option<String>,
    pub text: String,
}

/// Parse what the model wrote as a URL: `http(s)://...`, or a bare host
/// like `docs.rs/serde` (taken as https). Other schemes are refused.
pub fn parse_url(raw: &str) -> Result<Url> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("`url` is empty");
    }
    let url = match Url::parse(raw) {
        Ok(u) => u,
        Err(url::ParseError::RelativeUrlWithoutBase) => Url::parse(&format!("https://{raw}"))
            .with_context(|| format!("`{raw}` is not a URL"))?,
        Err(e) => return Err(anyhow!("`{raw}` is not a URL: {e}")),
    };
    match url.scheme() {
        "http" | "https" => Ok(url),
        s => bail!("only http and https URLs can be fetched, not `{s}:`"),
    }
}

/// GET `url`, following redirects (the client's policy), reading at most
/// `max_bytes` of the body.
pub async fn get(client: &reqwest::Client, url: Url, max_bytes: usize) -> Result<Fetched> {
    let mut resp = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| describe(&url, e))?;
    let status = resp.status();
    let final_url = resp.url().clone();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut body = Vec::new();
    let mut cut = false;
    while let Some(chunk) = resp.chunk().await.map_err(|e| describe(&final_url, e))? {
        let room = max_bytes.saturating_sub(body.len());
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            cut = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Fetched {
        requested: url,
        final_url,
        status: status.as_u16(),
        reason: status.canonical_reason().unwrap_or("").to_owned(),
        content_type,
        body,
        cut,
    })
}

/// A transport error in words the model can act on.
fn describe(url: &Url, e: reqwest::Error) -> anyhow::Error {
    let host = url.host_str().unwrap_or("the host");
    if e.is_timeout() {
        anyhow!("{url} timed out")
    } else if e.is_redirect() {
        anyhow!("{url} redirected too many times")
    } else if e.is_connect() {
        anyhow!("could not connect to {host}: {}", root_cause(&e))
    } else {
        anyhow!("fetching {url} failed: {}", root_cause(&e))
    }
}

fn root_cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

/// Convert a response to text. HTTP errors and binary bodies are errors;
/// `selector` applies to HTML only.
pub fn to_doc(f: &Fetched, selector: Option<&str>) -> Result<Doc> {
    let mime = f
        .content_type
        .as_deref()
        .map(|c| {
            c.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let kind = match mime.as_deref() {
        Some("text/html" | "application/xhtml+xml") => Kind::Html,
        Some(m) if m == "application/json" || m.ends_with("+json") => Kind::Json,
        Some(m) if is_text_mime(m) => Kind::Text,
        Some(m) if m != "application/octet-stream" => {
            if f.status >= 400 {
                bail!("HTTP {} {} from {}", f.status, f.reason, f.final_url);
            }
            bail!(
                "{} is {m} ({} bytes), not text; fetch reads HTML, JSON and text",
                f.final_url,
                f.body.len()
            );
        }
        _ => sniff(&f.body).ok_or_else(|| {
            anyhow!(
                "{} is binary ({} bytes), not text; fetch reads HTML, JSON and text",
                f.final_url,
                f.body.len()
            )
        })?,
    };
    let text = decode(&f.body, f.content_type.as_deref(), kind == Kind::Html);
    if f.status >= 400 {
        let excerpt = match kind {
            Kind::Html => html::to_markdown(&text, Some(&f.final_url), None)
                .map(|p| p.markdown)
                .unwrap_or_default(),
            _ => text.clone(),
        };
        let excerpt: Vec<&str> = excerpt
            .lines()
            .filter(|l| !l.trim().is_empty())
            .take(15)
            .collect();
        let mut msg = format!("HTTP {} {} from {}", f.status, f.reason, f.final_url);
        if !excerpt.is_empty() {
            msg.push_str(":\n");
            msg.push_str(&excerpt.join("\n"));
        }
        bail!(msg);
    }
    if selector.is_some_and(|s| !s.trim().is_empty()) && kind != Kind::Html {
        bail!(
            "`selector` applies to HTML pages; {} is {}",
            f.final_url,
            mime.as_deref().unwrap_or("not HTML")
        );
    }
    Ok(match kind {
        Kind::Html => {
            let page =
                html::to_markdown(&text, Some(&f.final_url), selector).map_err(|e| anyhow!(e))?;
            Doc {
                kind,
                title: page.title,
                text: page.markdown,
            }
        }
        Kind::Json => Doc {
            kind,
            title: None,
            text: pretty_json(&text).unwrap_or(text),
        },
        Kind::Text => Doc {
            kind,
            title: None,
            text,
        },
    })
}

fn is_text_mime(m: &str) -> bool {
    m.starts_with("text/")
        || m.ends_with("+xml")
        || matches!(
            m,
            "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/x-sh"
                | "application/toml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/graphql"
                | "application/sql"
        )
}

/// Guess the kind of a body with no useful `Content-Type`.
fn sniff(body: &[u8]) -> Option<Kind> {
    let head = &body[..body.len().min(1024)];
    if head.contains(&0) {
        return None;
    }
    let start = String::from_utf8_lossy(head)
        .trim_start()
        .to_ascii_lowercase();
    if start.starts_with("<!doctype html") || start.starts_with("<html") {
        return Some(Kind::Html);
    }
    if (start.starts_with('{') || start.starts_with('['))
        && serde_json::from_slice::<serde::de::IgnoredAny>(body).is_ok()
    {
        return Some(Kind::Json);
    }
    Some(Kind::Text)
}

/// Decode with the charset from the header, else (HTML) from a `<meta>`,
/// else UTF-8 (lossy). A BOM wins over both.
pub fn decode(body: &[u8], content_type: Option<&str>, html: bool) -> String {
    let label = content_type
        .and_then(charset_param)
        .or_else(|| if html { meta_charset(body) } else { None });
    let enc = label
        .and_then(|l| encoding_rs::Encoding::for_label(l.trim().as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = enc.decode(body);
    text.into_owned()
}

fn charset_param(ct: &str) -> Option<String> {
    ct.split(';').skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| v.trim().trim_matches('"').to_owned())
    })
}

fn meta_charset(body: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
    let at = head.find("charset=")? + "charset=".len();
    let rest = head[at..].trim_start_matches(['"', '\'']);
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    Some(rest[..end].to_owned()).filter(|s| !s.is_empty())
}

/// Arrays of scalars up to this long stay on one line.
const INLINE_ARRAY_CHARS: usize = 400;

/// The index of the `]` closing the array at `start` when it holds only
/// scalars (no objects or arrays).
fn scalar_array_end(chars: &[char], start: usize) -> Option<usize> {
    let (mut in_str, mut esc) = (false, false);
    for (j, &c) in chars.iter().enumerate().skip(start + 1) {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => return None,
            ']' => return Some(j),
            _ => {}
        }
    }
    None
}

/// Indent one-line (minified) JSON, keeping key order. Multi-line JSON is
/// returned as is; invalid JSON gives `None`.
pub fn pretty_json(s: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(s).ok()?;
    let t = s.trim();
    if t.lines().count() > 1 {
        return Some(t.to_owned());
    }
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::with_capacity(t.len() * 2);
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '[' if scalar_array_end(&chars, i).is_some_and(|end| end - i <= INLINE_ARRAY_CHARS) => {
                // A short list of numbers or strings stays on one line.
                let end = scalar_array_end(&chars, i).unwrap_or(i);
                let (mut s_in, mut s_esc) = (false, false);
                for &d in &chars[i..=end] {
                    if s_in {
                        out.push(d);
                        if s_esc {
                            s_esc = false;
                        } else if d == '\\' {
                            s_esc = true;
                        } else if d == '"' {
                            s_in = false;
                        }
                        continue;
                    }
                    match d {
                        '"' => {
                            s_in = true;
                            out.push(d);
                        }
                        ',' => out.push_str(", "),
                        d if d.is_whitespace() => {}
                        d => out.push(d),
                    }
                }
                i = end + 1;
                continue;
            }
            '{' | '[' => {
                let close = if c == '{' { '}' } else { ']' };
                let next = chars[i + 1..]
                    .iter()
                    .position(|c| !c.is_whitespace())
                    .map(|p| i + 1 + p);
                if next.is_some_and(|n| chars[n] == close) {
                    out.push(c);
                    out.push(close);
                    i = next.unwrap_or(i) + 1;
                    continue;
                }
                out.push(c);
                depth += 1;
                newline(&mut out, depth);
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
        i += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetched(ct: Option<&str>, status: u16, body: &[u8]) -> Fetched {
        let u = Url::parse("https://example.com/x").unwrap();
        Fetched {
            requested: u.clone(),
            final_url: u,
            status,
            reason: "Not Found".into(),
            content_type: ct.map(str::to_owned),
            body: body.to_vec(),
            cut: false,
        }
    }

    #[test]
    fn urls_default_to_https_and_other_schemes_are_refused() {
        assert_eq!(
            parse_url("docs.rs/serde").unwrap().as_str(),
            "https://docs.rs/serde"
        );
        assert_eq!(
            parse_url(" http://a.b/c ").unwrap().as_str(),
            "http://a.b/c"
        );
        assert_eq!(
            parse_url("file:///etc/passwd").unwrap_err().to_string(),
            "only http and https URLs can be fetched, not `file:`"
        );
        assert!(parse_url("").is_err());
    }

    #[test]
    fn json_is_indented_in_order_and_text_passes_through() {
        let d = to_doc(
            &fetched(
                Some("application/json; charset=utf-8"),
                200,
                br#"{"z":1,"a":[],"b":{"c":"x,{y}"},"d":[1,2]}"#,
            ),
            None,
        )
        .unwrap();
        assert_eq!(d.kind, Kind::Json);
        assert_eq!(
            d.text,
            "{\n  \"z\": 1,\n  \"a\": [],\n  \"b\": {\n    \"c\": \"x,{y}\"\n  },\n  \"d\": [1, 2]\n}"
        );
        // Scalar arrays stay inline (strings with brackets and commas too);
        // arrays of objects, and long ones, get a line per item.
        let long = format!("[{}]", vec!["12345678"; 60].join(","));
        let src = format!(r#"{{"tags":["a,]","b\"["],"objs":[{{"k":1}}],"long":{long}}}"#);
        let text = pretty_json(&src).unwrap();
        assert!(text.starts_with("{\n  \"tags\": [\"a,]\", \"b\\\"[\"],\n  \"objs\": [\n    {\n      \"k\": 1\n    }\n  ],\n  \"long\": [\n    12345678,\n"), "{text}");
        let d = to_doc(
            &fetched(Some("text/plain"), 200, b"  keep   <b>as</b> is\n"),
            None,
        )
        .unwrap();
        assert_eq!(
            (d.kind, d.text.as_str()),
            (Kind::Text, "  keep   <b>as</b> is\n")
        );
        // No content type: sniffed.
        assert_eq!(
            to_doc(&fetched(None, 200, b"[1]"), None).unwrap().kind,
            Kind::Json
        );
        assert_eq!(
            to_doc(&fetched(None, 200, b"<!DOCTYPE html><p>x</p>"), None)
                .unwrap()
                .text,
            "x"
        );
    }

    #[test]
    fn binary_errors_and_selector_needs_html() {
        let e = to_doc(&fetched(Some("image/png"), 200, b"\x89PNG"), None).unwrap_err();
        assert_eq!(
            e.to_string(),
            "https://example.com/x is image/png (4 bytes), not text; fetch reads HTML, JSON and text"
        );
        let e = to_doc(&fetched(None, 200, b"a\0b"), None).unwrap_err();
        assert!(e.to_string().contains("is binary (3 bytes)"), "{e}");
        let e = to_doc(&fetched(Some("text/plain"), 200, b"x"), Some("main")).unwrap_err();
        assert_eq!(
            e.to_string(),
            "`selector` applies to HTML pages; https://example.com/x is text/plain"
        );
    }

    #[test]
    fn http_errors_carry_an_excerpt() {
        let e = to_doc(
            &fetched(
                Some("text/html"),
                404,
                b"<html><body><script>x</script><h1>Page not found</h1></body></html>",
            ),
            None,
        )
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "HTTP 404 Not Found from https://example.com/x:\n# Page not found"
        );
    }

    #[test]
    fn decodes_declared_charsets() {
        // "café" in Latin-1.
        let latin = b"caf\xe9";
        assert_eq!(
            decode(latin, Some("text/plain; charset=ISO-8859-1"), false),
            "café"
        );
        let page = b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>";
        assert!(decode(page, Some("text/html"), true).contains("café"));
        assert_eq!(decode("ok ✓".as_bytes(), None, false), "ok ✓");
    }
}
