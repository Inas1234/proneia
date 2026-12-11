//! HTML to readable markdown for the model.
//!
//! The page is parsed with a real HTML parser. The content root is the
//! page's `main` (or its only `article`), else `body`, or what a CSS
//! `selector` picks. Scripts, styles, navigation, forms controls and hidden
//! elements are dropped; site chrome (`header`, `footer`, `aside`) is dropped
//! outside `main`/`article`. Headings, paragraphs, lists, code blocks,
//! tables, quotes and links (made absolute) are kept as markdown.

use std::sync::LazyLock;

use reqwest::Url;
use scraper::{ElementRef, Html, Node, Selector};

/// A converted page.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub title: Option<String>,
    pub markdown: String,
}

/// Elements whose content never reaches the model.
const DROP: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "canvas", "iframe", "object", "embed", "nav",
    "button", "select", "input", "textarea", "option", "dialog", "head", "link", "meta", "audio",
    "video", "map", "img", "picture", "source", "track", "math",
];

/// Site chrome: dropped unless inside `main`/`article` or a picked selector.
const CHROME: &[&str] = &["header", "footer", "aside"];

/// ARIA roles of boilerplate.
const DROP_ROLES: &[&str] = &[
    "navigation",
    "banner",
    "contentinfo",
    "search",
    "menu",
    "menubar",
    "dialog",
    "alertdialog",
    "tooltip",
];

/// Whole class or id tokens of boilerplate and heading anchors.
const DROP_TOKENS: &[&str] = &[
    "sidebar",
    "breadcrumb",
    "breadcrumbs",
    "cookie",
    "cookies",
    "cookie-banner",
    "cookie-consent",
    "skip-link",
    "skip-to-content",
    "sr-only",
    "visually-hidden",
    "screen-reader-text",
    "navbar",
    "site-header",
    "site-footer",
    "headerlink",
    "header-anchor",
    "heading-anchor",
    "anchor-link",
    "hash-link",
    "newsletter",
    "advertisement",
];

const BLOCK: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "body",
    "caption",
    "center",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "html",
    "legend",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "ul",
];

fn sel(s: &str) -> Selector {
    // Only called with the literals below, which parse.
    Selector::parse(s).unwrap_or_else(|_| unreachable!("bad built-in selector {s}"))
}

static MAIN: LazyLock<Selector> = LazyLock::new(|| sel("main, [role=main]"));
static ARTICLE: LazyLock<Selector> = LazyLock::new(|| sel("article"));
static BODY: LazyLock<Selector> = LazyLock::new(|| sel("body"));
static TITLE: LazyLock<Selector> = LazyLock::new(|| sel("title"));
static HEADINGS: LazyLock<Selector> = LazyLock::new(|| sel("h1, h2, h3"));

/// Convert a whole HTML document. `base` makes links absolute. With a
/// `selector`, only the matching elements are kept; an invalid selector or
/// one that matches nothing is an error (which lists the page's headings).
pub fn to_markdown(html: &str, base: Option<&Url>, selector: Option<&str>) -> Result<Page, String> {
    let doc = Html::parse_document(html);
    let title = doc
        .select(&TITLE)
        .next()
        .map(|t| collapse(&t.text().collect::<String>()))
        .filter(|t| !t.is_empty());
    let cx = Cx {
        base: base.cloned(),
        keep_chrome: selector.is_some(),
    };
    let markdown = match selector.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            let picked = Selector::parse(s).map_err(|e| format!("invalid selector `{s}`: {e}"))?;
            let parts: Vec<String> = doc
                .select(&picked)
                .map(|el| cx.render(el))
                .filter(|m| !m.is_empty())
                .collect();
            if parts.is_empty() {
                let heads: Vec<String> = doc
                    .select(&HEADINGS)
                    .map(|h| collapse(&h.text().collect::<String>()))
                    .filter(|h| !h.is_empty())
                    .take(15)
                    .collect();
                let hint = if heads.is_empty() {
                    String::new()
                } else {
                    format!("; headings on the page: {}", heads.join(" | "))
                };
                return Err(format!("selector `{s}` matched no text{hint}"));
            }
            parts.join("\n\n")
        }
        None => cx.render(content_root(&doc)),
    };
    Ok(Page { title, markdown })
}

/// `main` when it holds a fair share of the text (or the only `article`
/// in it, when that holds most of `main`'s, like a repository's README),
/// else the only `article`, else `body`.
fn content_root(doc: &Html) -> ElementRef<'_> {
    let body = doc
        .select(&BODY)
        .next()
        .unwrap_or_else(|| doc.root_element());
    let body_len = text_len(body);
    if let Some(m) = doc.select(&MAIN).find(|m| {
        let n = text_len(*m);
        n > 0 && (n * 4 >= body_len || n > 2000)
    }) {
        return only_article(m.select(&ARTICLE))
            .filter(|a| text_len(*a) * 2 >= text_len(m))
            .unwrap_or(m);
    }
    only_article(doc.select(&ARTICLE)).unwrap_or(body)
}

/// The one `article` among `found`, if exactly one has text.
fn only_article<'a>(mut found: impl Iterator<Item = ElementRef<'a>>) -> Option<ElementRef<'a>> {
    match (found.next(), found.next()) {
        (Some(a), None) if text_len(a) > 0 => Some(a),
        _ => None,
    }
}

/// Visible text length: script, style and template content do not count
/// (pages embed large JSON payloads in scripts).
fn text_len(el: ElementRef<'_>) -> usize {
    const INVISIBLE: &[&str] = &["script", "style", "template", "noscript", "svg"];
    el.descendants()
        .filter_map(|n| n.value().as_text().map(|t| (n, t)))
        .filter(|(n, _)| {
            !n.ancestors()
                .filter_map(ElementRef::wrap)
                .any(|a| INVISIBLE.contains(&a.value().name()))
        })
        .map(|(_, t)| t.trim().len())
        .sum()
}

/// Collapse whitespace runs to one space and trim.
pub fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Cx {
    base: Option<Url>,
    keep_chrome: bool,
}

impl Cx {
    fn render(&self, root: ElementRef<'_>) -> String {
        let mut md = Md::new(self);
        // The root itself may be a block that needs its own handling (a
        // selected `table` or `pre`), so render it as an element.
        md.element(root, true);
        md.finish("\n\n")
    }

    fn skip(&self, el: ElementRef<'_>) -> bool {
        let e = el.value();
        let name = e.name();
        if DROP.contains(&name) {
            return true;
        }
        if e.attr("hidden").is_some()
            || e.attr("aria-hidden")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        {
            return true;
        }
        if let Some(style) = e.attr("style") {
            let s: String = style
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            if s.contains("display:none") || s.contains("visibility:hidden") {
                return true;
            }
        }
        let role = e.attr("role").unwrap_or("").to_ascii_lowercase();
        if DROP_ROLES.contains(&role.as_str()) {
            return true;
        }
        let token_hit = |v: &str| {
            v.split_whitespace()
                .any(|t| DROP_TOKENS.contains(&t.to_ascii_lowercase().as_str()))
        };
        if e.attr("class").is_some_and(token_hit) || e.attr("id").is_some_and(token_hit) {
            return true;
        }
        if (CHROME.contains(&name) || role == "complementary")
            && !self.keep_chrome
            && !in_content(el)
        {
            return true;
        }
        false
    }

    /// The absolute target of a link worth showing, or `None` (same-page
    /// anchors, `javascript:`, no `href`).
    fn href(&self, el: ElementRef<'_>) -> Option<String> {
        let h = el.value().attr("href")?.trim();
        if h.is_empty() || h.starts_with('#') || h.to_ascii_lowercase().starts_with("javascript:") {
            return None;
        }
        match &self.base {
            Some(b) => b.join(h).ok().map(|u| u.to_string()),
            None => Some(h.to_owned()),
        }
    }

    /// Inline markdown of an element's content, whitespace not yet
    /// collapsed (edge spaces matter to the caller).
    fn inline(&self, el: ElementRef<'_>) -> String {
        let name = el.value().name();
        match name {
            "br" => " ".into(),
            "code" | "kbd" | "samp" | "tt" => {
                let raw: String = el.text().collect();
                let fence = if raw.contains('`') { "``" } else { "`" };
                let pad = if raw.contains('`') { " " } else { "" };
                wrap(&raw, &format!("{fence}{pad}"), &format!("{pad}{fence}"))
            }
            "a" => {
                let text = self.inline_children(el);
                match self.href(el) {
                    Some(u) => wrap(&text, "[", &format!("]({u})")),
                    // A bare same-page anchor like `¶` or `#` is noise.
                    None if !collapse(&text).chars().any(char::is_alphanumeric) => String::new(),
                    None => text,
                }
            }
            "strong" | "b" => wrap(&self.inline_children(el), "**", "**"),
            "em" | "i" => wrap(&self.inline_children(el), "*", "*"),
            _ => {
                let s = self.inline_children(el);
                if BLOCK.contains(&name) {
                    format!(" {s} ")
                } else {
                    s
                }
            }
        }
    }

    fn inline_children(&self, el: ElementRef<'_>) -> String {
        let mut s = String::new();
        for child in el.children() {
            match child.value() {
                Node::Text(t) => s.push_str(t),
                Node::Element(_) => {
                    if let Some(c) = ElementRef::wrap(child)
                        && !self.skip(c)
                    {
                        s.push_str(&self.inline(c));
                    }
                }
                _ => {}
            }
        }
        s
    }

    fn inline_text(&self, el: ElementRef<'_>) -> String {
        collapse(&self.inline_children(el))
    }
}

/// Inside `main`/`article` (the element itself counts).
fn in_content(el: ElementRef<'_>) -> bool {
    std::iter::once(*el)
        .chain(el.ancestors())
        .filter_map(ElementRef::wrap)
        .any(|a| {
            matches!(a.value().name(), "main" | "article") || a.value().attr("role") == Some("main")
        })
}

fn has_block_descendant(el: ElementRef<'_>) -> bool {
    el.descendants()
        .filter_map(ElementRef::wrap)
        .skip(1)
        .any(|d| BLOCK.contains(&d.value().name()))
}

/// `l + collapsed + r`, keeping one space for edge whitespace.
fn wrap(raw: &str, l: &str, r: &str) -> String {
    let core = collapse(raw);
    let ws = raw.chars().any(char::is_whitespace);
    if core.is_empty() {
        return if ws { " ".into() } else { String::new() };
    }
    let lead = if raw.starts_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    let trail = if raw.ends_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    format!("{lead}{l}{core}{r}{trail}")
}

/// Accumulates markdown blocks and the current inline line.
struct Md<'c> {
    cx: &'c Cx,
    blocks: Vec<String>,
    line: String,
    space: bool,
}

impl<'c> Md<'c> {
    fn new(cx: &'c Cx) -> Self {
        Self {
            cx,
            blocks: Vec::new(),
            line: String::new(),
            space: false,
        }
    }

    /// Flowing text: whitespace runs become one space.
    fn text(&mut self, s: &str) {
        for c in s.chars() {
            if c.is_whitespace() {
                self.space = true;
                continue;
            }
            if self.space && !self.line.is_empty() && !self.line.ends_with('\n') {
                self.line.push(' ');
            }
            self.space = false;
            self.line.push(c);
        }
    }

    fn br(&mut self) {
        if !self.line.is_empty() && !self.line.ends_with('\n') {
            self.line.push('\n');
        }
        self.space = false;
    }

    fn flush(&mut self) {
        let block: Vec<&str> = self
            .line
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !block.is_empty() {
            self.blocks.push(block.join("\n"));
        }
        self.line.clear();
        self.space = false;
    }

    fn push_block(&mut self, b: String) {
        self.flush();
        if !b.trim().is_empty() {
            self.blocks.push(b);
        }
    }

    fn finish(mut self, sep: &str) -> String {
        self.flush();
        self.blocks.join(sep)
    }

    /// A child renderer for list items, quotes and definitions.
    fn sub(&self, el: ElementRef<'_>, sep: &str) -> String {
        let mut md = Md::new(self.cx);
        md.children(el);
        md.finish(sep)
    }

    fn children(&mut self, el: ElementRef<'_>) {
        for child in el.children() {
            match child.value() {
                Node::Text(t) => self.text(t),
                Node::Element(_) => {
                    if let Some(c) = ElementRef::wrap(child) {
                        self.element(c, false);
                    }
                }
                _ => {}
            }
        }
    }

    fn element(&mut self, el: ElementRef<'_>, is_root: bool) {
        if !is_root && self.cx.skip(el) {
            return;
        }
        let name = el.value().name();
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = name[1..].parse::<usize>().unwrap_or(1);
                let t = self.cx.inline_text(el);
                if !t.is_empty() {
                    self.push_block(format!("{} {t}", "#".repeat(level)));
                }
            }
            "pre" => self.push_block(code_block(self.cx, el)),
            "ul" | "ol" => {
                let l = self.list(el, name == "ol");
                self.push_block(l);
            }
            "blockquote" => {
                let inner = self.sub(el, "\n\n");
                let q: Vec<String> = inner
                    .lines()
                    .map(|l| {
                        if l.is_empty() {
                            ">".to_owned()
                        } else {
                            format!("> {l}")
                        }
                    })
                    .collect();
                self.push_block(q.join("\n"));
            }
            "table" => self.table(el),
            "hr" => self.push_block("---".into()),
            "br" => self.br(),
            "dt" | "summary" => {
                let t = self.cx.inline_text(el);
                if !t.is_empty() {
                    self.push_block(format!("**{t}**"));
                }
            }
            "dd" => {
                let inner = self.sub(el, "\n");
                self.push_block(indent(&inner, "  ", "  "));
            }
            "a" | "strong" | "b" | "em" | "i" | "code" | "kbd" | "samp" | "tt"
                if !has_block_descendant(el) =>
            {
                let s = self.cx.inline(el);
                self.text(&s);
            }
            _ if BLOCK.contains(&name) => {
                self.flush();
                self.children(el);
                self.flush();
            }
            _ => self.children(el),
        }
    }

    fn list(&self, el: ElementRef<'_>, ordered: bool) -> String {
        let mut n: i64 = el
            .value()
            .attr("start")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(1);
        let mut items: Vec<String> = Vec::new();
        for c in el.children().filter_map(ElementRef::wrap) {
            if self.cx.skip(c) {
                continue;
            }
            let cname = c.value().name();
            if cname == "ul" || cname == "ol" {
                // A list nested without its `li` belongs to the item before.
                let nested = self.list(c, cname == "ol");
                if !nested.is_empty() {
                    items.push(indent(&nested, "  ", "  "));
                }
                continue;
            }
            let body = self.sub(c, "\n");
            if body.trim().is_empty() {
                continue;
            }
            let marker = if ordered {
                format!("{n}. ")
            } else {
                "- ".to_owned()
            };
            n += 1;
            let pad = " ".repeat(marker.len());
            items.push(indent(&body, &marker, &pad));
        }
        items.join("\n")
    }

    fn table(&mut self, el: ElementRef<'_>) {
        let nested = el
            .descendants()
            .filter_map(ElementRef::wrap)
            .skip(1)
            .any(|d| d.value().name() == "table");
        let rows: Vec<Vec<String>> = if nested {
            Vec::new()
        } else {
            el.descendants()
                .filter_map(ElementRef::wrap)
                .filter(|r| {
                    r.value().name() == "tr" && nearest_table(*r).is_some_and(|t| t.id() == el.id())
                })
                .filter(|r| !self.cx.skip(*r))
                .map(|r| {
                    r.children()
                        .filter_map(ElementRef::wrap)
                        .filter(|c| matches!(c.value().name(), "td" | "th") && !self.cx.skip(*c))
                        .map(|c| self.cx.inline_text(c).replace('|', "\\|"))
                        .collect::<Vec<_>>()
                })
                .filter(|r: &Vec<String>| r.iter().any(|c| !c.is_empty()))
                .collect()
        };
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let layout = nested || cols < 2 || rows.iter().flatten().any(|c| c.chars().count() > 400);
        if layout {
            // A layout table, or one too odd for markdown: plain blocks (a
            // data table nested inside still renders as a table).
            self.flush();
            self.children(el);
            self.flush();
            return;
        }
        let row = |r: &Vec<String>| {
            let mut cells = r.clone();
            cells.resize(cols, String::new());
            format!("| {} |", cells.join(" | "))
        };
        let mut out: Vec<String> = Vec::new();
        out.push(row(&rows[0]));
        out.push(format!("|{}", " --- |".repeat(cols)));
        out.extend(rows[1..].iter().map(row));
        self.push_block(out.join("\n"));
    }
}

fn nearest_table(el: ElementRef<'_>) -> Option<ElementRef<'_>> {
    el.ancestors()
        .filter_map(ElementRef::wrap)
        .find(|a| a.value().name() == "table")
}

/// `first` before the first line, `rest` before the others (blank lines stay blank).
fn indent(s: &str, first: &str, rest: &str) -> String {
    s.lines()
        .enumerate()
        .map(|(i, l)| {
            if i == 0 {
                format!("{first}{l}")
            } else if l.is_empty() {
                String::new()
            } else {
                format!("{rest}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A fenced code block with the language from `language-x` / `lang-x`
/// classes or `data-lang`, when the page names one.
fn code_block(cx: &Cx, pre: ElementRef<'_>) -> String {
    let mut raw = String::new();
    pre_text(cx, pre, &mut raw);
    let raw = raw.replace("\r\n", "\n");
    let body = raw.trim_start_matches('\n').trim_end();
    if body.is_empty() {
        return String::new();
    }
    let mut longest = 0;
    let mut run = 0;
    for c in body.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest.max(2) + 1);
    format!(
        "{fence}{}\n{body}\n{fence}",
        code_lang(pre).unwrap_or_default()
    )
}

fn pre_text(cx: &Cx, el: ElementRef<'_>, out: &mut String) {
    for child in el.children() {
        match child.value() {
            Node::Text(t) => out.push_str(t),
            Node::Element(e) if e.name() == "br" => out.push('\n'),
            Node::Element(_) => {
                if let Some(c) = ElementRef::wrap(child)
                    && !cx.skip(c)
                {
                    pre_text(cx, c, out);
                }
            }
            _ => {}
        }
    }
}

fn code_lang(pre: ElementRef<'_>) -> Option<String> {
    let code = pre
        .descendants()
        .filter_map(ElementRef::wrap)
        .find(|d| d.value().name() == "code");
    let parent = pre.parent().and_then(ElementRef::wrap);
    for el in [Some(pre), code, parent].into_iter().flatten() {
        let e = el.value();
        if let Some(l) = e.attr("data-lang").or_else(|| e.attr("data-language")) {
            return Some(l.trim().to_owned()).filter(|l| is_lang(l));
        }
        for class in e.classes() {
            for prefix in ["language-", "lang-", "highlight-source-"] {
                if let Some(l) = class.strip_prefix(prefix)
                    && is_lang(l)
                {
                    return Some(l.to_owned());
                }
            }
        }
    }
    None
}

fn is_lang(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 20
        && l.chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-#_.".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(html: &str) -> String {
        let base = Url::parse("https://example.com/docs/guide/").unwrap();
        to_markdown(html, Some(&base), None).unwrap().markdown
    }

    #[test]
    fn drops_scripts_styles_nav_and_keeps_structure() {
        let html = r#"<!doctype html><html><head><title> My  Page </title><style>body{color:red}</style>
            <script>var x = 1;</script></head><body>
            <nav><a href="/">Home</a> <a href="/about">About</a></nav>
            <header class="site-header">Logo</header>
            <main>
              <h1>Getting <em>started</em></h1>
              <p>Install the   tool with
                 <code>cargo install foo</code> and read the <a href="../api/">API docs</a>.</p>
              <script>track()</script>
              <h2>Usage</h2>
              <p>Line one<br>Line two</p>
            </main>
            <footer>Copyright 2026</footer>
            </body></html>"#;
        let page = to_markdown(
            html,
            Some(&Url::parse("https://example.com/docs/guide/").unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(page.title.as_deref(), Some("My Page"));
        assert_eq!(
            page.markdown,
            "# Getting *started*\n\n\
             Install the tool with `cargo install foo` and read the [API docs](https://example.com/docs/api/).\n\n\
             ## Usage\n\n\
             Line one\nLine two"
        );
    }

    #[test]
    fn code_blocks_keep_whitespace_and_language() {
        let out = md(
            r#"<body><p>Example:</p><pre class="language-rust"><code>fn main() {
    println!("hi");
}
</code></pre>
            <div class="highlight-source-python"><pre><span class="k">def</span> f():
    <span>return</span> 1</pre></div>
            <pre>has ``` inside</pre></body>"#,
        );
        assert_eq!(
            out,
            "Example:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n\
             ```python\ndef f():\n    return 1\n```\n\n\
             ````\nhas ``` inside\n````"
        );
    }

    #[test]
    fn lists_nest_and_number() {
        let out = md(
            r#"<body><ul><li>one</li><li>two<ul><li>inner <b>bold</b></li></ul></li></ul>
            <ol start="3"><li><p>third</p></li><li>fourth</li></ol></body>"#,
        );
        assert_eq!(
            out,
            "- one\n- two\n  - inner **bold**\n\n3. third\n4. fourth"
        );
    }

    #[test]
    fn tables_become_markdown_tables_and_layout_tables_do_not() {
        let out = md(
            r#"<body><table><thead><tr><th>Flag</th><th>Meaning</th></tr></thead>
            <tbody><tr><td><code>-q</code></td><td>quiet | terse</td></tr><tr><td>-v</td></tr></tbody></table>
            <table><tr><td><table><tr><td>a</td><td>b</td></tr></table></td></tr></table></body>"#,
        );
        assert_eq!(
            out,
            "| Flag | Meaning |\n| --- | --- |\n| `-q` | quiet \\| terse |\n| -v |  |\n\n| a | b |\n| --- | --- |"
        );
        // A one-column table is layout, not data.
        assert_eq!(
            md("<body><table><tr><td>only</td></tr><tr><td>cells</td></tr></table></body>"),
            "only\n\ncells"
        );
    }

    #[test]
    fn hidden_and_anchor_noise_is_dropped() {
        let out = md(
            r##"<body><main><h2 id="x">Title<a class="headerlink" href="#x">¶</a></h2>
            <h3 id="y">Other <a href="#y">#</a></h3>
            <p hidden>secret</p><p style="display: none">gone</p><span class="sr-only">Skip</span>
            <div aria-hidden="true">icon</div><p>kept <a href="javascript:void(0)">click</a></p>
            <aside class="note">A callout inside main stays.</aside></main>
            <aside>Sidebar outside main goes.</aside></body>"##,
        );
        assert_eq!(
            out,
            "## Title\n\n### Other\n\nkept click\n\nA callout inside main stays."
        );
    }

    #[test]
    fn picks_the_only_article_when_there_is_no_main() {
        let out = md(
            r#"<body><div class="menu">Menu text that is long enough to matter here</div>
            <article><header><h1>Post</h1></header><p>Body.</p><footer>by me</footer></article></body>"#,
        );
        assert_eq!(out, "# Post\n\nBody.\n\nby me");
    }

    #[test]
    fn prefers_the_article_that_holds_most_of_main() {
        let readme = "Readme text. ".repeat(20);
        let out = md(&format!(
            r#"<body><main><h2>Repository navigation</h2><ul><li><a href="/f">src</a></li></ul>
            <article class="markdown-body"><h1>tokio</h1><p>{readme}</p></article></main></body>"#
        ));
        assert!(out.starts_with("# tokio\n\nReadme text."), "{out}");
        // Script payloads inside main do not count as its text.
        let out = md(&format!(
            r#"<body><main><script type="application/json">{}</script><p>files</p>
            <article><p>{readme}</p></article></main></body>"#,
            "x".repeat(5000)
        ));
        assert_eq!(out, readme.trim());
        // A small article inside main is only part of the page.
        let out = md(&format!(
            r#"<body><main><p>{readme}</p><article><p>aside</p></article></main></body>"#
        ));
        assert!(
            out.starts_with("Readme text.") && out.ends_with("aside"),
            "{out}"
        );
    }

    #[test]
    fn selector_picks_part_of_the_page_and_reports_misses() {
        let html = r#"<body><h1>Top</h1><section id="install"><h2>Install</h2><p>Run it.</p></section>
            <h2>Other</h2></body>"#;
        let page = to_markdown(html, None, Some("#install")).unwrap();
        assert_eq!(page.markdown, "## Install\n\nRun it.");
        let err = to_markdown(html, None, Some("#nope")).unwrap_err();
        assert_eq!(
            err,
            "selector `#nope` matched no text; headings on the page: Top | Install | Other"
        );
        assert!(
            to_markdown(html, None, Some("##"))
                .unwrap_err()
                .starts_with("invalid selector `##`")
        );
    }

    #[test]
    fn quotes_definitions_and_entities() {
        let out = md(
            r#"<body><blockquote><p>Quoted &amp; true</p><p>Second</p></blockquote>
            <dl><dt>term</dt><dd>meaning&nbsp;here</dd></dl><hr><p>a&lt;b&gt;</p></body>"#,
        );
        assert_eq!(
            out,
            "> Quoted & true\n>\n> Second\n\n**term**\n\n  meaning here\n\n---\n\na<b>"
        );
    }

    #[test]
    fn block_inside_link_does_not_collapse_into_one_line() {
        let out = md(
            r#"<body><a href="/x"><h3>Card</h3><p>Text</p></a><p><a href="https://other.org/">abs</a></p></body>"#,
        );
        assert_eq!(out, "### Card\n\nText\n\n[abs](https://other.org/)");
    }
}
