//! A one-line text field's editing (helixdesktop/spec
//! `contracts/wayland/README.md`, "Shell text fields and the
//! clipboard"): its text, caret and selection, and what the editing keys
//! do to them. The launcher's search, the run dialog's and prompts' text
//! fields, an agent's question and the file chooser's fields edit
//! through it; drawing and keys are `ui/text_entry.rs`.

/// A one-line text field's text, caret and selection (characters, not
/// bytes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextEdit {
    pub text: String,
    /// The caret, in characters.
    pub caret: usize,
    /// Where the selection started (the caret is its other end); `None`
    /// or equal to the caret: nothing selected.
    pub anchor: Option<usize>,
}

/// Whether `c` belongs to a word (for the word steps and deletes, as
/// GTK's entries: letters and digits).
fn is_word(c: char) -> bool {
    c.is_alphanumeric()
}

impl TextEdit {
    /// `text` with the caret at its end.
    pub fn new(text: &str) -> Self {
        Self { text: text.to_owned(), caret: text.chars().count(), anchor: None }
    }

    /// With characters `from..to` selected (the caret at `to`).
    pub fn selecting(text: &str, from: usize, to: usize) -> Self {
        Self { text: text.to_owned(), caret: to, anchor: Some(from) }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The length in characters.
    pub fn len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte(&self, chars: usize) -> usize {
        self.text.char_indices().nth(chars).map_or(self.text.len(), |(i, _)| i)
    }

    /// Replace the text (the caret at its end, nothing selected).
    pub fn set(&mut self, text: &str) {
        *self = Self::new(text);
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The selected characters' range, if any.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.caret).then(|| (a.min(self.caret), a.max(self.caret)))
    }

    /// The selected text ("" when nothing is selected).
    pub fn selected_text(&self) -> &str {
        match self.selection() {
            Some((a, b)) => &self.text[self.byte(a)..self.byte(b)],
            None => "",
        }
    }

    /// Remove characters `a..b` (clamped); the caret goes to `a`.
    fn remove(&mut self, a: usize, b: usize) {
        let b = b.min(self.len());
        let a = a.min(b);
        let (ba, bb) = (self.byte(a), self.byte(b));
        self.text.replace_range(ba..bb, "");
        self.caret = a;
        self.anchor = None;
    }

    /// Remove the selection; false if nothing was selected.
    pub fn delete_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection() else { return false };
        self.remove(a, b);
        true
    }

    /// Type `s` (replacing the selection). Control characters are
    /// dropped.
    pub fn insert(&mut self, s: &str) {
        self.insert_max(s, usize::MAX);
    }

    /// [`Self::insert`], keeping the text to at most `max` characters
    /// (what does not fit is dropped).
    pub fn insert_max(&mut self, s: &str, max: usize) {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        if s.is_empty() {
            return;
        }
        self.delete_selection();
        let s: String = s.chars().take(max.saturating_sub(self.len())).collect();
        let at = self.byte(self.caret);
        self.text.insert_str(at, &s);
        self.caret += s.chars().count();
    }

    pub fn backspace(&mut self) {
        if !self.delete_selection() && self.caret > 0 {
            self.remove(self.caret - 1, self.caret);
        }
    }

    pub fn delete(&mut self) {
        if !self.delete_selection() && self.caret < self.len() {
            self.remove(self.caret, self.caret + 1);
        }
    }

    /// Ctrl+Backspace: the selection, else back to the start of the word
    /// before the caret.
    pub fn backspace_word(&mut self) {
        if !self.delete_selection() {
            self.remove(self.word_start(), self.caret);
        }
    }

    /// Ctrl+Delete: the selection, else on to the end of the word after
    /// the caret.
    pub fn delete_word(&mut self) {
        if !self.delete_selection() {
            let (a, b) = (self.caret, self.word_end());
            self.remove(a, b);
        }
    }

    /// Where the word before the caret starts (past any spaces and
    /// punctuation first).
    pub fn word_start(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.caret.min(chars.len());
        while i > 0 && !is_word(chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word(chars[i - 1]) {
            i -= 1;
        }
        i
    }

    /// Where the word after the caret ends (past any spaces and
    /// punctuation first).
    pub fn word_end(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.caret.min(chars.len());
        while i < chars.len() && !is_word(chars[i]) {
            i += 1;
        }
        while i < chars.len() && is_word(chars[i]) {
            i += 1;
        }
        i
    }

    /// Move the caret to `to` (with `extend`: growing the selection).
    pub fn move_to(&mut self, to: usize, extend: bool) {
        let to = to.min(self.len());
        if extend {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = to;
    }

    /// Back (`-1`) or on (`1`) through the text; without `extend` a
    /// selection collapses to its end on that side.
    pub fn step(&mut self, by: isize, extend: bool) {
        if !extend {
            if let Some((a, b)) = self.selection() {
                self.move_to(if by < 0 { a } else { b }, false);
                return;
            }
        }
        let to = self.caret.saturating_add_signed(by);
        self.move_to(to, extend);
    }

    /// Back (`forward` false) or on by a word.
    pub fn step_word(&mut self, forward: bool, extend: bool) {
        let to = if forward { self.word_end() } else { self.word_start() };
        self.move_to(to, extend);
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.len();
    }

    /// The text before the caret (for placing it).
    pub fn before_caret(&self) -> &str {
        &self.text[..self.byte(self.caret)]
    }

    /// The text before character `at`.
    pub fn before(&self, at: usize) -> &str {
        &self.text[..self.byte(at)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing() {
        let mut e = TextEdit::selecting("Untitled document.odt", 0, 17);
        e.insert("Q");
        e.insert("3 report");
        assert_eq!((e.text.as_str(), e.caret), ("Q3 report.odt", 9));
        e.backspace();
        e.step(1, false);
        e.delete();
        assert_eq!(e.text, "Q3 repor.dt");
        e.move_to(0, false);
        e.step(2, true);
        assert_eq!(e.selection(), Some((0, 2)));
        assert_eq!(e.selected_text(), "Q3");
        e.step(-1, false);
        assert_eq!((e.caret, e.selection()), (0, None), "collapses to the start");
        e.select_all();
        e.backspace();
        assert_eq!(e.text, "");
        let mut u = TextEdit::new("日本語.txt");
        u.step(-4, false);
        u.backspace();
        assert_eq!(u.text, "日本.txt");
        assert_eq!(u.before_caret(), "日本");
    }

    #[test]
    fn words() {
        let mut e = TextEdit::new("open the  file.txt");
        e.step_word(false, false);
        assert_eq!(e.caret, 15, "back to the start of \"txt\"");
        e.step_word(false, false);
        e.step_word(false, false);
        assert_eq!(e.caret, 5, "past the spaces to \"the\"");
        e.step_word(true, true);
        assert_eq!(e.selected_text(), "the");
        e.step_word(true, false);
        assert_eq!(e.caret, 14, "on to the end of \"file\"");
        e.backspace_word();
        assert_eq!((e.text.as_str(), e.caret), ("open the  .txt", 10));
        e.move_to(4, false);
        e.delete_word();
        assert_eq!(e.text, "open  .txt", "the space and \"the\"");
        e.move_to(usize::MAX, false);
        e.backspace_word();
        assert_eq!(e.text, "open  .");
        e.move_to(4, false);
        e.backspace_word();
        assert_eq!((e.text.as_str(), e.caret), ("  .", 0));
        e.backspace_word();
        assert_eq!(e.text, "  .", "nothing before the start");
        e.move_to(usize::MAX, false);
        e.backspace_word();
        assert_eq!(e.text, "", "punctuation and spaces go with the word before");
        // A selection goes first.
        let mut s = TextEdit::selecting("one two", 1, 3);
        s.backspace_word();
        assert_eq!((s.text.as_str(), s.caret), ("o two", 1));
    }

    #[test]
    fn limits_and_control_characters() {
        let mut e = TextEdit::new("ab");
        e.insert("c\u{7}d\n");
        assert_eq!(e.text, "abcd");
        e.move_to(1, false);
        e.insert_max("xyz", 5);
        assert_eq!((e.text.as_str(), e.caret), ("axbcd", 2));
        e.select_all();
        e.insert_max("123456", 5);
        assert_eq!(e.text, "12345", "the selection makes room first");
        e.set("new");
        assert_eq!((e.caret, e.selection()), (3, None));
        assert!(!e.is_empty() && e.len() == 3);
    }
}
