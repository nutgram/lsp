//! Conversion between byte offsets and LSP positions (UTF-16 based).

use tower_lsp_server::ls_types::{Position, Range};

#[derive(Debug, Clone)]
pub struct LineIndex {
    line_starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut line_starts = vec![0];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Self { line_starts }
    }

    /// Byte offset -> LSP position.
    pub fn position(&self, text: &str, offset: usize) -> Position {
        let offset = clamp_to_char_boundary(text, offset.min(text.len()));
        let line = match self.line_starts.binary_search(&offset) {
            Ok(l) => l,
            Err(l) => l - 1,
        };
        let start = self.line_starts[line];
        let character: usize = text[start..offset].chars().map(|c| c.len_utf16()).sum();
        Position::new(line as u32, character as u32)
    }

    /// LSP position -> byte offset.
    pub fn offset(&self, text: &str, pos: Position) -> usize {
        let line = pos.line as usize;
        if line >= self.line_starts.len() {
            return text.len();
        }
        let start = self.line_starts[line];
        let end = self
            .line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(text.len());
        let mut utf16 = 0usize;
        for (i, c) in text[start..end].char_indices() {
            if utf16 >= pos.character as usize || c == '\n' {
                return start + i;
            }
            utf16 += c.len_utf16();
        }
        end
    }

    pub fn range(&self, text: &str, start: usize, end: usize) -> Range {
        Range::new(self.position(text, start), self.position(text, end))
    }
}

fn clamp_to_char_boundary(text: &str, mut offset: usize) -> usize {
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let text = "<?php\n$à = 'è';\nfoo";
        let li = LineIndex::new(text);
        let p = li.position(text, text.find("'è'").unwrap());
        assert_eq!(p, Position::new(1, 5));
        assert_eq!(li.offset(text, p), text.find("'è'").unwrap());
        assert_eq!(li.offset(text, Position::new(2, 3)), text.len());
    }
}
