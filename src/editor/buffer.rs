//! UTF-8 and display-width safe line buffer (`unicode-width` aware).
//!
//! Avoids byte-index slicing so Turkish and multi-byte UTF-8 characters can
//! never trigger slice panics.

/// Line buffer maintaining character vector and cursor character offset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineBuffer {
    chars: Vec<char>,
    cursor: usize,
}

impl LineBuffer {
    /// Creates an empty line buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the buffer content as a `String`.
    #[must_use]
    pub fn as_string(&self) -> String {
        self.chars.iter().collect()
    }

    /// Returns the cursor position in Unicode scalar values (`char` count).
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Returns the total length in Unicode scalar values (`char` count).
    #[must_use]
    pub fn len_chars(&self) -> usize {
        self.chars.len()
    }

    /// Returns `true` if the buffer contains no characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// Returns the number of characters to the right of the cursor.
    #[must_use]
    pub fn chars_after_cursor(&self) -> usize {
        self.chars.len().saturating_sub(self.cursor)
    }

    /// Inserts a Unicode scalar value at the cursor and advances the cursor.
    pub fn insert_char(&mut self, ch: char) {
        let pos = self.cursor.min(self.chars.len());
        self.chars.insert(pos, ch);
        self.cursor = pos + 1;
    }

    /// Deletes the character immediately before the cursor, returning `true` if changed.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 || self.cursor > self.chars.len() {
            return false;
        }
        let remove_idx = self.cursor - 1;
        self.chars.remove(remove_idx);
        self.cursor = remove_idx;
        true
    }

    /// Deletes the character at the cursor, returning `true` if changed.
    pub fn delete_char(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        self.chars.remove(self.cursor);
        true
    }

    /// Moves the cursor one character left, returning `true` if moved.
    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        true
    }

    /// Moves the cursor one character right, returning `true` if moved.
    pub fn move_right(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        self.cursor += 1;
        true
    }

    /// Moves the cursor to the start of the line.
    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    /// Moves the cursor to the end of the line.
    pub fn move_end(&mut self) {
        self.cursor = self.chars.len();
    }

    /// Clears all characters and resets the cursor to zero.
    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    /// Replaces the whole line with `text` and places the cursor at the end.
    pub fn set_text(&mut self, text: &str) {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
    }

    /// Appends `text` at the end of the line and places the cursor at the end.
    pub fn push_str_end(&mut self, text: &str) {
        self.chars.extend(text.chars());
        self.cursor = self.chars.len();
    }

    /// Replaces Unicode scalar range `[start_char..end_char)` with `replacement`
    /// and moves the cursor right after the inserted replacement. A cursor further
    /// right than the replaced range stays on the same character.
    pub fn replace_char_range(&mut self, start_char: usize, end_char: usize, replacement: &str) {
        let start = start_char.min(self.chars.len());
        let end = end_char.min(self.chars.len()).max(start);
        let rep_chars: Vec<char> = replacement.chars().collect();
        let rep_len = rep_chars.len();
        self.chars.splice(start..end, rep_chars);
        self.cursor = if self.cursor > end {
            self.cursor - end + start + rep_len
        } else {
            start + rep_len
        };
    }

    /// Returns the display column width of the whole line.
    #[must_use]
    pub fn display_width(&self) -> usize {
        self.chars
            .iter()
            .map(|&ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0))
            .sum()
    }

    /// Returns the display column width from line start up to the cursor.
    #[must_use]
    pub fn cursor_display_width(&self) -> usize {
        self.chars
            .iter()
            .take(self.cursor)
            .map(|&ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_turkish_utf8_editing_and_cursor_math() {
        let mut buf = LineBuffer::new();
        for ch in "şişli".chars() {
            buf.insert_char(ch);
        }
        assert_eq!(buf.len_chars(), 5);
        assert_eq!(buf.cursor(), 5);
        assert_eq!(buf.chars_after_cursor(), 0);

        assert!(buf.move_left());
        assert!(buf.move_left());
        assert_eq!(buf.chars_after_cursor(), 2);

        buf.insert_char('ğ');
        assert_eq!(buf.as_string(), "şişğli");
        assert_eq!(buf.cursor(), 4);
        assert_eq!(buf.chars_after_cursor(), 2);

        assert!(buf.backspace());
        assert_eq!(buf.as_string(), "şişli");
        assert!(buf.delete_char());
        assert_eq!(buf.as_string(), "şişi");

        buf.move_home();
        assert_eq!(buf.cursor(), 0);
        buf.move_end();
        assert_eq!(buf.cursor(), 4);
        assert_eq!(buf.display_width(), 4);

        buf.clear();
        assert!(buf.is_empty());
        assert_eq!(buf.cursor(), 0);

        buf.set_text("cat dsoace9/reps");
        buf.replace_char_range(4, 16, "dspace9/repos/");
        assert_eq!(buf.as_string(), "cat dspace9/repos/");
        assert_eq!(buf.cursor(), buf.len_chars());

        buf.set_text("ls srvv /etc");
        assert!(buf.move_left());
        buf.replace_char_range(3, 7, "srv/");
        assert_eq!(buf.as_string(), "ls srv/ /etc");
        assert_eq!(buf.chars_after_cursor(), 1);
        buf.replace_char_range(0, 2, "tree");
        assert_eq!(buf.chars_after_cursor(), 1);
    }
}
