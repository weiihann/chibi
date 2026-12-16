//! Cursor-aware single-line text inputs and fixed-capacity zeroizing secret inputs.

use zeroize::{Zeroize, Zeroizing};

/// A single-line text input whose cursor stays on a valid UTF-8 character boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    cursor: usize,
}

impl TextInput {
    /// An empty text input with its cursor at byte 0.
    pub const fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
        }
    }

    /// The input text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the input holds no characters.
    pub const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The cursor's byte offset in [`Self::as_str`].
    #[allow(dead_code, reason = "part of the cursor input API and used in tests")]
    pub const fn cursor_byte(&self) -> usize {
        self.cursor
    }

    /// Splits the text into the slice before the cursor, the character at the cursor (if any),
    /// and the slice after that character.
    pub fn parts(&self) -> (&str, Option<char>, &str) {
        let before = &self.text[..self.cursor];
        let tail = &self.text[self.cursor..];
        match tail.chars().next() {
            Some(ch) => (before, Some(ch), &tail[ch.len_utf8()..]),
            None => (before, None, ""),
        }
    }

    /// Replaces the text and places the cursor at its end.
    #[allow(dead_code, reason = "used by tests and upcoming prefill callers")]
    pub fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
    }

    /// Empties the input and resets the cursor to 0, returning whether any text was removed.
    pub fn clear(&mut self) -> bool {
        if self.text.is_empty() {
            self.cursor = 0;
            return false;
        }
        self.text.clear();
        self.cursor = 0;
        true
    }

    /// Inserts `c` at the cursor and advances the cursor past it.
    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Inserts every non-control character from `raw` accepted by `accepts` at the cursor,
    /// returning whether the text changed.
    pub fn paste(&mut self, raw: &str, mut accepts: impl FnMut(char) -> bool) -> bool {
        let filtered: String = raw
            .chars()
            .filter(|&c| !c.is_control() && accepts(c))
            .collect();
        if filtered.is_empty() {
            return false;
        }
        self.text.insert_str(self.cursor, &filtered);
        self.cursor += filtered.len();
        true
    }

    /// Removes the character immediately before the cursor, returning whether the text changed.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = prev_char_boundary(&self.text, self.cursor);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
        true
    }

    /// Removes the character at the cursor, returning whether the text changed.
    pub fn delete(&mut self) -> bool {
        if self.cursor == self.text.len() {
            return false;
        }
        let next = next_char_boundary(&self.text, self.cursor);
        self.text.drain(self.cursor..next);
        true
    }

    /// Removes trailing whitespace before the cursor and the non-whitespace word preceding it,
    /// returning whether the text changed.
    pub fn erase_word(&mut self) -> bool {
        let keep = word_left_boundary(&self.text, self.cursor);
        if keep == self.cursor {
            return false;
        }
        self.text.drain(keep..self.cursor);
        self.cursor = keep;
        true
    }

    /// Removes all text from the cursor to the end, returning whether the text changed.
    pub fn erase_to_end(&mut self) -> bool {
        if self.cursor == self.text.len() {
            return false;
        }
        self.text.truncate(self.cursor);
        true
    }

    /// Moves the cursor one character left, returning whether it moved.
    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = prev_char_boundary(&self.text, self.cursor);
        true
    }

    /// Moves the cursor one character right, returning whether it moved.
    pub fn move_right(&mut self) -> bool {
        if self.cursor == self.text.len() {
            return false;
        }
        self.cursor = next_char_boundary(&self.text, self.cursor);
        true
    }

    /// Moves the cursor to the start of the word before it, returning whether it moved.
    pub fn move_word_left(&mut self) -> bool {
        let target = word_left_boundary(&self.text, self.cursor);
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Moves the cursor past the next word to the right, returning whether it moved.
    pub fn move_word_right(&mut self) -> bool {
        let target = word_right_boundary(&self.text, self.cursor);
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Moves the cursor to the start of the text, returning whether it moved.
    pub const fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    /// Moves the cursor to the end of the text, returning whether it moved.
    pub const fn move_end(&mut self) -> bool {
        if self.cursor == self.text.len() {
            return false;
        }
        self.cursor = self.text.len();
        true
    }
}

/// A fixed-capacity, non-reallocating, zeroizing secret input with a UTF-8 char-boundary cursor.
///
/// Intentionally neither `Debug` nor `Clone`: secret bytes never escape through formatting or
/// duplication, the backing buffer never reallocates, and every vacated byte is volatile-zeroized
/// immediately on edit.
pub struct SecretInput {
    buf: Zeroizing<Vec<u8>>,
    len: usize,
    cursor: usize,
}

impl SecretInput {
    /// Allocates a zero-filled secret buffer of fixed `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Zeroizing::new(vec![0u8; capacity]),
            len: 0,
            cursor: 0,
        }
    }

    /// The fixed byte capacity of the backing buffer.
    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// The current secret length in bytes.
    #[cfg(test)]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the input holds no bytes.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Pointer to the start of the fixed backing buffer.
    #[cfg(test)]
    pub fn as_ptr(&self) -> *const u8 {
        self.buf.as_ptr()
    }

    /// The cursor's byte offset in [`Self::as_str`].
    #[cfg(test)]
    pub const fn cursor_byte(&self) -> usize {
        self.cursor
    }

    /// The secret text as a UTF-8 slice.
    pub fn as_str(&self) -> &str {
        // Every write copies valid UTF-8 at a valid char boundary within `..self.len`.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    /// Character counts around the cursor as `(stars_before, has_char_at_cursor, stars_after)`,
    /// allowing rendering without exposing any secret bytes.
    pub fn masked_parts(&self) -> (usize, bool, usize) {
        let text = self.as_str();
        let before = text[..self.cursor].chars().count();
        let mut tail = text[self.cursor..].chars();
        let at_cursor = tail.next().is_some();
        let after = tail.count();
        (before, at_cursor, after)
    }

    /// Copies the secret into a fixed-capacity [`Zeroizing<String>`] and immediately wipes and
    /// resets this input while keeping its backing allocation intact.
    pub fn take_string(&mut self) -> Zeroizing<String> {
        let mut out = Zeroizing::new(String::with_capacity(self.buf.len()));
        out.push_str(self.as_str());
        self.clear();
        out
    }

    /// Volatile-zeroizes all secret bytes and resets length and cursor to 0, returning whether
    /// any bytes were cleared.
    pub fn clear(&mut self) -> bool {
        if self.len == 0 {
            self.cursor = 0;
            return false;
        }
        self.buf[..self.len].zeroize();
        self.len = 0;
        self.cursor = 0;
        true
    }

    /// Inserts `c` at the cursor if it fits within the fixed byte capacity, returning whether
    /// it was inserted.
    pub fn insert(&mut self, c: char) -> bool {
        let mut encoded = [0u8; 4];
        let bytes = c.encode_utf8(&mut encoded).as_bytes();
        let inserted = self.insert_bytes(bytes);
        encoded.zeroize();
        inserted
    }

    /// Pastes `raw` at the cursor within the fixed byte capacity, returning whether any
    /// characters were inserted.
    ///
    /// When `collapse_whitespace` is true (for multi-line BIP-39 recovery phrases), runs of
    /// whitespace and newlines collapse to a single `' '` and outer whitespace is trimmed unless
    /// needed to separate from adjacent text. When false (passwords and confirmation words),
    /// `\r`, `\n`, and all other control characters are stripped.
    pub fn paste(&mut self, raw: &str, collapse_whitespace: bool) -> bool {
        if !collapse_whitespace {
            let mut changed = false;
            for c in raw.chars().filter(|c| !c.is_control()) {
                if !self.insert(c) {
                    break;
                }
                changed = true;
            }
            return changed;
        }
        let has_prev = self.cursor > 0 && !self.as_str()[..self.cursor].ends_with(' ');
        let has_next = self.cursor < self.len && !self.as_str()[self.cursor..].starts_with(' ');
        let mut changed = false;
        let mut pending_space = false;
        let mut seen_non_ws = false;
        for c in raw.chars() {
            if c.is_whitespace() {
                if seen_non_ws || has_prev {
                    pending_space = true;
                }
                continue;
            }
            if c.is_control() {
                continue;
            }
            if pending_space {
                if !self.insert(' ') {
                    break;
                }
                changed = true;
                pending_space = false;
            }
            if !self.insert(c) {
                break;
            }
            changed = true;
            seen_non_ws = true;
        }
        if pending_space && seen_non_ws && has_next && self.insert(' ') {
            changed = true;
        }
        changed
    }

    /// Removes the character before the cursor and volatile-zeroizes vacated bytes.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = prev_char_boundary(self.as_str(), self.cursor);
        self.remove_range(prev, self.cursor)
    }

    /// Removes the character at the cursor and volatile-zeroizes vacated bytes.
    pub fn delete(&mut self) -> bool {
        if self.cursor == self.len {
            return false;
        }
        let next = next_char_boundary(self.as_str(), self.cursor);
        self.remove_range(self.cursor, next)
    }

    /// Removes trailing whitespace before the cursor and the word preceding it,
    /// volatile-zeroizing vacated bytes.
    pub fn erase_word(&mut self) -> bool {
        let keep = word_left_boundary(self.as_str(), self.cursor);
        self.remove_range(keep, self.cursor)
    }

    /// Removes bytes from the cursor to the end and volatile-zeroizes them.
    pub fn erase_to_end(&mut self) -> bool {
        self.remove_range(self.cursor, self.len)
    }

    /// Moves the cursor one character left, returning whether it moved.
    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = prev_char_boundary(self.as_str(), self.cursor);
        true
    }

    /// Moves the cursor one character right, returning whether it moved.
    pub fn move_right(&mut self) -> bool {
        if self.cursor == self.len {
            return false;
        }
        self.cursor = next_char_boundary(self.as_str(), self.cursor);
        true
    }

    /// Moves the cursor to byte 0, returning whether it moved.
    pub const fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    /// Moves the cursor to the end of the secret, returning whether it moved.
    pub const fn move_end(&mut self) -> bool {
        if self.cursor == self.len {
            return false;
        }
        self.cursor = self.len;
        true
    }

    /// Inserts valid UTF-8 `bytes` at `self.cursor` without reallocating.
    fn insert_bytes(&mut self, bytes: &[u8]) -> bool {
        let add = bytes.len();
        if add == 0 || self.len + add > self.buf.len() {
            return false;
        }
        self.buf
            .copy_within(self.cursor..self.len, self.cursor + add);
        self.buf[self.cursor..self.cursor + add].copy_from_slice(bytes);
        self.len += add;
        self.cursor += add;
        true
    }

    /// Removes valid UTF-8 char-boundary range `start..end`, shifts tail bytes left, and
    /// immediately volatile-zeroizes the vacated tail.
    fn remove_range(&mut self, start: usize, end: usize) -> bool {
        if start >= end || end > self.len {
            return false;
        }
        let old_len = self.len;
        let removed = end - start;
        self.buf.copy_within(end..old_len, start);
        let new_len = old_len - removed;
        self.buf[new_len..old_len].zeroize();
        self.len = new_len;
        if self.cursor > end {
            self.cursor -= removed;
        } else if self.cursor > start {
            self.cursor = start;
        }
        true
    }
}

/// Byte offset of the character immediately preceding `cursor` in `text`.
fn prev_char_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .char_indices()
        .next_back()
        .map_or(0, |(at, _)| at)
}

/// Byte offset immediately after the character at `cursor` in `text`.
fn next_char_boundary(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .chars()
        .next()
        .map_or(cursor, |c| cursor + c.len_utf8())
}

/// Byte offset of the start of the word before `cursor`, skipping trailing whitespace first.
fn word_left_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .trim_end_matches(char::is_whitespace)
        .trim_end_matches(|c: char| !c.is_whitespace())
        .len()
}

/// Byte offset immediately after the next word at or after `cursor`, skipping leading whitespace.
fn word_right_boundary(text: &str, cursor: usize) -> usize {
    let tail = &text[cursor..];
    let after_ws = tail.trim_start_matches(char::is_whitespace);
    let after_word = after_ws.trim_start_matches(|c: char| !c.is_whitespace());
    text.len() - after_word.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_input_moves_and_edits_on_utf8_char_boundaries() {
        let mut input = TextInput::new();
        assert!(input.is_empty());
        assert_eq!(input.parts(), ("", None, ""));
        assert!(!input.move_left());
        assert!(!input.move_right());
        assert!(!input.backspace());
        assert!(!input.delete());

        for c in "aéb".chars() {
            input.insert(c);
        }
        assert_eq!(input.as_str(), "aéb");
        assert_eq!(input.cursor_byte(), 4);
        assert_eq!(input.parts(), ("aéb", None, ""));

        assert!(input.move_left());
        assert_eq!(input.parts(), ("aé", Some('b'), ""));
        assert!(input.move_left());
        assert_eq!(input.parts(), ("a", Some('é'), "b"));

        input.insert('🦀');
        assert_eq!(input.as_str(), "a🦀éb");
        assert_eq!(input.parts(), ("a🦀", Some('é'), "b"));

        assert!(input.backspace());
        assert_eq!(input.as_str(), "aéb");
        assert_eq!(input.parts(), ("a", Some('é'), "b"));

        assert!(input.delete());
        assert_eq!(input.as_str(), "ab");
        assert_eq!(input.parts(), ("a", Some('b'), ""));

        assert!(input.move_home());
        assert_eq!(input.parts(), ("", Some('a'), "b"));
        assert!(!input.move_home());
        assert!(input.move_end());
        assert_eq!(input.parts(), ("ab", None, ""));
        assert!(!input.move_end());
    }

    #[test]
    fn text_input_word_motion_erase_word_kill_to_end_and_paste() {
        let mut input = TextInput::new();
        input.set("word1 word2 word3");
        assert!(input.move_word_left());
        assert_eq!(input.parts(), ("word1 word2 ", Some('w'), "ord3"));
        assert!(input.erase_word());
        assert_eq!(input.as_str(), "word1 word3");
        assert_eq!(input.parts(), ("word1 ", Some('w'), "ord3"));
        assert!(input.move_word_right());
        assert_eq!(input.parts(), ("word1 word3", None, ""));
        assert!(!input.move_word_right());

        assert!(input.move_home());
        assert!(input.move_word_right());
        assert_eq!(input.parts(), ("word1", Some(' '), "word3"));
        assert!(input.erase_to_end());
        assert_eq!(input.as_str(), "word1");
        assert!(!input.erase_to_end());

        assert!(input.paste(" \r\n0xabc\t", |c| !c.is_whitespace()));
        assert_eq!(input.as_str(), "word10xabc");
        assert!(!input.paste("\r\n\t", |_| true));

        assert!(input.clear());
        assert!(input.is_empty());
        assert!(!input.clear());
    }

    #[test]
    fn secret_input_keeps_a_fixed_pointer_and_zeroizes_every_vacated_byte() {
        let mut secret = SecretInput::with_capacity(32);
        let ptr = secret.as_ptr();
        let assert_zero_tail = |s: &SecretInput| {
            assert_eq!(s.as_ptr(), ptr);
            assert_eq!(s.capacity(), 32);
            assert!(
                s.buf[s.len..].iter().all(|&b| b == 0),
                "non-zero tail: {:?}",
                &s.buf[s.len..]
            );
        };

        assert!(secret.paste("alpha béta gamma", false));
        assert_eq!(secret.as_str(), "alpha béta gamma");
        assert_zero_tail(&secret);

        // Move left into the middle and backspace / delete / erase_word / erase_to_end.
        for _ in 0..6 {
            assert!(secret.move_left());
        }
        assert_eq!(secret.masked_parts(), (10, true, 5));
        assert!(secret.backspace());
        assert_eq!(secret.as_str(), "alpha bét gamma");
        assert_zero_tail(&secret);

        assert!(secret.delete());
        assert_eq!(secret.as_str(), "alpha bétgamma");
        assert_zero_tail(&secret);

        assert!(secret.erase_word());
        assert_eq!(secret.as_str(), "alpha gamma");
        assert_zero_tail(&secret);

        assert!(secret.erase_to_end());
        assert_eq!(secret.as_str(), "alpha ");
        assert_zero_tail(&secret);

        assert!(secret.move_home());
        assert_eq!(secret.masked_parts(), (0, true, 5));
        assert!(secret.insert('!'));
        assert_eq!(secret.as_str(), "!alpha ");
        assert!(secret.move_end());
        assert_eq!(secret.masked_parts(), (7, false, 0));

        let taken = secret.take_string();
        assert_eq!(taken.as_str(), "!alpha ");
        assert_eq!(taken.capacity(), 32);
        assert!(secret.is_empty());
        assert_eq!(secret.cursor_byte(), 0);
        assert_zero_tail(&secret);
    }

    #[test]
    fn secret_input_paste_collapses_multiline_phrases_and_strips_password_newlines() {
        let mut phrase = SecretInput::with_capacity(256);
        let multiline = "  test\ntest  test\r\n\ttest test test\ntest test test test test junk  \n";
        assert!(phrase.paste(multiline, true));
        assert_eq!(
            phrase.as_str(),
            "test test test test test test test test test test test junk"
        );
        assert_eq!(phrase.masked_parts(), (59, false, 0));

        // Pasting whitespace-only changes nothing.
        assert!(!phrase.paste("  \r\n\t  ", true));

        // Pasting mid-phrase preserves word separation without duplicating spaces.
        phrase.clear();
        assert!(phrase.paste("word1 word3", true));
        for _ in 0..6 {
            assert!(phrase.move_left());
        }
        assert!(phrase.paste("  word2\n", true));
        assert_eq!(phrase.as_str(), "word1 word2 word3");

        // Password paste strips newlines and control characters without collapsing spaces.
        let mut password = SecretInput::with_capacity(16);
        assert!(password.paste("pa  ss\r\n\x07word", false));
        assert_eq!(password.as_str(), "pa  ssword");

        // Fixed byte capacity stops cleanly without splitting UTF-8 or reallocating.
        let ptr = password.as_ptr();
        assert!(password.paste("éééééé", false));
        assert_eq!(password.as_ptr(), ptr);
        assert_eq!(password.len(), 16);
        assert_eq!(password.as_str(), "pa  sswordééé");
    }
}
