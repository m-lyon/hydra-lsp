//! Positions in a YAML document. saphyr counts columns in code points, and the LSP
//! counts them in UTF-16 units.

use saphyr::MarkedYamlOwned;
use saphyr_parser::Marker;
use tower_lsp::lsp_types::{Position, Range};

/// Whether `position` is in `range` or at one of its ends.
pub(crate) fn contains(range: Range, position: Position) -> bool {
    range.start <= position && position <= range.end
}

/// The columns `start` to `end` of the line `line`.
pub(crate) fn line_range(line: u32, start: u32, end: u32) -> Range {
    Range::new(Position::new(line, start), Position::new(line, end))
}

/// Convert an LSP column (`Position::character`, UTF-16 units) into a UTF-8 byte offset
/// within `line`, clamped to the end of the line and always landing on a
/// `char` boundary.
///
/// The server defaults to receiving UTF-16 units from the client. Indexing a Rust
/// `str` requires a byte offset, so passing `Position::character` straight
/// into a slice produces wrong results whenever a multi-byte character precedes
/// the cursor. This walks the line accumulating each character's UTF-16 length until
/// it reaches `utf16_col`, returning the byte index at that point.
pub(crate) fn utf16_col_to_byte_offset(line: &str, utf16_col: usize) -> usize {
    let mut utf16_seen = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        if utf16_seen >= utf16_col {
            return byte_idx;
        }
        utf16_seen += ch.len_utf16();
    }
    line.len()
}

/// UTF-16 code-unit length of `s`.
///
/// The server defaults to UTF-16 units. Rust's `str::len()` is bytes, which diverges for
/// any non-ASCII content, so column/length math must go through this instead.
pub(crate) fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// Convert a saphyr column (a Unicode scalar / codepoint (cp) count) on 0-indexed line
/// `line0` into a UTF-16 column.
///
/// saphyr reports both `Marker::col()` and `Marker::index()` in codepoints,
/// but the default server encoding is UTF-16, where astral-plane characters
/// (codepoints >= U+10000) count as two units. Columns past the end of the
/// line are extended 1:1 (there is no text there to measure).
///
/// `lines` is the document pre-split with `str::lines()` (built once per parse),
/// so each call is O(`cp_col`) rather than rescanning the document from the top.
pub(crate) fn cp_to_utf16_col(lines: &[&str], line0: u32, cp_col: u32) -> u32 {
    let line = lines.get(line0 as usize).copied().unwrap_or("");
    let bytes = line.as_bytes();
    // Every value on a long flow line is measured from its start, so ASCII text takes a fast
    // path: there, code points and UTF-16 units are both bytes.
    if bytes[..bytes.len().min(cp_col as usize)].is_ascii() {
        return cp_col;
    }
    let mut chars = line.chars();
    let mut utf16 = 0u32;
    for _ in 0..cp_col {
        match chars.next() {
            Some(c) => utf16 += c.len_utf16() as u32,
            None => utf16 += 1,
        }
    }
    utf16
}

/// Convert saphyr's 1-based marker line to the 0-based line the LSP wants.
///
/// A node saphyr gives no position, such as a bad value, reports line 0.
/// Subtracting one from it would underflow, so it falls back to `enclosing`,
/// the line of the nearest node that does carry a position.
pub(crate) fn marker_to_line0(marker_line: usize, enclosing: u32) -> u32 {
    match marker_line.checked_sub(1) {
        Some(line) => line as u32,
        None => enclosing,
    }
}

/// One dotted segment of a `_target_` value. `start` and `len` are UTF-16
/// offsets within the value; `byte_end` is the byte offset where it ends.
pub(crate) struct TargetSegment<'a> {
    pub(crate) text: &'a str,
    pub(crate) start: u32,
    pub(crate) len: u32,
    pub(crate) byte_end: usize,
}

/// The dotted segments of a `_target_` value, empty ones included.
pub(crate) fn target_segments(value: &str) -> impl Iterator<Item = TargetSegment<'_>> {
    let mut start = 0u32;
    let mut byte_end = 0usize;
    value.split('.').map(move |text| {
        let len = utf16_len(text);
        let segment = TargetSegment {
            text,
            start,
            len,
            byte_end: byte_end + text.len(),
        };
        start += len + 1;
        byte_end += text.len() + 1;
        segment
    })
}

/// The position of a `key: value` mapping entry: the key's 0-based line and
/// UTF-16 columns on that line for the key's start and the value's extent.
#[derive(Debug, Clone, Copy)]
pub(super) struct EntrySpan {
    pub(super) line: u32,
    pub(super) key_start: u32,
    pub(super) value_start: u32,
    pub(super) value_end: u32,
}

/// Where a `key: value` mapping entry sits. A value that is not wholly on the
/// key's line, such as a block collection, gets `0..0`.
///
/// Every caller passes a scalar key, which saphyr always positions; the
/// fallback to line 0 only keeps an unpositioned key from underflowing.
pub(super) fn entry_span(
    key: &MarkedYamlOwned,
    value: &MarkedYamlOwned,
    lines: &[&str],
) -> EntrySpan {
    let line = marker_to_line0(key.span.start.line(), 0);
    let value_range = node_lsp_range(value, lines, line);
    let (value_start, value_end) = if value_range.start.line == line && value_range.end.line == line
    {
        (value_range.start.character, value_range.end.character)
    } else {
        (0, 0)
    };
    EntrySpan {
        line,
        key_start: cp_to_utf16_col(lines, line, key.span.start.col() as u32),
        value_start,
        value_end,
    }
}

/// The source range of `node` as `(0-based line, UTF-16 start col, UTF-16 end col)`, for a
/// node on one line. A node that spans lines gets an empty range at its start.
pub(super) fn node_range(
    node: &MarkedYamlOwned,
    lines: &[&str],
    enclosing: u32,
) -> (u32, u32, u32) {
    let range = node_lsp_range(node, lines, enclosing);
    let start = range.start.character;
    let end = if range.end.line == range.start.line {
        range.end.character
    } else {
        start
    };
    (range.start.line, start, end)
}

/// The source range of `node`, with UTF-16 columns.
pub(super) fn node_lsp_range(node: &MarkedYamlOwned, lines: &[&str], enclosing: u32) -> Range {
    let position = |marker: Marker| {
        let line = marker_to_line0(marker.line(), enclosing);
        Position::new(line, cp_to_utf16_col(lines, line, marker.col() as u32))
    };
    Range::new(position(node.span.start), position(node.span.end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cp_to_utf16_col() {
        let lines = ["abc", "ab😀cd", "é: 1"];
        assert_eq!(cp_to_utf16_col(&lines, 0, 2), 2);
        // Past the end of the line, and on a line that does not exist.
        assert_eq!(cp_to_utf16_col(&lines, 0, 5), 5);
        assert_eq!(cp_to_utf16_col(&lines, 9, 4), 4);
        // Before, just after and past the end after a character of two UTF-16 units.
        assert_eq!(cp_to_utf16_col(&lines, 1, 2), 2);
        assert_eq!(cp_to_utf16_col(&lines, 1, 3), 4);
        assert_eq!(cp_to_utf16_col(&lines, 1, 7), 8);
        // Two bytes, and one UTF-16 unit.
        assert_eq!(cp_to_utf16_col(&lines, 2, 3), 3);
    }

    #[test]
    fn test_utf16_col_to_byte_offset() {
        // Pure ASCII: UTF-16 column == byte offset.
        assert_eq!(utf16_col_to_byte_offset("hidden", 3), 3);
        // `é` is one UTF-16 unit but two UTF-8 bytes, so columns past it map
        // to a larger byte offset.
        let line = "  café: 256";
        assert_eq!(utf16_col_to_byte_offset(line, 6), 7); // the ':' byte
        // Past the end clamps to the byte length (and stays on a boundary).
        assert_eq!(utf16_col_to_byte_offset(line, 999), line.len());
        // Emoji (non-BMP): two UTF-16 units, four UTF-8 bytes.
        let emoji = "ab😀cd";
        assert_eq!(utf16_col_to_byte_offset(emoji, 2), 2); // before the emoji
        assert_eq!(utf16_col_to_byte_offset(emoji, 4), 6); // after the emoji ('c')
    }
}
