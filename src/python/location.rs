//! Places in Python files.

use ruff_db::files::File;
use ruff_db::system::SystemPathBuf;
use ruff_source_file::{LineIndex, PositionEncoding};
use ruff_text_size::TextRange;
use tower_lsp::lsp_types::{Position, Range};

/// A class, by the file that defines it and its name there.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClassRef {
    pub file: File,
    pub name: String,
}

/// A place in a Python file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonLocation {
    pub file: File,
    pub path: SystemPathBuf,
    pub range: Range,
}

/// `range` with the zero-based lines and the UTF-16 columns of the client.
pub(crate) fn lsp_range(range: TextRange, lines: &LineIndex, text: &str) -> Range {
    let position = |offset| {
        let place = lines.source_location(offset, text, PositionEncoding::Utf16);
        Position::new(
            place.line.to_zero_indexed() as u32,
            place.character_offset.to_zero_indexed() as u32,
        )
    };
    Range::new(position(range.start()), position(range.end()))
}
