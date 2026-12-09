//! Markdown to styled lines, drawn the way Claude Code's stock renderer looks under hangul-reading: prose at a
//! reading measure, tables and code at the full width, a blank line between blocks.

use crate::text::{indent, line_width, plain, sanitize, span, width, wrap, Line, Span};
use crate::theme::{Fg, Style, CODE_BLOCK, SECONDARY};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

#[derive(Debug, Clone)]
enum Block {
    Para(Vec<Span>),
    Heading(Vec<Span>),
    Code(String),
    Quote(Vec<Block>),
    List { start: Option<u64>, items: Vec<(Option<bool>, Vec<Block>)> },
    Table { aligns: Vec<Alignment>, head: Vec<Vec<Span>>, rows: Vec<Vec<Vec<Span>>> },
    Rule,
}

const INLINE_CODE: Style = Style::ansi(94);
const LINK: Style = Style { underline: true, ..Style::ansi(94) };

struct Inline {
    bold: u32,
    italic: u32,
    strike: u32,
    link: Vec<String>,
}

impl Inline {
    fn style(&self) -> Style {
        let mut s = if self.link.is_empty() { Style::plain() } else { LINK };
        s.bold = self.bold > 0;
        s.italic = self.italic > 0;
        s.strike = self.strike > 0;
        s
    }
}

fn parse(src: &str) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events: Vec<Event> = Parser::new_ext(src, opts).collect();
    let mut i = 0;
    blocks(&events, &mut i)
}

/// Blocks until the end tag that closes the container we are in (or the end of input).
fn blocks(ev: &[Event], i: &mut usize) -> Vec<Block> {
    let mut out = Vec::new();
    // Tight list items carry their text without a paragraph around it.
    let mut loose: Vec<Span> = Vec::new();
    let mut st = Inline { bold: 0, italic: 0, strike: 0, link: Vec::new() };
    let flush_loose = |loose: &mut Vec<Span>, out: &mut Vec<Block>| {
        if !loose.is_empty() {
            out.push(Block::Para(std::mem::take(loose)));
        }
    };
    while *i < ev.len() {
        match &ev[*i] {
            Event::End(TagEnd::Item) | Event::End(TagEnd::BlockQuote(_)) | Event::End(TagEnd::FootnoteDefinition) => {
                flush_loose(&mut loose, &mut out);
                *i += 1;
                return out;
            }
            Event::Start(Tag::Paragraph) => {
                flush_loose(&mut loose, &mut out);
                *i += 1;
                out.push(Block::Para(inlines(ev, i, &mut Inline { bold: 0, italic: 0, strike: 0, link: Vec::new() })));
            }
            Event::Start(Tag::Heading { .. }) => {
                flush_loose(&mut loose, &mut out);
                *i += 1;
                out.push(Block::Heading(inlines(ev, i, &mut Inline { bold: 1, italic: 0, strike: 0, link: Vec::new() })));
            }
            Event::Start(Tag::BlockQuote(_)) | Event::Start(Tag::FootnoteDefinition(_)) => {
                flush_loose(&mut loose, &mut out);
                *i += 1;
                out.push(Block::Quote(blocks(ev, i)));
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush_loose(&mut loose, &mut out);
                let _lang = match kind {
                    CodeBlockKind::Fenced(l) => l.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                *i += 1;
                let mut text = String::new();
                while *i < ev.len() {
                    match &ev[*i] {
                        Event::End(TagEnd::CodeBlock) => {
                            *i += 1;
                            break;
                        }
                        Event::Text(t) | Event::Html(t) => text.push_str(t),
                        _ => {}
                    }
                    *i += 1;
                }
                out.push(Block::Code(text.trim_end_matches('\n').to_string()));
            }
            Event::Start(Tag::List(start)) => {
                flush_loose(&mut loose, &mut out);
                let start = *start;
                *i += 1;
                let mut items = Vec::new();
                while *i < ev.len() {
                    match &ev[*i] {
                        Event::End(TagEnd::List(_)) => {
                            *i += 1;
                            break;
                        }
                        Event::Start(Tag::Item) => {
                            *i += 1;
                            let task = match ev.get(*i) {
                                Some(Event::TaskListMarker(done)) => {
                                    *i += 1;
                                    Some(*done)
                                }
                                _ => None,
                            };
                            items.push((task, blocks(ev, i)));
                        }
                        _ => *i += 1,
                    }
                }
                out.push(Block::List { start, items });
            }
            Event::Start(Tag::Table(aligns)) => {
                flush_loose(&mut loose, &mut out);
                let aligns = aligns.clone();
                *i += 1;
                let (mut head, mut rows) = (Vec::new(), Vec::new());
                let mut row: Vec<Vec<Span>> = Vec::new();
                while *i < ev.len() {
                    match &ev[*i] {
                        Event::End(TagEnd::Table) => {
                            *i += 1;
                            break;
                        }
                        Event::Start(Tag::TableCell) => {
                            *i += 1;
                            row.push(inlines(ev, i, &mut Inline { bold: 0, italic: 0, strike: 0, link: Vec::new() }));
                        }
                        Event::End(TagEnd::TableHead) => {
                            head = std::mem::take(&mut row);
                            *i += 1;
                        }
                        Event::End(TagEnd::TableRow) => {
                            rows.push(std::mem::take(&mut row));
                            *i += 1;
                        }
                        _ => *i += 1,
                    }
                }
                out.push(Block::Table { aligns, head, rows });
            }
            Event::Rule => {
                flush_loose(&mut loose, &mut out);
                *i += 1;
                out.push(Block::Rule);
            }
            Event::Start(Tag::HtmlBlock) | Event::End(TagEnd::HtmlBlock) => *i += 1,
            Event::Html(t) => {
                flush_loose(&mut loose, &mut out);
                *i += 1;
                out.push(Block::Para(vec![span(t.trim_end().to_string(), Style::fg(SECONDARY()))]));
            }
            // Inline content directly in a container (a tight list item).
            _ => {
                if inline_event(&ev[*i], &mut loose, &mut st) {
                    *i += 1;
                } else {
                    *i += 1;
                }
            }
        }
    }
    flush_loose(&mut loose, &mut out);
    out
}

/// Inline events until the end of the enclosing paragraph, heading or cell.
fn inlines(ev: &[Event], i: &mut usize, st: &mut Inline) -> Vec<Span> {
    let mut out = Vec::new();
    while *i < ev.len() {
        match &ev[*i] {
            Event::End(TagEnd::Paragraph) | Event::End(TagEnd::Heading(_)) | Event::End(TagEnd::TableCell) => {
                *i += 1;
                return out;
            }
            e => {
                inline_event(e, &mut out, st);
                *i += 1;
            }
        }
    }
    out
}

fn inline_event(e: &Event, out: &mut Vec<Span>, st: &mut Inline) -> bool {
    match e {
        Event::Text(t) => push(out, &sanitize(t), st.style(), st.link.last().cloned()),
        Event::Code(t) => push(out, &sanitize(t), INLINE_CODE, None),
        Event::InlineMath(t) | Event::DisplayMath(t) => push(out, &sanitize(t), INLINE_CODE, None),
        Event::InlineHtml(t) => push(out, &sanitize(t), Style::fg(SECONDARY()), None),
        Event::FootnoteReference(t) => push(out, &format!("[{}]", sanitize(t)), Style::fg(SECONDARY()), None),
        Event::SoftBreak => push(out, " ", st.style(), None),
        Event::HardBreak => push(out, "\n", st.style(), None),
        Event::Start(Tag::Emphasis) => st.italic += 1,
        Event::End(TagEnd::Emphasis) => st.italic = st.italic.saturating_sub(1),
        Event::Start(Tag::Strong) => st.bold += 1,
        Event::End(TagEnd::Strong) => st.bold = st.bold.saturating_sub(1),
        Event::Start(Tag::Strikethrough) => st.strike += 1,
        Event::End(TagEnd::Strikethrough) => st.strike = st.strike.saturating_sub(1),
        Event::Start(Tag::Link { dest_url, .. }) | Event::Start(Tag::Image { dest_url, .. }) => st.link.push(dest_url.to_string()),
        Event::End(TagEnd::Link) | Event::End(TagEnd::Image) => {
            st.link.pop();
        }
        Event::TaskListMarker(done) => push(out, if *done { "☒ " } else { "☐ " }, st.style(), None),
        _ => return false,
    }
    true
}

fn push(out: &mut Vec<Span>, text: &str, style: Style, link: Option<String>) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.style == style && last.link == link {
            last.text.push_str(text);
            return;
        }
    }
    out.push(Span { text: text.to_string(), style, link });
}

/// Lines for a Markdown text: prose at most `prose` columns, tables and code at most `full`.
pub fn render(src: &str, prose: usize, full: usize) -> Vec<Line> {
    let mut out = Vec::new();
    render_blocks(&parse(src), prose, full, &mut out, true);
    out
}

fn render_blocks(blocks: &[Block], prose: usize, full: usize, out: &mut Vec<Line>, spaced: bool) {
    for (n, b) in blocks.iter().enumerate() {
        if n > 0 && spaced {
            out.push(Vec::new());
        }
        render_block(b, prose, full, out);
    }
}

fn render_block(b: &Block, prose: usize, full: usize, out: &mut Vec<Line>) {
    match b {
        Block::Para(spans) => out.extend(wrap(spans, prose, true)),
        Block::Heading(spans) => {
            let spans: Vec<Span> = spans.iter().map(|s| Span { style: Style { bold: true, ..s.style }, ..s.clone() }).collect();
            out.extend(wrap(&spans, prose, false));
        }
        Block::Code(text) => {
            for raw in text.split('\n') {
                let line = sanitize(raw);
                let wrapped = wrap(&[span(line.clone(), Style::fg(CODE_BLOCK()))], full, false);
                // wrap() drops leading spaces; code keeps its indentation.
                let lead = line.len() - line.trim_start_matches(' ').len();
                for (k, mut l) in wrapped.into_iter().enumerate() {
                    if k == 0 && lead > 0 {
                        l.insert(0, plain(" ".repeat(lead.min(full / 2))));
                    }
                    out.push(l);
                }
            }
        }
        Block::Quote(inner) => {
            let mut lines = Vec::new();
            render_blocks(inner, prose.saturating_sub(2), full.saturating_sub(2), &mut lines, true);
            let bar = vec![span("│ ", Style::fg(SECONDARY()))];
            out.extend(lines.into_iter().map(|l| {
                let mut row = bar.clone();
                row.extend(l.into_iter().map(|s| Span { style: Style { italic: true, ..s.style }, ..s }));
                row
            }));
        }
        Block::List { start, items } => {
            for (k, (task, item)) in items.iter().enumerate() {
                let marker = match (start, task) {
                    (_, Some(true)) => "☒ ".to_string(),
                    (_, Some(false)) => "☐ ".to_string(),
                    (Some(n), None) => format!("{}. ", n + k as u64),
                    (None, None) => "• ".to_string(),
                };
                let mw = width(&marker);
                let mut lines = Vec::new();
                // A nested list hangs right under its item's text.
                for (n, b) in item.iter().enumerate() {
                    if n > 0 && !matches!(b, Block::List { .. }) {
                        lines.push(Vec::new());
                    }
                    render_block(b, prose.saturating_sub(mw), full.saturating_sub(mw), &mut lines);
                }
                if lines.is_empty() {
                    lines.push(Vec::new());
                }
                let marker_style = if task.is_some() { Style::fg(SECONDARY()) } else { Style::plain() };
                out.extend(indent(lines, vec![span(marker, marker_style)], vec![plain(" ".repeat(mw))]));
            }
        }
        Block::Table { aligns, head, rows } => table(aligns, head, rows, full, out),
        Block::Rule => out.push(vec![span("─".repeat(prose.min(48)), Style::fg(SECONDARY()))]),
    }
}

fn table(aligns: &[Alignment], head: &[Vec<Span>], rows: &[Vec<Vec<Span>>], full: usize, out: &mut Vec<Line>) {
    let cols = head.len().max(rows.iter().map(|r| r.len()).max().unwrap_or(0));
    if cols == 0 {
        return;
    }
    let cell_w = |c: &Vec<Span>| -> usize { c.iter().map(|s| width(&s.text)).sum() };
    let mut widths = vec![3usize; cols];
    for r in std::iter::once(head).chain(rows.iter().map(|r| r.as_slice())) {
        for (c, cell) in r.iter().enumerate() {
            widths[c] = widths[c].max(cell_w(cell));
        }
    }
    let frame = 3 * cols + 1;
    let room = full.saturating_sub(frame).max(cols * 3);
    while widths.iter().sum::<usize>() > room {
        let (k, _) = widths.iter().enumerate().max_by_key(|(_, w)| **w).unwrap();
        if widths[k] <= 3 {
            break;
        }
        widths[k] -= 1;
    }
    let border = Style::fg(SECONDARY());
    let rule = |l: &str, m: &str, r: &str| -> Line {
        let mut s = l.to_string();
        for (c, w) in widths.iter().enumerate() {
            s.push_str(&"─".repeat(w + 2));
            s.push_str(if c + 1 == cols { r } else { m });
        }
        vec![span(s, border)]
    };
    let draw_row = |cells: &[Vec<Span>], bold: bool, out: &mut Vec<Line>| {
        let wrapped: Vec<Vec<Line>> = (0..cols)
            .map(|c| {
                let cell = cells.get(c).cloned().unwrap_or_default();
                let cell: Vec<Span> = cell.into_iter().map(|s| Span { style: Style { bold: s.style.bold || bold, ..s.style }, ..s }).collect();
                wrap(&cell, widths[c], false)
            })
            .collect();
        let height = wrapped.iter().map(|w| w.len()).max().unwrap_or(1);
        for y in 0..height {
            let mut line: Line = vec![span("│", border)];
            for c in 0..cols {
                let content = wrapped[c].get(y).cloned().unwrap_or_default();
                let pad = widths[c].saturating_sub(line_width(&content));
                let (left, right) = match aligns.get(c) {
                    Some(Alignment::Right) => (pad, 0),
                    Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                line.push(plain(" ".repeat(1 + left)));
                line.extend(content);
                line.push(plain(" ".repeat(right + 1)));
                line.push(span("│", border));
            }
            out.push(line);
        }
    };
    out.push(rule("┌", "┬", "┐"));
    if !head.is_empty() {
        draw_row(head, true, out);
        out.push(rule("├", "┼", "┤"));
    }
    for r in rows {
        draw_row(r, false, out);
    }
    out.push(rule("└", "┴", "┘"));
}

#[allow(dead_code)]
fn _fg_used(_: Fg) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::line_text;

    fn texts(src: &str, w: usize) -> Vec<String> {
        render(src, w, w).iter().map(line_text).collect()
    }

    #[test]
    fn paragraphs_are_spaced() {
        assert_eq!(texts("one\n\ntwo", 40), vec!["one", "", "two"]);
    }

    #[test]
    fn soft_breaks_join_sentences() {
        assert_eq!(texts("한 문장\n이어서", 40), vec!["한 문장 이어서"]);
    }

    #[test]
    fn tight_list() {
        assert_eq!(texts("- a\n- b\n  - c", 40), vec!["• a", "• b", "  • c"]);
    }

    #[test]
    fn ordered_list_keeps_numbers() {
        assert_eq!(texts("3. x\n4. y", 40), vec!["3. x", "4. y"]);
    }

    #[test]
    fn code_keeps_indentation() {
        assert_eq!(texts("```\nfn a() {\n    b()\n}\n```", 40), vec!["fn a() {", "    b()", "}"]);
    }

    #[test]
    fn table_has_borders() {
        let t = texts("| a | b |\n|---|--:|\n| x | 10 |", 40);
        assert_eq!(t[0], "┌─────┬─────┐");
        assert_eq!(t[1], "│ a   │   b │");
        assert_eq!(t[3], "│ x   │  10 │");
    }

    #[test]
    fn links_keep_their_target() {
        let lines = render("see [notes](file:///tmp/n.txt)", 40, 40);
        let s = lines[0].iter().find(|s| s.text == "notes").unwrap();
        assert_eq!(s.link.as_deref(), Some("file:///tmp/n.txt"));
    }

    #[test]
    fn inline_code_uses_role_blue() {
        let lines = render("run `ls` now", 40, 40);
        assert!(lines[0].iter().any(|s| s.text == "ls" && s.style.fg == Fg::Ansi(94)));
    }
}
