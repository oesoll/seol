//! Styled text: spans, display width, sanitising agent text, and wrapping at word boundaries.

use crate::theme::{Style, RESET};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: Style,
    /// An OSC 8 hyperlink target (Ghostty and most terminals make it clickable).
    pub link: Option<String>,
}

pub type Line = Vec<Span>;

pub fn span(text: impl Into<String>, style: Style) -> Span {
    Span { text: text.into(), style, link: None }
}

pub fn plain(text: impl Into<String>) -> Span {
    span(text, Style::plain())
}

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

pub fn line_width(line: &Line) -> usize {
    line.iter().map(|s| width(&s.text)).sum()
}

pub fn line_text(line: &Line) -> String {
    line.iter().map(|s| s.text.as_str()).collect()
}

/// Text from the agent or a peer, made safe to write to a terminal: no escape sequences or other control
/// characters (they could move the cursor or retitle the window), tabs as spaces, CRLF as LF.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push('\n'),
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n')
                }
            }
            '\t' => out.push_str("    "),
            c if (c as u32) < 0x20 || c == '\u{7f}' || ((c as u32) >= 0x80 && (c as u32) < 0xa0) => {}
            // Bidi controls can reorder what is shown against what is there.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c => out.push(c),
        }
    }
    out
}

pub fn has_hangul(s: &str) -> bool {
    s.chars().any(|c| ('\u{ac00}'..='\u{d7a3}').contains(&c) || ('\u{3131}'..='\u{318e}').contains(&c))
}

/// Cut a line to at most `max` columns, ending in an ellipsis when something was cut.
pub fn truncate(line: &Line, max: usize) -> Line {
    if line_width(line) <= max {
        return line.clone();
    }
    let mut out = Vec::new();
    let mut used = 0;
    let room = max.saturating_sub(1);
    for s in line {
        let mut piece = String::new();
        for c in s.text.chars() {
            let w = char_width(c);
            if used + w > room {
                break;
            }
            used += w;
            piece.push(c);
        }
        let full = piece.len() == s.text.len();
        if !piece.is_empty() {
            out.push(Span { text: piece, style: s.style, link: s.link.clone() });
        }
        if !full {
            break;
        }
    }
    let style = line.last().map(|s| s.style).unwrap_or_default();
    if max > 0 {
        out.push(span("…", style));
    }
    out
}

pub fn truncate_str(s: &str, max: usize) -> String {
    line_text(&truncate(&vec![plain(s)], max))
}

/// Write a line as ANSI: each run of one style opened and reset, links as OSC 8.
pub fn to_ansi(line: &Line) -> String {
    let mut out = String::new();
    for s in line {
        if s.text.is_empty() {
            continue;
        }
        if let Some(url) = &s.link {
            out.push_str("\x1b]8;;");
            out.push_str(&sanitize(url).replace('\n', ""));
            out.push_str("\x1b\\");
        }
        let sgr = s.style.sgr();
        out.push_str(&sgr);
        out.push_str(&s.text);
        if !sgr.is_empty() {
            out.push_str(RESET);
        }
        if s.link.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
    }
    out
}

#[derive(Clone, Debug)]
enum Token {
    /// Non-space text, possibly crossing style changes ("**bold**text" is one word).
    Word(Vec<Span>),
    Space(Style),
    Break,
}

fn tokens(spans: &[Span]) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    for s in spans {
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut Vec<Token>| {
            if word.is_empty() {
                return;
            }
            let piece = Span { text: std::mem::take(word), style: s.style, link: s.link.clone() };
            match out.last_mut() {
                Some(Token::Word(parts)) => parts.push(piece),
                _ => out.push(Token::Word(vec![piece])),
            }
        };
        for c in s.text.chars() {
            match c {
                '\n' => {
                    flush(&mut word, &mut out);
                    out.push(Token::Break)
                }
                ' ' => {
                    flush(&mut word, &mut out);
                    out.push(Token::Space(s.style))
                }
                c => word.push(c),
            }
        }
        flush(&mut word, &mut out);
    }
    out
}

fn word_width(parts: &[Span]) -> usize {
    parts.iter().map(|p| width(&p.text)).sum()
}

/// Korean prose keeps its last two words (eojeol) together, so a paragraph never ends on one lone word
/// (hangul-reading's rule). Words wider than 12 columns are left alone.
fn bind_last_words(tokens: &mut Vec<Token>) {
    let words: Vec<usize> = tokens.iter().enumerate().filter(|(_, t)| matches!(t, Token::Word(_))).map(|(i, _)| i).collect();
    if words.len() < 3 {
        return;
    }
    let (a, b) = (words[words.len() - 2], words[words.len() - 1]);
    if b != a + 2 || !matches!(tokens[a + 1], Token::Space(_)) {
        return;
    }
    let (Token::Word(left), Token::Space(sp), Token::Word(right)) = (&tokens[a], &tokens[a + 1], &tokens[b]) else { return };
    if word_width(left) > 12 || word_width(right) > 12 {
        return;
    }
    let mut joined = left.clone();
    joined.push(span(" ", *sp));
    joined.extend(right.iter().cloned());
    tokens.splice(a..=b, [Token::Word(joined)]);
}

/// Wrap spans into lines of at most `max` columns, breaking at spaces and at newlines; a word wider than a
/// whole line is cut by character. `bind_tail` applies the Korean last-two-words rule.
pub fn wrap(spans: &[Span], max: usize, bind_tail: bool) -> Vec<Line> {
    let max = max.max(4);
    let mut toks = tokens(spans);
    if bind_tail && has_hangul(&spans.iter().map(|s| s.text.as_str()).collect::<String>()) {
        bind_last_words(&mut toks);
    }
    let mut lines: Vec<Line> = vec![Vec::new()];
    let mut used = 0usize;
    let push_piece = |line: &mut Line, p: Span| {
        if let Some(last) = line.last_mut() {
            if last.style == p.style && last.link == p.link {
                last.text.push_str(&p.text);
                return;
            }
        }
        line.push(p);
    };
    for t in toks {
        match t {
            Token::Break => {
                trim_end(lines.last_mut().unwrap());
                lines.push(Vec::new());
                used = 0;
            }
            Token::Space(style) => {
                if used == 0 {
                    continue;
                }
                if used + 1 > max {
                    lines.push(Vec::new());
                    used = 0;
                    continue;
                }
                push_piece(lines.last_mut().unwrap(), span(" ", style));
                used += 1;
            }
            Token::Word(parts) => {
                let w = word_width(&parts);
                if used + w > max && used > 0 {
                    trim_end(lines.last_mut().unwrap());
                    lines.push(Vec::new());
                    used = 0;
                }
                if w <= max {
                    for p in parts {
                        push_piece(lines.last_mut().unwrap(), p);
                    }
                    used += w;
                    continue;
                }
                // Longer than a line: fill and continue on the next.
                for p in parts {
                    let mut piece = String::new();
                    for c in p.text.chars() {
                        let cw = char_width(c);
                        if used + cw > max {
                            if !piece.is_empty() {
                                push_piece(lines.last_mut().unwrap(), Span { text: std::mem::take(&mut piece), style: p.style, link: p.link.clone() });
                            }
                            lines.push(Vec::new());
                            used = 0;
                        }
                        piece.push(c);
                        used += cw;
                    }
                    if !piece.is_empty() {
                        push_piece(lines.last_mut().unwrap(), Span { text: piece, style: p.style, link: p.link.clone() });
                    }
                }
            }
        }
    }
    trim_end(lines.last_mut().unwrap());
    lines
}

fn trim_end(line: &mut Line) {
    while let Some(last) = line.last_mut() {
        let t = last.text.trim_end_matches(' ').len();
        if t == 0 {
            line.pop();
            continue;
        }
        last.text.truncate(t);
        break;
    }
}

/// Prefix the first line with `first` and the rest with `rest` (same width).
pub fn indent(lines: Vec<Line>, first: Line, rest: Line) -> Vec<Line> {
    lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| {
            let mut out = if i == 0 { first.clone() } else { rest.clone() };
            out.extend(l);
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(line_text).collect()
    }

    #[test]
    fn wraps_at_spaces() {
        let l = wrap(&[plain("one two three four")], 9, false);
        assert_eq!(texts(&l), vec!["one two", "three", "four"]);
    }

    #[test]
    fn korean_paragraph_never_ends_on_one_word() {
        // Greedy wrapping would leave "보내요." alone on the last line.
        let l = wrap(&[plain("오늘 저녁에 정리한 내용을 바로 보내요.")], 18, true);
        assert!(texts(&l).last().unwrap().contains(' '), "{:?}", texts(&l));
    }

    #[test]
    fn long_word_is_cut() {
        let l = wrap(&[plain("abcdefghij")], 4, false);
        assert_eq!(texts(&l), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn wide_characters_count_two() {
        let l = wrap(&[plain("가나다 라마바")], 7, false);
        assert_eq!(texts(&l), vec!["가나다", "라마바"]);
    }

    #[test]
    fn sanitize_strips_escapes() {
        assert_eq!(sanitize("a\x1b[2Jb\r\nc\u{202e}d"), "a[2Jb\ncd");
    }

    #[test]
    fn truncates_with_ellipsis() {
        assert_eq!(truncate_str("abcdef", 4), "abc…");
        assert_eq!(truncate_str("abc", 4), "abc");
    }
}
