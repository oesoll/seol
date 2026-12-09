//! The input box: a multi-line buffer with a caret, word motions, and prompt history.

use crate::text::{char_width, width};

#[derive(Default)]
pub struct Input {
    /// The text as chars, so the caret is an index.
    buf: Vec<char>,
    caret: usize,
    history: Vec<String>,
    /// While browsing history: which entry, and what was in the box before.
    browsing: Option<(usize, String)>,
}

impl Input {
    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
    pub fn clear(&mut self) {
        self.buf.clear();
        self.caret = 0;
        self.browsing = None;
    }
    pub fn set(&mut self, s: &str) {
        self.buf = s.chars().collect();
        self.caret = self.buf.len();
    }
    pub fn take(&mut self) -> String {
        let t = self.text();
        if !t.trim().is_empty() && self.history.last() != Some(&t) {
            self.history.push(t.clone());
        }
        self.clear();
        t
    }
    pub fn insert(&mut self, s: &str) {
        self.browsing = None;
        for c in s.chars() {
            let c = if c == '\r' { '\n' } else { c };
            if c == '\t' {
                for _ in 0..4 {
                    self.buf.insert(self.caret, ' ');
                    self.caret += 1;
                }
                continue;
            }
            if (c as u32) < 0x20 && c != '\n' {
                continue;
            }
            self.buf.insert(self.caret, c);
            self.caret += 1;
        }
    }
    pub fn backspace(&mut self) {
        if self.caret > 0 {
            self.caret -= 1;
            self.buf.remove(self.caret);
        }
    }
    pub fn delete(&mut self) {
        if self.caret < self.buf.len() {
            self.buf.remove(self.caret);
        }
    }
    pub fn left(&mut self) {
        self.caret = self.caret.saturating_sub(1);
    }
    pub fn right(&mut self) {
        self.caret = (self.caret + 1).min(self.buf.len());
    }
    fn line_start(&self) -> usize {
        self.buf[..self.caret].iter().rposition(|&c| c == '\n').map(|p| p + 1).unwrap_or(0)
    }
    fn line_end(&self) -> usize {
        self.buf[self.caret..].iter().position(|&c| c == '\n').map(|p| self.caret + p).unwrap_or(self.buf.len())
    }
    pub fn home(&mut self) {
        self.caret = self.line_start();
    }
    pub fn end(&mut self) {
        self.caret = self.line_end();
    }
    pub fn word_left(&mut self) {
        while self.caret > 0 && self.buf[self.caret - 1].is_whitespace() {
            self.caret -= 1;
        }
        while self.caret > 0 && !self.buf[self.caret - 1].is_whitespace() {
            self.caret -= 1;
        }
    }
    pub fn word_right(&mut self) {
        while self.caret < self.buf.len() && self.buf[self.caret].is_whitespace() {
            self.caret += 1;
        }
        while self.caret < self.buf.len() && !self.buf[self.caret].is_whitespace() {
            self.caret += 1;
        }
    }
    pub fn delete_word(&mut self) {
        let end = self.caret;
        self.word_left();
        self.buf.drain(self.caret..end);
    }
    pub fn kill_to_start(&mut self) {
        let s = self.line_start();
        let s = if s == self.caret && s > 0 { s - 1 } else { s };
        self.buf.drain(s..self.caret);
        self.caret = s;
    }
    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        let e = if e == self.caret && e < self.buf.len() { e + 1 } else { e };
        self.buf.drain(self.caret..e);
    }
    /// Up within the box; false when the caret is already on the first line (the caller may recall history).
    pub fn up(&mut self) -> bool {
        let s = self.line_start();
        if s == 0 {
            return false;
        }
        let col = width(&self.buf[s..self.caret].iter().collect::<String>());
        let prev_end = s - 1;
        let prev_start = self.buf[..prev_end].iter().rposition(|&c| c == '\n').map(|p| p + 1).unwrap_or(0);
        self.caret = column_index(&self.buf, prev_start, prev_end, col);
        true
    }
    pub fn down(&mut self) -> bool {
        let e = self.line_end();
        if e == self.buf.len() {
            return false;
        }
        let col = width(&self.buf[self.line_start()..self.caret].iter().collect::<String>());
        let next_start = e + 1;
        let next_end = self.buf[next_start..].iter().position(|&c| c == '\n').map(|p| next_start + p).unwrap_or(self.buf.len());
        self.caret = column_index(&self.buf, next_start, next_end, col);
        true
    }
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let (idx, saved) = match self.browsing.take() {
            Some((i, s)) => (i.saturating_sub(1), s),
            None => (self.history.len() - 1, self.text()),
        };
        let entry = self.history[idx].clone();
        self.set(&entry);
        self.browsing = Some((idx, saved));
    }
    pub fn history_next(&mut self) {
        let Some((idx, saved)) = self.browsing.take() else { return };
        if idx + 1 < self.history.len() {
            let entry = self.history[idx + 1].clone();
            self.set(&entry);
            self.browsing = Some((idx + 1, saved));
        } else {
            self.set(&saved);
        }
    }
    /// The box's rows wrapped to `w` columns, and the caret's (row, column) among them.
    pub fn layout(&self, w: usize) -> (Vec<String>, (usize, usize)) {
        let w = w.max(2);
        let mut rows = vec![String::new()];
        let mut col = 0;
        let mut caret = (0, 0);
        for (i, &c) in self.buf.iter().enumerate() {
            if i == self.caret {
                caret = (rows.len() - 1, col);
            }
            if c == '\n' {
                rows.push(String::new());
                col = 0;
                continue;
            }
            let cw = char_width(c);
            if col + cw > w {
                rows.push(String::new());
                col = 0;
            }
            rows.last_mut().unwrap().push(c);
            col += cw;
        }
        if self.caret == self.buf.len() {
            if col >= w {
                rows.push(String::new());
                col = 0;
            }
            caret = (rows.len() - 1, col);
        }
        (rows, caret)
    }
}

fn column_index(buf: &[char], start: usize, end: usize, col: usize) -> usize {
    let mut used = 0;
    for i in start..end {
        let w = char_width(buf[i]);
        if used + w > col {
            return i;
        }
        used += w;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_layout_wraps() {
        let mut i = Input::default();
        i.insert("abcdef");
        let (rows, caret) = i.layout(4);
        assert_eq!(rows, vec!["abcd", "ef"]);
        assert_eq!(caret, (1, 2));
    }

    #[test]
    fn up_down_keep_column() {
        let mut i = Input::default();
        i.insert("hello\nhi there");
        assert!(i.up());
        assert_eq!(i.caret, 5);
        assert!(!i.up());
        assert!(i.down());
    }

    #[test]
    fn history_recall() {
        let mut i = Input::default();
        i.insert("first");
        i.take();
        i.insert("draft");
        i.history_prev();
        assert_eq!(i.text(), "first");
        i.history_next();
        assert_eq!(i.text(), "draft");
    }

    #[test]
    fn hangul_width() {
        let mut i = Input::default();
        i.insert("가나");
        assert_eq!(i.layout(10).1, (0, 4));
    }
}
