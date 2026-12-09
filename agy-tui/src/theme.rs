//! Colours. Each role has a dark and a light value, picked from the terminal's own background (asked with OSC 11
//! at start and whenever the window regains focus), so text keeps its contrast in both appearances. Hex where a role
//! colour would come out wrong: ANSI themes draw "dim" as their light grey (tool-lines found the same). Inline code
//! and links use role 94, which sm and Fine paint as their link blue on light and dark alike.

use std::sync::atomic::{AtomicU32, Ordering};

pub const RESET: &str = "\x1b[0m";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// This colour moved toward `other` by `t` (0 keeps it, 1 is other).
    pub fn mix(self, other: Rgb, t: f32) -> Rgb {
        let m = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round().clamp(0.0, 255.0) as u8;
        Rgb(m(self.0, other.0), m(self.1, other.1), m(self.2, other.2))
    }
    fn luma(self) -> f32 {
        (0.2126 * self.0 as f32 + 0.7152 * self.1 as f32 + 0.0722 * self.2 as f32) / 255.0
    }
}

/// The terminal background once known: 0x01RRGGBB (0 = not known yet).
static BACKGROUND: AtomicU32 = AtomicU32::new(0);

pub fn set_background(c: Rgb) {
    BACKGROUND.store(0x0100_0000 | (c.0 as u32) << 16 | (c.1 as u32) << 8 | c.2 as u32, Ordering::Relaxed);
}

pub fn background() -> Rgb {
    match BACKGROUND.load(Ordering::Relaxed) {
        0 => Rgb(0x1e, 0x1e, 0x1e),
        v => Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8),
    }
}

pub fn dark() -> bool {
    background().luma() < 0.5
}

/// "11;rgb:RRRR/GGGG/BBBB" (each 1–4 hex digits), the answer to OSC 11.
pub fn parse_osc11(s: &str) -> Option<Rgb> {
    let rest = &s[s.find("rgb:")? + 4..];
    let rest = rest.trim_end_matches(|c: char| c == '\x07' || c == '\\' || c == '\x1b');
    let mut parts = rest.split('/');
    let mut channel = || -> Option<u8> {
        let h = parts.next()?.trim();
        if h.is_empty() || h.len() > 4 {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        let max = (1u32 << (4 * h.len())) - 1;
        Some(((v as f32 / max as f32) * 255.0).round() as u8)
    };
    Some(Rgb(channel()?, channel()?, channel()?))
}

macro_rules! role {
    ($(#[$doc:meta])* $name:ident, $dark:expr, $light:expr) => {
        $(#[$doc])*
        #[allow(non_snake_case)]
        pub fn $name() -> Rgb {
            if dark() { $dark } else { $light }
        }
    };
}

role!(
    /// Antigravity's accent: a yellower green than Codex's teal (#7bcbb4), brighter than the done dot.
    ACCENT, Rgb(0x8a, 0xcf, 0x74), Rgb(0x3b, 0x8a, 0x31));
role!(RUNNING_DOT, Rgb(0xd7, 0xb4, 0x5a), Rgb(0xb0, 0x86, 0x22));
role!(DONE_DOT, Rgb(0x6f, 0x8f, 0x74), Rgb(0x5f, 0x8a, 0x66));
role!(FAILED_DOT, Rgb(0xa0, 0x6a, 0x6a), Rgb(0xa8, 0x5a, 0x5a));
role!(FADED, Rgb(0x76, 0x76, 0x76), Rgb(0x80, 0x80, 0x80));
role!(RUNNING_TEXT, Rgb(0xa8, 0xa8, 0xa8), Rgb(0x58, 0x58, 0x58));
role!(SECONDARY, Rgb(0x8f, 0x8f, 0x8f), Rgb(0x6a, 0x6a, 0x6a));
role!(ERROR, Rgb(0xd4, 0x7a, 0x7a), Rgb(0xb0, 0x45, 0x45));
role!(CODE_BLOCK, Rgb(0xc6, 0xc6, 0xc6), Rgb(0x3c, 0x3c, 0x3c));
role!(DIFF_ADD, Rgb(0x86, 0xb4, 0x86), Rgb(0x3a, 0x7d, 0x3a));
role!(DIFF_DEL, Rgb(0xc9, 0x85, 0x85), Rgb(0xa4, 0x46, 0x46));

/// What prompts sit on, the input and past messages alike: the background lifted one step (lighter on dark, darker
/// on light) with a breath of the accent, so it reads as agy's material rather than a grey bar.
#[allow(non_snake_case)]
pub fn SURFACE() -> Rgb {
    let bg = background();
    if dark() {
        bg.mix(Rgb(255, 255, 255), 0.075).mix(ACCENT(), 0.04)
    } else {
        bg.mix(Rgb(0, 0, 0), 0.045).mix(ACCENT(), 0.035)
    }
}

/// A selected row: one step further than the surface.
#[allow(non_snake_case)]
pub fn SURFACE_STRONG() -> Rgb {
    let bg = background();
    if dark() {
        bg.mix(Rgb(255, 255, 255), 0.13).mix(ACCENT(), 0.09)
    } else {
        bg.mix(Rgb(0, 0, 0), 0.08).mix(ACCENT(), 0.08)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fg {
    #[default]
    Default,
    Rgb(Rgb),
    /// An ANSI role colour (94: inline code and links, 97: emphasis).
    Ansi(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Fg,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
}

impl Style {
    pub const fn plain() -> Style {
        Style { fg: Fg::Default, bg: None, bold: false, italic: false, underline: false, strike: false }
    }
    pub const fn fg(c: Rgb) -> Style {
        Style { fg: Fg::Rgb(c), bg: None, bold: false, italic: false, underline: false, strike: false }
    }
    pub const fn ansi(n: u8) -> Style {
        Style { fg: Fg::Ansi(n), bg: None, bold: false, italic: false, underline: false, strike: false }
    }
    pub const fn bold(mut self) -> Style {
        self.bold = true;
        self
    }
    pub const fn italic(mut self) -> Style {
        self.italic = true;
        self
    }
    pub const fn on(mut self, bg: Rgb) -> Style {
        self.bg = Some(bg);
        self
    }

    /// The SGR sequence that sets exactly this style from a reset state.
    pub fn sgr(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.bold {
            parts.push("1".into());
        }
        if self.italic {
            parts.push("3".into());
        }
        if self.underline {
            parts.push("4".into());
        }
        if self.strike {
            parts.push("9".into());
        }
        match self.fg {
            Fg::Default => {}
            Fg::Rgb(Rgb(r, g, b)) => parts.push(format!("38;2;{r};{g};{b}")),
            Fg::Ansi(n) => parts.push(n.to_string()),
        }
        if let Some(Rgb(r, g, b)) = self.bg {
            parts.push(format!("48;2;{r};{g};{b}"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", parts.join(";"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc11_answers_parse() {
        assert_eq!(parse_osc11("]11;rgb:1e1e/1e1e/1e1e\x07"), Some(Rgb(0x1e, 0x1e, 0x1e)));
        assert_eq!(parse_osc11("11;rgb:ff/80/00"), Some(Rgb(255, 128, 0)));
        assert_eq!(parse_osc11("11;rgb:f/0/f"), Some(Rgb(255, 0, 255)));
        assert_eq!(parse_osc11("11;?"), None);
    }

    #[test]
    fn surface_lifts_away_from_the_background() {
        set_background(Rgb(0x1e, 0x1e, 0x1e));
        assert!(SURFACE().luma() > background().luma());
        set_background(Rgb(0xff, 0xff, 0xff));
        assert!(SURFACE().luma() < background().luma());
        assert!(!dark());
    }
}
