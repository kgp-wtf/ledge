//! One-line text field logic: caret, selection, editing. No drawing.
//! Positions count characters, never halves of a surrogate pair.

const MAX_CHARS: usize = 32_767; // the longest path Windows allows

#[derive(Default)]
pub struct TextInput {
    chars: Vec<char>,
    /// The fixed end of the selection; equal to `caret` when nothing is selected.
    anchor: usize,
    caret: usize,
    /// First half of a surrogate pair, waiting for the second.
    high: Option<u16>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EditKey {
    Left,
    Right,
    Home,
    End,
    Backspace,
    Delete,
}

#[derive(PartialEq)]
enum Class {
    Space,
    Punctuation,
    Word,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_ascii_punctuation() && c != '_' {
        Class::Punctuation
    } else {
        Class::Word
    }
}

/// Characters drawn as part of the one before: accents, emoji modifiers, joiners.
fn extends(c: char) -> bool {
    matches!(c as u32,
        0x300..=0x36F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200C..=0x200D | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F
        | 0xE0100..=0xE01EF)
}

/// Two of these in a row make a flag.
fn is_flag_half(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

impl TextInput {
    /// Replaces everything; the caret goes to the end.
    pub fn set(&mut self, text: &str) {
        self.chars = text.chars().filter(|&c| c >= ' ').take(MAX_CHARS).collect();
        self.place(self.chars.len(), false);
    }
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }
    pub fn len(&self) -> usize {
        self.chars.len()
    }
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }
    /// The caret ends up at `to`.
    pub fn select(&mut self, from: usize, to: usize) {
        self.anchor = from.min(self.len());
        self.caret = to.min(self.len());
        self.high = None;
    }
    pub fn select_all(&mut self) {
        self.select(0, self.len());
    }
    /// Start and end, in order.
    pub fn selection(&self) -> (usize, usize) {
        (self.anchor.min(self.caret), self.anchor.max(self.caret))
    }
    pub fn caret(&self) -> usize {
        self.caret
    }
    /// The first `chars` characters, for measuring.
    pub fn prefix(&self, chars: usize) -> String {
        self.chars[..chars.min(self.len())].iter().collect()
    }
    pub fn selected(&self) -> String {
        let (a, b) = self.selection();
        self.chars[a..b].iter().collect()
    }

    /// Replaces the selection. `insert("")` deletes it.
    pub fn insert(&mut self, s: &str) {
        let (a, b) = self.selection();
        let room = MAX_CHARS.saturating_sub(self.len() - (b - a));
        let new: Vec<char> = s
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
            .take(room)
            .collect();
        self.high = None;
        if new.is_empty() && !s.is_empty() {
            return; // nothing usable: leave the selected text alone
        }
        let end = a + new.len();
        self.chars.splice(a..b, new);
        self.place(end, false);
    }

    /// One WM_CHAR value. True if the text changed.
    pub fn unit(&mut self, utf16: u16) -> bool {
        let high = self.high.take();
        let c = match utf16 {
            0xD800..=0xDBFF => {
                self.high = Some(utf16);
                return false;
            }
            0xDC00..=0xDFFF => {
                let Some(high) = high else { return false };
                char::decode_utf16([high, utf16]).next().and_then(|r| r.ok())
            }
            _ => char::from_u32(utf16 as u32),
        };
        let Some(c) = c.filter(|c| !c.is_control()) else { return false };
        let before = (self.len(), self.selection());
        self.insert(c.encode_utf8(&mut [0; 4]));
        before != (self.len(), self.selection())
    }

    /// `extend` is Shift, `word` is Ctrl. True if the text changed.
    pub fn key(&mut self, key: EditKey, extend: bool, word: bool) -> bool {
        self.high = None;
        let (a, b) = self.selection();
        let collapse = a != b && !extend && !word;
        let to = match key {
            EditKey::Home => 0,
            EditKey::End => self.len(),
            EditKey::Left if collapse => a,
            EditKey::Right if collapse => b,
            EditKey::Left => self.back(self.caret, word),
            EditKey::Right => self.forward(self.caret, word),
            EditKey::Backspace | EditKey::Delete => {
                let range = if a != b {
                    a..b
                } else if key == EditKey::Backspace {
                    self.back(a, word)..a
                } else {
                    a..self.forward(a, word)
                };
                let changed = !range.is_empty();
                let start = range.start;
                self.chars.drain(range);
                self.place(start, false);
                return changed;
            }
        };
        self.place(to, extend);
        false
    }

    pub fn click(&mut self, at: usize, extend: bool) {
        let mut at = at.min(self.len());
        while !self.is_boundary(at) {
            at -= 1;
        }
        self.place(at, extend);
    }

    /// Selects the word, gap or punctuation at a position (double click).
    pub fn select_word(&mut self, at: usize) {
        if self.is_empty() {
            return self.select(0, 0);
        }
        let at = at.min(self.len() - 1);
        let kind = class(self.chars[at]);
        let same = |i: usize| class(self.chars[i]) == kind;
        let (mut a, mut b) = (at, at + 1);
        while a > 0 && (same(a - 1) || !self.is_boundary(a)) {
            a -= 1;
        }
        while b < self.len() && (same(b) || !self.is_boundary(b)) {
            b += 1;
        }
        self.select(a, b);
    }

    fn place(&mut self, at: usize, extend: bool) {
        self.caret = at;
        if !extend {
            self.anchor = at;
        }
        self.high = None;
    }

    /// False inside something drawn as one symbol, such as a family emoji.
    fn is_boundary(&self, i: usize) -> bool {
        if i == 0 || i >= self.len() {
            return true;
        }
        let (before, after) = (self.chars[i - 1], self.chars[i]);
        if extends(after) || (before == '\u{200D}' && after as u32 >= 0x2190) {
            return false;
        }
        if is_flag_half(before) && is_flag_half(after) {
            let run = self.chars[..i].iter().rev().take_while(|c| is_flag_half(**c)).count();
            return run % 2 == 0;
        }
        true
    }

    fn back(&self, mut i: usize, word: bool) -> usize {
        if word {
            while i > 0 && class(self.chars[i - 1]) == Class::Space {
                i -= 1;
            }
            if i > 0 {
                let kind = class(self.chars[i - 1]);
                while i > 0 && class(self.chars[i - 1]) == kind {
                    i -= 1;
                }
            }
        } else {
            i = i.saturating_sub(1);
        }
        while !self.is_boundary(i) {
            i -= 1;
        }
        i
    }

    fn forward(&self, mut i: usize, word: bool) -> usize {
        let len = self.len();
        if word && i < len {
            let kind = class(self.chars[i]);
            while i < len && class(self.chars[i]) == kind {
                i += 1;
            }
            while i < len && class(self.chars[i]) == Class::Space {
                i += 1;
            }
        } else {
            i = (i + 1).min(len);
        }
        while !self.is_boundary(i) {
            i += 1;
        }
        i
    }
}

#[cfg(test)]
mod tests {
    use super::EditKey::*;
    use super::*;

    fn input(s: &str) -> TextInput {
        let mut t = TextInput::default();
        t.set(s);
        t
    }

    #[test]
    fn types_and_replaces() {
        let mut t = TextInput::default();
        for u in "hé😀".encode_utf16() {
            t.unit(u);
        }
        assert_eq!((t.text().as_str(), t.len(), t.caret()), ("hé😀", 3, 3));
        t.select(1, 3);
        assert_eq!((t.selected().as_str(), t.selection()), ("é😀", (1, 3)));
        t.insert("a\r\nb\t");
        assert_eq!((t.text().as_str(), t.caret(), t.selection()), ("hab", 3, (3, 3)));
        t.select(3, 1); // backwards
        assert_eq!((t.caret(), t.selection()), (1, (1, 3)));
        assert!(t.unit('b' as u16));
        assert_eq!(t.text(), "hb");
        t.select_all();
        t.insert("\n");
        assert_eq!(t.selected(), "hb", "a useless paste must not delete anything");
        t.insert("");
        assert!(t.is_empty());
    }

    #[test]
    fn ignores_control_codes_and_broken_pairs() {
        let mut t = input("x");
        for u in [8, 13, 27, 1, 127, 0x85, 0xDE00, 0xD83D] {
            assert!(!t.unit(u), "{u:x}");
        }
        assert!(t.unit('y' as u16)); // drops the lone first half
        assert!(!t.unit(0xDE00));
        assert_eq!(t.text(), "xy");
        t.unit(0xD83D);
        t.key(Home, false, false); // moving in between forgets it too
        assert!(!t.unit(0xDE00));
        assert_eq!(t.text(), "xy");
    }

    #[test]
    fn moves_and_selects() {
        let mut t = input("ab😀d");
        assert!(!t.key(Left, true, false));
        assert!(!t.key(Left, true, false));
        assert_eq!((t.selected().as_str(), t.caret()), ("😀d", 2));
        t.key(Right, false, false);
        assert_eq!((t.caret(), t.selection()), (4, (4, 4)));
        t.key(Home, true, false);
        assert_eq!(t.selection(), (0, 4));
        t.key(Left, false, false);
        assert_eq!(t.caret(), 0);
        t.key(Left, false, false);
        t.key(End, false, false);
        t.key(Right, false, false);
        assert_eq!(t.caret(), 4);
        t.click(1, false);
        t.click(99, true);
        assert_eq!((t.selection(), t.prefix(3).as_str(), t.prefix(99).len()), ((1, 4), "ab😀", 7));
    }

    #[test]
    fn deletes() {
        let mut t = input("a😀b");
        t.click(2, false);
        assert!(t.key(Backspace, false, false));
        assert_eq!((t.text().as_str(), t.caret()), ("ab", 1));
        assert!(t.key(Delete, false, false));
        assert!(!t.key(Delete, false, false));
        assert!(t.key(Backspace, false, false));
        assert!(!t.key(Backspace, false, true));
        assert!(!t.key(Delete, false, true));
        t.set("abcd");
        t.select(1, 3);
        assert!(t.key(Delete, false, false));
        assert_eq!(t.text(), "ad");
    }

    #[test]
    fn moves_and_deletes_by_word() {
        let mut t = input(r"C:\my files\été_1.txt");
        let mut stops = vec![];
        while t.caret() > 0 {
            t.key(Left, false, true);
            stops.push(t.caret());
        }
        assert_eq!(stops, [18, 17, 12, 11, 6, 3, 1, 0]);
        stops.clear();
        while t.caret() < t.len() {
            t.key(Right, false, true);
            stops.push(t.caret());
        }
        assert_eq!(stops, [1, 3, 6, 11, 12, 17, 18, 21]);
        t.set("one two  three");
        t.key(Backspace, false, true);
        assert_eq!(t.text(), "one two  ");
        t.key(Backspace, false, true);
        assert_eq!(t.text(), "one ");
        t.set("one two  three");
        t.click(4, false);
        t.key(Delete, false, true);
        assert_eq!(t.text(), "one three");
        t.key(Left, true, true);
        assert_eq!(t.selected(), "one ");
    }

    #[test]
    fn selects_words() {
        let mut t = input("my photo.jpg");
        for (at, want) in [(4, "photo"), (3, "photo"), (8, "."), (2, " "), (99, "jpg"), (0, "my")] {
            t.select_word(at);
            assert_eq!(t.selected(), want, "{at}");
        }
        t.set("");
        t.select_word(3);
        assert_eq!(t.selection(), (0, 0));
    }

    #[test]
    fn keeps_joined_emoji_whole() {
        // Family, thumbs-up with skin tone, two flags, keycap, accented e.
        for symbol in ["👨‍👩‍👧", "👍🏽", "❤️", "#️⃣", "e\u{301}", "🇩🇪"] {
            let mut t = input(&format!("a{symbol}b"));
            t.key(Left, false, false);
            t.key(Left, true, false);
            assert_eq!(t.selected(), symbol);
            t.click(2, false);
            assert_eq!(t.caret(), 1, "{symbol}");
            assert!(t.key(Delete, false, false));
            assert_eq!(t.text(), "ab");
        }
        let mut t = input("🇩🇪🇫🇷");
        t.key(Backspace, false, false);
        assert_eq!(t.text(), "🇩🇪");
        t.set("#️⃣");
        t.select_word(0);
        assert_eq!(t.selected(), "#️⃣");
        t.key(End, false, false);
        t.key(Left, false, true);
        assert_eq!(t.caret(), 0);
    }

    #[test]
    fn has_a_length_limit() {
        let mut t = input(&"x".repeat(MAX_CHARS + 5));
        t.insert("yy");
        assert_eq!(t.len(), MAX_CHARS);
        assert!(!t.unit('z' as u16));
        t.select(0, 2);
        t.insert("abc");
        assert_eq!((t.len(), t.prefix(3).as_str()), (MAX_CHARS, "abx"));
    }

    /// Random edits must never break the indexes or panic.
    #[test]
    fn survives_random_editing() {
        let pool: Vec<char> = "ab ._\\é😀👨\u{200D}👩\u{FE0F}🇩🇪\u{301}🏽".chars().collect();
        let mut t = TextInput::default();
        let mut seed = 12345u32;
        for _ in 0..100_000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (seed >> 8) as usize;
            let (extend, word, at) = (r & 1 != 0, r & 2 != 0, (r >> 8) % 40);
            let key = [Left, Right, Home, End, Backspace, Delete][(r >> 4) % 6];
            match (r >> 2) % 8 {
                0..=2 => t.insert(&pool[at % pool.len()].to_string()),
                3 => t.click(at, extend),
                4 => t.select(at, (r >> 14) % 40),
                5 => t.select_word(at),
                _ => {
                    let before = t.text();
                    assert_eq!(t.key(key, extend, word), before != t.text());
                }
            }
            assert!(t.caret() <= t.len() && t.selection().1 <= t.len());
        }
    }
}
