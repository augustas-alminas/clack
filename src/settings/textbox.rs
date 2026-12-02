//! Single-line text editing (caret, selection, word moves, undo). Pure logic; the window
//! draws it and feeds it keys. Positions are char indices.

#[derive(Clone, Debug, Default)]
pub struct TextBox {
    chars: Vec<char>,
    pub caret: usize,
    pub anchor: usize,
    undo: Vec<(Vec<char>, usize, usize)>,
    redo: Vec<(Vec<char>, usize, usize)>,
    /// Last edit kind, so consecutive typing collapses into one undo step.
    last_typing: bool,
    pub max_len: usize,
    filter: Option<fn(char) -> bool>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl TextBox {
    pub fn new(s: &str, max_len: usize, filter: Option<fn(char) -> bool>) -> TextBox {
        let mut t = TextBox { max_len, filter, ..Default::default() };
        t.set_text(s);
        t
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn len(&self) -> usize {
        self.chars.len()
    }

    /// Replaces the content (no undo), caret at the end.
    pub fn set_text(&mut self, s: &str) {
        self.chars = s.chars().take(self.max_len.max(1)).collect();
        self.caret = self.chars.len();
        self.anchor = self.caret;
        self.undo.clear();
        self.redo.clear();
        self.last_typing = false;
    }

    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.selection();
        self.chars[a..b].iter().collect()
    }

    fn snapshot(&mut self, typing: bool) {
        if !(typing && self.last_typing) {
            self.undo.push((self.chars.clone(), self.caret, self.anchor));
            if self.undo.len() > 100 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.last_typing = typing;
    }

    fn delete_selection(&mut self) {
        let (a, b) = self.selection();
        self.chars.drain(a..b);
        self.caret = a;
        self.anchor = a;
    }

    /// Inserts text over the selection. Disallowed characters are dropped. Returns false if
    /// nothing could be inserted.
    pub fn insert(&mut self, s: &str) -> bool {
        let typing = s.chars().count() == 1;
        let incoming: Vec<char> = s
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .filter(|c| self.filter.is_none_or(|f| f(*c)))
            .collect();
        let (a, b) = self.selection();
        let room = self.max_len.saturating_sub(self.chars.len() - (b - a));
        let incoming: Vec<char> = incoming.into_iter().take(room).collect();
        if incoming.is_empty() && a == b {
            return false;
        }
        self.snapshot(typing);
        self.delete_selection();
        let at = self.caret;
        self.chars.splice(at..at, incoming.iter().copied());
        self.caret = at + incoming.len();
        self.anchor = self.caret;
        !incoming.is_empty()
    }

    pub fn backspace(&mut self, word: bool) {
        if self.has_selection() {
            self.snapshot(false);
            self.delete_selection();
            return;
        }
        if self.caret == 0 {
            return;
        }
        let to = if word { self.word_left(self.caret) } else { self.caret - 1 };
        self.snapshot(false);
        self.chars.drain(to..self.caret);
        self.caret = to;
        self.anchor = to;
    }

    pub fn delete(&mut self, word: bool) {
        if self.has_selection() {
            self.snapshot(false);
            self.delete_selection();
            return;
        }
        if self.caret >= self.chars.len() {
            return;
        }
        let to = if word { self.word_right(self.caret) } else { self.caret + 1 };
        self.snapshot(false);
        self.chars.drain(self.caret..to);
        self.anchor = self.caret;
    }

    pub fn move_to(&mut self, pos: usize, extend: bool) {
        self.caret = pos.min(self.chars.len());
        if !extend {
            self.anchor = self.caret;
        }
        self.last_typing = false;
    }

    pub fn left(&mut self, word: bool, extend: bool) {
        if !extend && self.has_selection() && !word {
            let (a, _) = self.selection();
            self.move_to(a, false);
            return;
        }
        let to = if word { self.word_left(self.caret) } else { self.caret.saturating_sub(1) };
        self.move_to(to, extend);
    }

    pub fn right(&mut self, word: bool, extend: bool) {
        if !extend && self.has_selection() && !word {
            let (_, b) = self.selection();
            self.move_to(b, false);
            return;
        }
        let to = if word { self.word_right(self.caret) } else { (self.caret + 1).min(self.chars.len()) };
        self.move_to(to, extend);
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.chars.len();
    }

    /// Start of the previous word (Ctrl+Left).
    fn word_left(&self, from: usize) -> usize {
        let mut i = from;
        while i > 0 && !is_word(self.chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word(self.chars[i - 1]) {
            i -= 1;
        }
        i
    }

    /// End of the next word (Ctrl+Right).
    fn word_right(&self, from: usize) -> usize {
        let n = self.chars.len();
        let mut i = from;
        while i < n && !is_word(self.chars[i]) {
            i += 1;
        }
        while i < n && is_word(self.chars[i]) {
            i += 1;
        }
        i
    }

    /// Selects the word (or run of other characters) around `pos` (double click).
    pub fn select_word_at(&mut self, pos: usize) {
        let n = self.chars.len();
        if n == 0 {
            return;
        }
        let p = pos.min(n - 1);
        let kind = is_word(self.chars[p]);
        let mut a = p;
        while a > 0 && is_word(self.chars[a - 1]) == kind && !self.chars[a - 1].is_whitespace() {
            a -= 1;
        }
        let mut b = p;
        while b < n && is_word(self.chars[b]) == kind && !self.chars[b].is_whitespace() {
            b += 1;
        }
        self.anchor = a;
        self.caret = b.max(a + 1).min(n);
    }

    pub fn undo(&mut self) -> bool {
        let Some((c, caret, anchor)) = self.undo.pop() else { return false };
        self.redo.push((std::mem::replace(&mut self.chars, c), self.caret, self.anchor));
        self.caret = caret;
        self.anchor = anchor;
        self.last_typing = false;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some((c, caret, anchor)) = self.redo.pop() else { return false };
        self.undo.push((std::mem::replace(&mut self.chars, c), self.caret, self.anchor));
        self.caret = caret;
        self.anchor = anchor;
        self.last_typing = false;
        true
    }

    /// UTF-16 offset of a char index (DirectWrite positions).
    pub fn utf16_at(&self, pos: usize) -> u32 {
        self.chars[..pos.min(self.chars.len())].iter().map(|c| c.len_utf16() as u32).sum()
    }

    /// Char index of a UTF-16 offset.
    pub fn char_at_utf16(&self, off: u32) -> usize {
        let mut acc = 0u32;
        for (i, c) in self.chars.iter().enumerate() {
            if acc >= off {
                return i;
            }
            acc += c.len_utf16() as u32;
        }
        self.chars.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tb(s: &str) -> TextBox {
        TextBox::new(s, 50, Some(crate::settings::model::allowed_in_file_name))
    }

    #[test]
    fn typing_and_undo() {
        let mut t = tb("Snip");
        t.insert(" ");
        t.insert("a");
        t.insert("b");
        assert_eq!(t.text(), "Snip ab");
        t.undo();
        assert_eq!(t.text(), "Snip");
        t.redo();
        assert_eq!(t.text(), "Snip ab");
        t.backspace(false);
        assert_eq!(t.text(), "Snip a");
        t.undo();
        assert_eq!(t.text(), "Snip ab");
    }

    #[test]
    fn filters_and_limits() {
        let mut t = tb("");
        t.insert("a/b:c*d?\"e");
        assert_eq!(t.text(), "abcde");
        let mut short = TextBox::new("", 5, None);
        short.insert("123456789");
        assert_eq!(short.text(), "12345");
        assert!(!short.insert("x"));
    }

    #[test]
    fn selection_and_words() {
        let mut t = tb("Snip {date} {time}");
        t.move_to(0, false);
        t.right(true, false);
        assert_eq!(t.caret, 4);
        t.right(true, true);
        assert_eq!(t.selected_text(), " {date");
        t.insert("X");
        assert_eq!(t.text(), "SnipX} {time}");
        t.move_to(t.len(), false);
        t.backspace(true);
        assert_eq!(t.text(), "SnipX} {");
        t.select_all();
        t.delete(false);
        assert_eq!(t.text(), "");
        let mut w = tb("Snip {date} x");
        w.select_word_at(7);
        assert_eq!(w.selected_text(), "date");
    }

    #[test]
    fn utf16_mapping() {
        let t = tb("a😀b");
        assert_eq!(t.utf16_at(2), 3);
        assert_eq!(t.char_at_utf16(3), 2);
        assert_eq!(t.char_at_utf16(99), 3);
    }
}
