//! Themes, color depth and glyph sets.
//!
//! A theme maps semantic roles (`pass`, `surprise`, `rewind`, ...) to colors.
//! Each role is written once as a hex color, with optional explicit
//! 256-color and 16-color fallbacks; anything not given is derived. Themes
//! load from TOML, so users can write their own (see `docs/design/tui.md`).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use crossterm::style::Color;
use serde::Deserialize;

use crate::style::Style;

/// Semantic roles. Layout code asks for a role, never for a color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Primary text.
    Text,
    /// Secondary text: ids, labels, hints, output tails.
    Muted,
    /// Structure only: rules and separators. Never body text.
    Faint,
    /// Undone or skipped work. Readable but clearly out of play.
    Dim,
    /// The brand accent: prompt, chain ids, running work.
    Accent,
    /// A confirmed prediction: the glow.
    Pass,
    /// The first moments after a check passes.
    PassFlash,
    /// A failed prediction: the flare.
    Surprise,
    /// The first moments after a surprise.
    SurpriseFlash,
    /// Time travel: checkpoints and rollbacks.
    Rewind,
    Warn,
    /// Inline code in assistant prose.
    Code,
    Heading,
    /// Added lines in diffs.
    DiffAdd,
    /// Removed lines in diffs.
    DiffDel,
}

impl Role {
    pub const ALL: [Role; 15] = [
        Role::Text,
        Role::Muted,
        Role::Faint,
        Role::Dim,
        Role::Accent,
        Role::Pass,
        Role::PassFlash,
        Role::Surprise,
        Role::SurpriseFlash,
        Role::Rewind,
        Role::Warn,
        Role::Code,
        Role::Heading,
        Role::DiffAdd,
        Role::DiffDel,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Role::Text => "text",
            Role::Muted => "muted",
            Role::Faint => "faint",
            Role::Dim => "dim",
            Role::Accent => "accent",
            Role::Pass => "pass",
            Role::PassFlash => "pass_flash",
            Role::Surprise => "surprise",
            Role::SurpriseFlash => "surprise_flash",
            Role::Rewind => "rewind",
            Role::Warn => "warn",
            Role::Code => "code",
            Role::Heading => "heading",
            Role::DiffAdd => "diff_add",
            Role::DiffDel => "diff_del",
        }
    }
}

/// How many colors the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColorDepth {
    /// `NO_COLOR` or a dumb terminal: attributes only.
    None,
    Ansi16,
    Ansi256,
    TrueColor,
}

impl ColorDepth {
    /// Detect from the environment. `PRONEIA_COLOR` (`truecolor`, `256`,
    /// `16`, `none`) overrides; `NO_COLOR` (non-empty) disables color.
    pub fn detect() -> ColorDepth {
        Self::detect_from(|k| std::env::var(k).ok())
    }

    pub fn detect_from(env: impl Fn(&str) -> Option<String>) -> ColorDepth {
        if let Some(v) = env("PRONEIA_COLOR")
            && let Some(d) = ColorDepth::parse(&v)
        {
            return d;
        }
        if env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return ColorDepth::None;
        }
        let term = env("TERM").unwrap_or_default();
        if term == "dumb" {
            return ColorDepth::None;
        }
        let colorterm = env("COLORTERM").unwrap_or_default().to_ascii_lowercase();
        if colorterm == "truecolor" || colorterm == "24bit" {
            return ColorDepth::TrueColor;
        }
        if env("WT_SESSION").is_some() {
            return ColorDepth::TrueColor;
        }
        match env("TERM_PROGRAM").as_deref() {
            Some("iTerm.app" | "WezTerm" | "vscode" | "ghostty" | "Hyper" | "Tabby") => {
                return ColorDepth::TrueColor;
            }
            Some("Apple_Terminal") => return ColorDepth::Ansi256,
            _ => {}
        }
        if term.contains("kitty") || term.contains("alacritty") || term.contains("direct") {
            return ColorDepth::TrueColor;
        }
        if term.contains("256") {
            return ColorDepth::Ansi256;
        }
        if cfg!(windows) && term.is_empty() {
            // Windows 10+ consoles take 24-bit color once VT mode is on.
            return ColorDepth::TrueColor;
        }
        ColorDepth::Ansi16
    }

    pub fn parse(s: &str) -> Option<ColorDepth> {
        match s.trim().to_ascii_lowercase().as_str() {
            "truecolor" | "24bit" | "24" | "true" => Some(ColorDepth::TrueColor),
            "256" | "ansi256" => Some(ColorDepth::Ansi256),
            "16" | "ansi" | "ansi16" | "8" => Some(ColorDepth::Ansi16),
            "none" | "no" | "0" | "mono" => Some(ColorDepth::None),
            _ => None,
        }
    }
}

/// Every symbol the UI draws, so terminals without good Unicode fonts can
/// get plain ASCII.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyphs {
    pub mark: &'static str,
    pub prompt: &'static str,
    /// Masking bullet for secret prompts.
    pub mask: &'static str,
    pub pending: &'static str,
    /// Frames for a running step when color cannot animate.
    pub running: &'static [&'static str],
    /// The glyph used when the color itself animates (truecolor).
    pub coal: &'static str,
    pub pass: &'static str,
    pub surprise: &'static str,
    pub observed: &'static str,
    pub skipped: &'static str,
    pub undone: &'static str,
    pub checkpoint: &'static str,
    pub rollback: &'static str,
    pub chain: &'static str,
    pub tail: &'static str,
    pub rule: &'static str,
    pub bullet: &'static str,
    pub quote: &'static str,
    pub ellipsis: &'static str,
    pub arrow: &'static str,
    pub up: &'static str,
    pub down: &'static str,
    pub note: &'static str,
    pub info: &'static str,
    pub warn: &'static str,
    pub error: &'static str,
    pub done: &'static str,
    pub ask: &'static str,
    pub bar_used: &'static str,
    pub bar_saved: &'static str,
    pub select: &'static str,
    pub sep: &'static str,
    pub box_tl: &'static str,
    pub box_tr: &'static str,
    pub box_bl: &'static str,
    pub box_br: &'static str,
    pub box_h: &'static str,
    pub box_v: &'static str,
    /// Vertical line down the left of a block.
    pub spine: &'static str,
    pub spine_end: &'static str,
    pub diff_add: &'static str,
    pub diff_del: &'static str,
}

impl Glyphs {
    pub const UNICODE: Glyphs = Glyphs {
        mark: "▲",
        prompt: "›",
        mask: "•",
        pending: "○",
        running: &["◦", "•", "●", "•"],
        coal: "●",
        pass: "✓",
        surprise: "✗",
        observed: "◆",
        skipped: "–",
        undone: "↩",
        checkpoint: "⟲",
        rollback: "↩",
        chain: "▸",
        tail: "│",
        rule: "─",
        bullet: "•",
        quote: "│",
        ellipsis: "…",
        arrow: "→",
        up: "↑",
        down: "↓",
        note: "✎",
        info: "·",
        warn: "!",
        error: "✗",
        done: "◆",
        ask: "?",
        bar_used: "▰",
        bar_saved: "▱",
        select: "›",
        sep: "·",
        box_tl: "╭",
        box_tr: "╮",
        box_bl: "╰",
        box_br: "╯",
        box_h: "─",
        box_v: "│",
        spine: "│",
        spine_end: "╰",
        diff_add: "+",
        diff_del: "−",
    };

    pub const ASCII: Glyphs = Glyphs {
        mark: "^",
        prompt: ">",
        mask: "*",
        pending: "o",
        running: &["-", "\\", "|", "/"],
        coal: "*",
        pass: "+",
        surprise: "x",
        observed: "=",
        skipped: "-",
        undone: "<",
        checkpoint: "@",
        rollback: "<",
        chain: ">",
        tail: "|",
        rule: "-",
        bullet: "*",
        quote: "|",
        ellipsis: "~",
        arrow: "->",
        up: "^",
        down: "v",
        note: "*",
        info: "-",
        warn: "!",
        error: "x",
        done: "#",
        ask: "?",
        bar_used: "#",
        bar_saved: ".",
        select: ">",
        sep: "|",
        box_tl: "+",
        box_tr: "+",
        box_bl: "+",
        box_br: "+",
        box_h: "-",
        box_v: "|",
        spine: "|",
        spine_end: "`",
        diff_add: "+",
        diff_del: "-",
    };

    /// Unicode unless the config, `PRONEIA_ASCII` or the Linux console say otherwise.
    pub fn detect(config_unicode: bool) -> &'static Glyphs {
        let ascii_env = std::env::var("PRONEIA_ASCII").is_ok_and(|v| !v.is_empty() && v != "0");
        let linux_console = std::env::var("TERM").is_ok_and(|t| t == "linux");
        if !config_unicode || ascii_env || linux_console {
            &Glyphs::ASCII
        } else {
            &Glyphs::UNICODE
        }
    }
}

// ---------------------------------------------------------------------------
// Theme files

/// One role as written in a theme file.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RoleSpec {
    /// `#rrggbb`, used in truecolor terminals and to derive the fallbacks.
    pub fg: Option<String>,
    /// Explicit xterm-256 index.
    pub ansi256: Option<u8>,
    /// Explicit 16-color name: `red`, `bright-yellow`, `default`, ...
    pub ansi: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: bool,
    pub reverse: bool,
}

/// A theme file. Roles left out inherit from `base` (default `starlight`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeSpec {
    pub name: String,
    pub base: Option<String>,
    pub description: Option<String>,
    pub roles: BTreeMap<String, RoleSpec>,
    /// Truecolor frames for the running "coal": the glyph's color breathes.
    pub coal: Vec<String>,
}

impl ThemeSpec {
    pub fn from_toml(src: &str) -> Result<ThemeSpec> {
        let spec: ThemeSpec = toml::from_str(src).context("theme is not valid TOML")?;
        for key in spec.roles.keys() {
            if !Role::ALL.iter().any(|r| r.key() == key) {
                let known: Vec<_> = Role::ALL.iter().map(|r| r.key()).collect();
                bail!("unknown theme role `{key}`; roles are {}", known.join(", "));
            }
        }
        for (key, r) in &spec.roles {
            if let Some(hex) = &r.fg {
                parse_hex(hex).with_context(|| format!("role `{key}`: bad color `{hex}`"))?;
            }
            if let Some(name) = &r.ansi {
                ansi_named(name)
                    .with_context(|| format!("role `{key}`: unknown 16-color name `{name}`"))?;
            }
        }
        for hex in &spec.coal {
            parse_hex(hex).with_context(|| format!("coal: bad color `{hex}`"))?;
        }
        Ok(spec)
    }

    pub fn builtin(name: &str) -> Option<ThemeSpec> {
        let src = match name {
            "starlight" => STARLIGHT_TOML,
            "ember" => EMBER_TOML,
            "ash" => ASH_TOML,
            "mono" => MONO_TOML,
            _ => return None,
        };
        ThemeSpec::from_toml(src).ok()
    }

    /// Layer `self` over its base.
    fn resolve_base(self) -> Result<ThemeSpec> {
        let base_name = self.base.clone().unwrap_or_else(|| DEFAULT_THEME.into());
        if base_name == self.name {
            return Ok(self);
        }
        let mut base = ThemeSpec::builtin(&base_name)
            .with_context(|| format!("unknown base theme `{base_name}`"))?;
        for (k, v) in self.roles {
            base.roles.insert(k, v);
        }
        if !self.coal.is_empty() {
            base.coal = self.coal;
        }
        base.name = self.name;
        base.description = self.description.or(base.description);
        Ok(base)
    }
}

/// The theme used when none is configured.
pub const DEFAULT_THEME: &str = "starlight";

pub const STARLIGHT_TOML: &str = include_str!("../themes/starlight.toml");
pub const EMBER_TOML: &str = include_str!("../themes/ember.toml");
pub const ASH_TOML: &str = include_str!("../themes/ash.toml");
pub const MONO_TOML: &str = include_str!("../themes/mono.toml");

/// A theme resolved for one terminal: styles per role plus glyphs.
#[derive(Debug, Clone)]
pub struct Theme {
    pub name: String,
    pub depth: ColorDepth,
    pub glyphs: &'static Glyphs,
    styles: BTreeMap<Role, Style>,
    coal: Vec<Style>,
}

impl Theme {
    /// `name_or_path` is `starlight`, `ember`, `ash`, `mono` or a path to a `.toml` file.
    pub fn load(name_or_path: &str, depth: ColorDepth, glyphs: &'static Glyphs) -> Result<Theme> {
        let spec = match ThemeSpec::builtin(name_or_path) {
            Some(s) => s,
            None => {
                let path = Path::new(name_or_path);
                let src = std::fs::read_to_string(path).with_context(|| {
                    format!("no built-in theme `{name_or_path}` and no file at that path")
                })?;
                let mut spec = ThemeSpec::from_toml(&src)?;
                if spec.name.is_empty() {
                    spec.name = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                }
                spec
            }
        };
        Theme::from_spec(spec, depth, glyphs)
    }

    pub fn ember() -> Theme {
        Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE)
    }

    pub fn starlight() -> Theme {
        Theme::builtin("starlight", ColorDepth::TrueColor, &Glyphs::UNICODE)
    }

    /// A built-in theme. Built-ins are tested, so this cannot fail.
    pub fn builtin(name: &str, depth: ColorDepth, glyphs: &'static Glyphs) -> Theme {
        let spec = ThemeSpec::builtin(name).unwrap_or_default();
        Theme::from_spec(spec, depth, glyphs).unwrap_or_else(|_| Theme::plain(glyphs))
    }

    /// No color at all, for tests and pipes.
    pub fn plain(glyphs: &'static Glyphs) -> Theme {
        Theme {
            name: "plain".into(),
            depth: ColorDepth::None,
            glyphs,
            styles: Role::ALL.iter().map(|r| (*r, Style::PLAIN)).collect(),
            coal: vec![],
        }
    }

    pub fn from_spec(spec: ThemeSpec, depth: ColorDepth, glyphs: &'static Glyphs) -> Result<Theme> {
        let spec = spec.resolve_base()?;
        let mut styles = BTreeMap::new();
        for role in Role::ALL {
            let r = spec.roles.get(role.key()).cloned().unwrap_or_default();
            styles.insert(role, resolve_role(&r, depth)?);
        }
        let coal = if depth == ColorDepth::TrueColor {
            spec.coal
                .iter()
                .filter_map(|h| parse_hex(h).ok())
                .map(|(r, g, b)| Style {
                    fg: Some(Color::Rgb { r, g, b }),
                    ..Style::PLAIN
                })
                .collect()
        } else {
            vec![]
        };
        Ok(Theme {
            name: spec.name,
            depth,
            glyphs,
            styles,
            coal,
        })
    }

    pub fn style(&self, role: Role) -> Style {
        self.styles.get(&role).copied().unwrap_or_default()
    }

    /// Glyph and style of the running indicator at animation frame `frame`.
    /// In truecolor the coal's color breathes; elsewhere the glyph turns.
    pub fn coal(&self, frame: usize) -> (&'static str, Style) {
        if self.coal.is_empty() {
            let frames = self.glyphs.running;
            (frames[frame % frames.len()], self.style(Role::Accent))
        } else {
            (self.glyphs.coal, self.coal[frame % self.coal.len()])
        }
    }
}

fn resolve_role(r: &RoleSpec, depth: ColorDepth) -> Result<Style> {
    let rgb = r.fg.as_deref().map(parse_hex).transpose()?;
    let fg = match depth {
        ColorDepth::None => None,
        ColorDepth::TrueColor => rgb.map(|(r, g, b)| Color::Rgb { r, g, b }),
        ColorDepth::Ansi256 => match (r.ansi256, rgb) {
            (Some(i), _) => Some(Color::AnsiValue(i)),
            (None, Some((r, g, b))) => Some(Color::AnsiValue(rgb_to_256(r, g, b))),
            _ => None,
        },
        ColorDepth::Ansi16 => match (&r.ansi, rgb) {
            (Some(name), _) => ansi_named(name)?,
            (None, Some((r, g, b))) => Some(rgb_to_16(r, g, b)),
            _ => None,
        },
    };
    Ok(Style {
        fg,
        bold: r.bold,
        dim: r.dim,
        italic: r.italic,
        underline: r.underline,
        reverse: r.reverse,
    })
}

pub fn parse_hex(s: &str) -> Result<(u8, u8, u8)> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("expected #rrggbb");
    }
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).map_err(anyhow::Error::from);
    Ok((p(0)?, p(2)?, p(4)?))
}

/// `None` inside `Ok` means "terminal default".
fn ansi_named(name: &str) -> Result<Option<Color>> {
    let c = match name.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "default" | "none" => return Ok(None),
        "black" => Color::Black,
        "red" => Color::DarkRed,
        "green" => Color::DarkGreen,
        "yellow" => Color::DarkYellow,
        "blue" => Color::DarkBlue,
        "magenta" => Color::DarkMagenta,
        "cyan" => Color::DarkCyan,
        "white" => Color::Grey,
        "bright-black" | "gray" | "grey" => Color::DarkGrey,
        "bright-red" => Color::Red,
        "bright-green" => Color::Green,
        "bright-yellow" => Color::Yellow,
        "bright-blue" => Color::Blue,
        "bright-magenta" => Color::Magenta,
        "bright-cyan" => Color::Cyan,
        "bright-white" => Color::White,
        other => bail!("unknown color name `{other}`"),
    };
    Ok(Some(c))
}

/// Nearest xterm-256 color (6x6x6 cube or the gray ramp).
pub fn rgb_to_256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest = |v: u8| -> usize {
        LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, l)| (i32::from(**l) - i32::from(v)).abs())
            .map_or(0, |(i, _)| i)
    };
    let (ri, gi, bi) = (nearest(r), nearest(g), nearest(b));
    let cube = (LEVELS[ri], LEVELS[gi], LEVELS[bi]);
    let cube_idx = 16 + 36 * ri + 6 * gi + bi;
    let avg = (u32::from(r) + u32::from(g) + u32::from(b)) / 3;
    let gray_i = ((avg.saturating_sub(8)) / 10).min(23);
    let gray_v = (8 + gray_i * 10) as u8;
    let dist = |a: (u8, u8, u8)| -> i32 {
        let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
        d(a.0, r) + d(a.1, g) + d(a.2, b)
    };
    if dist((gray_v, gray_v, gray_v)) < dist(cube) {
        (232 + gray_i) as u8
    } else {
        cube_idx as u8
    }
}

/// Nearest of the 16 standard colors, by hue and lightness. Approximate:
/// built-in themes name their 16-color choices explicitly.
pub fn rgb_to_16(r: u8, g: u8, b: u8) -> Color {
    const TABLE: [(Color, (u8, u8, u8)); 16] = [
        (Color::Black, (12, 12, 12)),
        (Color::DarkRed, (197, 15, 31)),
        (Color::DarkGreen, (19, 161, 14)),
        (Color::DarkYellow, (193, 156, 0)),
        (Color::DarkBlue, (0, 55, 218)),
        (Color::DarkMagenta, (136, 23, 152)),
        (Color::DarkCyan, (58, 150, 221)),
        (Color::Grey, (204, 204, 204)),
        (Color::DarkGrey, (118, 118, 118)),
        (Color::Red, (231, 72, 86)),
        (Color::Green, (22, 198, 12)),
        (Color::Yellow, (249, 241, 165)),
        (Color::Blue, (59, 120, 255)),
        (Color::Magenta, (180, 0, 158)),
        (Color::Cyan, (97, 214, 214)),
        (Color::White, (242, 242, 242)),
    ];
    let d = |a: (u8, u8, u8)| {
        let f = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
        f(a.0, r) * 3 + f(a.1, g) * 4 + f(a.2, b) * 2
    };
    TABLE
        .iter()
        .min_by_key(|(_, rgb)| d(*rgb))
        .map_or(Color::Grey, |(c, _)| *c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_parse_and_cover_every_role() {
        for name in ["starlight", "ember", "ash", "mono"] {
            let spec = ThemeSpec::builtin(name).unwrap_or_else(|| panic!("{name} failed to parse"));
            let spec = spec.resolve_base().unwrap();
            for role in Role::ALL {
                assert!(
                    spec.roles.contains_key(role.key()),
                    "{name} is missing {}",
                    role.key()
                );
            }
        }
    }

    #[test]
    fn diff_roles_exist_with_expected_colors() {
        assert!(Role::ALL.contains(&Role::DiffAdd) && Role::ALL.contains(&Role::DiffDel));
        assert_eq!(Role::DiffAdd.key(), "diff_add");
        assert_eq!(Role::DiffDel.key(), "diff_del");
        let t = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        assert_eq!(
            t.style(Role::DiffAdd).fg,
            Some(Color::Rgb { r: 0xA9, g: 0xC7, b: 0x7D })
        );
        assert_eq!(
            t.style(Role::DiffDel).fg,
            Some(Color::Rgb { r: 0xE0, g: 0x8E, b: 0x7B })
        );
        let t = Theme::builtin("ember", ColorDepth::Ansi16, &Glyphs::UNICODE);
        assert_eq!(t.style(Role::DiffAdd).fg, Some(Color::DarkGreen));
        assert_eq!(t.style(Role::DiffDel).fg, Some(Color::DarkRed));
    }

    #[test]
    fn depth_detection() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(a, _)| *a == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            ColorDepth::detect_from(env(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")])),
            ColorDepth::None
        );
        assert_eq!(
            ColorDepth::detect_from(env(&[("NO_COLOR", ""), ("COLORTERM", "truecolor")])),
            ColorDepth::TrueColor
        );
        assert_eq!(
            ColorDepth::detect_from(env(&[("WT_SESSION", "x"), ("TERM", "xterm")])),
            ColorDepth::TrueColor
        );
        assert_eq!(
            ColorDepth::detect_from(env(&[("TERM", "xterm-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorDepth::detect_from(env(&[("TERM", "dumb")])),
            ColorDepth::None
        );
        assert_eq!(
            ColorDepth::detect_from(env(&[
                ("PRONEIA_COLOR", "16"),
                ("COLORTERM", "truecolor")
            ])),
            ColorDepth::Ansi16
        );
    }

    #[test]
    fn fallbacks_are_derived() {
        let t = Theme::builtin("ember", ColorDepth::Ansi256, &Glyphs::UNICODE);
        assert!(matches!(t.style(Role::Pass).fg, Some(Color::AnsiValue(_))));
        let t = Theme::builtin("ember", ColorDepth::Ansi16, &Glyphs::UNICODE);
        assert!(!matches!(
            t.style(Role::Pass).fg,
            Some(Color::AnsiValue(_) | Color::Rgb { .. })
        ));
        let t = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        assert_eq!(t.style(Role::Pass).fg, None);
        assert!(t.style(Role::Surprise).bold);
    }

    #[test]
    fn rgb_to_256_picks_sensible_indices() {
        assert_eq!(rgb_to_256(0, 0, 0), 16);
        assert_eq!(rgb_to_256(255, 255, 255), 231);
        assert_eq!(rgb_to_256(128, 128, 128), 244);
        assert_eq!(rgb_to_256(255, 135, 0), 208);
    }

    #[test]
    fn user_theme_inherits_from_base() {
        let spec = ThemeSpec::from_toml(
            r##"name = "campfire"
                base = "ember"
                [roles.pass]
                fg = "#9BE564"
                ansi = "bright-green""##,
        )
        .unwrap();
        let t = Theme::from_spec(spec, ColorDepth::TrueColor, &Glyphs::UNICODE).unwrap();
        assert_eq!(t.name, "campfire");
        assert_eq!(
            t.style(Role::Pass).fg,
            Some(Color::Rgb {
                r: 0x9B,
                g: 0xE5,
                b: 0x64
            })
        );
        assert!(t.style(Role::Accent).fg.is_some());
    }

    #[test]
    fn bad_theme_files_explain_themselves() {
        let e = ThemeSpec::from_toml("[roles.glow]\nfg = \"#fff\"").unwrap_err();
        assert!(e.to_string().contains("unknown theme role `glow`"));
        let e = ThemeSpec::from_toml("[roles.pass]\nfg = \"#ffff\"").unwrap_err();
        assert!(format!("{e:#}").contains("bad color"));
    }

    #[test]
    fn coal_breathes_in_truecolor_and_turns_elsewhere() {
        let t = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        assert_eq!(t.coal(0).0, t.coal(3).0);
        assert_ne!(t.coal(0).1, t.coal(4).1);
        let t = Theme::builtin("ember", ColorDepth::Ansi16, &Glyphs::ASCII);
        assert_ne!(t.coal(0).0, t.coal(1).0);
    }

    #[test]
    fn starlight_is_the_default_and_uses_its_palette() {
        assert_eq!(DEFAULT_THEME, "starlight");
        assert_eq!(proneia_protocol::config::UiConfig::default().theme, DEFAULT_THEME);
        let t = Theme::starlight();
        assert_eq!(t.style(Role::Accent).fg, Some(Color::Rgb { r: 0x8E, g: 0xB8, b: 0xE5 }));
        assert_eq!(t.style(Role::Pass).fg, Some(Color::Rgb { r: 0xC6, g: 0xA2, b: 0x5F }));
        let spec = ThemeSpec::from_toml("name = \"mine\"").unwrap().resolve_base().unwrap();
        assert_eq!(spec.roles["accent"].fg.as_deref(), Some("#8EB8E5"));
    }
}
