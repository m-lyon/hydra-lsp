//! Text with the place where a file writes it.

use std::ops::Range as Span;

use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_source_file::{LineIndex, OneIndexed, PositionEncoding, SourceLocation};
use ruff_text_size::TextRange;
use tower_lsp::lsp_types::{Position, Range};

use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::python::environment::PythonConfig;
use crate::python::names::Symbol;
use crate::yaml::{RangedText, utf16_col_to_byte_offset, utf16_len};

/// A place that has or gives a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Site {
    Text {
        path: SystemPathBuf,
        line: u32,
        start: u32,
        end: u32,
    },
    Directory(SystemPathBuf),
    File(SystemPathBuf),
    /// The name cannot change, for this reason.
    Blocked(String),
    /// A `store` call that hydrust cannot read.
    Call(String),
    /// An entry of a defaults list whose option contains the name of this option.
    Dependent(String),
    /// The call of this `_target_` takes the argument with its `**kwargs`.
    Variadic(String),
    /// It joins a key and a name of the Python code.
    Symbol(Symbol),
    /// It joins two names that change together.
    Link(SystemPathBuf, String, usize),
}

impl Site {
    pub(super) fn text(path: &SystemPath, range: Range) -> Self {
        Self::Text {
            path: path.to_path_buf(),
            line: range.start.line,
            start: range.start.character,
            end: range.end.character,
        }
    }
}

/// A text, and where each of its characters is.
#[derive(Debug, Clone)]
pub(super) struct Written {
    pub(super) text: String,
    place: Place,
}

#[derive(Debug, Clone)]
enum Place {
    File {
        path: SystemPathBuf,
        /// The start of each character, with its byte offset in the text.
        characters: Vec<(usize, Position)>,
    },
    /// The file does not have the text one character for one. The message says where it is.
    Unclear(String),
}

impl Written {
    /// `text`, which `path` has at `range`. `shown` is `path` as a message shows it.
    pub(super) fn in_file(path: &SystemPath, shown: &str, text: &RangedText) -> Self {
        let RangedText { text, range } = text;
        let length = range.end.character.checked_sub(range.start.character);
        let is_same = range.start.line == range.end.line && length == Some(utf16_len(text));
        if !is_same {
            return Self::unclear(text, shown, range.start.line);
        }
        let mut position = range.start;
        let characters = text.char_indices().map(|(offset, character)| {
            let start = position;
            position.character += character.len_utf16() as u32;
            (offset, start)
        });
        let characters = characters.collect();
        Self::at(path, text.clone(), characters)
    }

    /// `text`, which the Python file `file` has at its range.
    pub(super) fn in_python(
        db: &HydraDatabase,
        python: PythonConfig,
        file: File,
        text: &RangedText,
    ) -> Self {
        let Some(path) = file.path(db).as_system_path() else {
            return Self::unclear(&text.text, file.path(db).as_str(), text.range.start.line);
        };
        let shown = shown_path(db, python, path);
        match text_in(source_text(db, file).as_str(), text.range) {
            Some(found) if found == text.text => Self::in_file(path, &shown, text),
            _ => Self::unclear(&text.text, &shown, text.range.start.line),
        }
    }

    /// `text`, whose characters are at `characters` of `path`.
    pub(super) fn at(path: &SystemPath, text: String, characters: Vec<(usize, Position)>) -> Self {
        let path = path.to_path_buf();
        let place = Place::File { path, characters };
        Self { text, place }
    }

    pub(super) fn unclear(text: &str, shown: &str, line: u32) -> Self {
        Self {
            text: text.to_string(),
            place: Place::Unclear(format!("{shown}:{}", line + 1)),
        }
    }

    pub(super) fn site(&self, span: Span<usize>) -> Site {
        let text = &self.text[span.clone()];
        let shown = match &self.place {
            Place::File { path, characters } => {
                let index = |offset: usize| characters.partition_point(|(at, _)| *at < offset);
                let characters = &characters[index(span.start)..index(span.end)];
                if let (Some((_, first)), Some((_, last))) = (characters.first(), characters.last())
                {
                    let width = text.chars().next_back().map_or(0, char::len_utf16) as u32;
                    let end = Position::new(last.line, last.character + width);
                    let is_whole = end.line == first.line
                        && end.character.checked_sub(first.character) == Some(utf16_len(text));
                    if is_whole {
                        return Site::text(path, Range::new(*first, end));
                    }
                }
                let line = characters.first().map_or(1, |(_, start)| start.line + 1);
                format!("{path}:{line}")
            }
            Place::Unclear(shown) => shown.clone(),
        };
        Site::Blocked(format!(
            "hydrust cannot change `{text}` at {shown}, because of its quotes or escapes"
        ))
    }
}

/// The text at `range`, a part of one line of `text`.
pub(super) fn text_in(text: &str, range: Range) -> Option<&str> {
    let line = text.lines().nth(range.start.line as usize)?;
    let byte = |column: u32| utf16_col_to_byte_offset(line, column as usize);
    let span = byte(range.start.character)..byte(range.end.character);
    (range.start.line == range.end.line)
        .then(|| line.get(span))
        .flatten()
}

pub(super) fn text_range(range: Range, lines: &LineIndex, text: &str) -> TextRange {
    let offset = |position: Position| {
        let location = SourceLocation {
            line: OneIndexed::from_zero_indexed(position.line as usize),
            character_offset: OneIndexed::from_zero_indexed(position.character as usize),
        };
        lines.offset(location, text, PositionEncoding::Utf16)
    };
    TextRange::new(offset(range.start), offset(range.end))
}

/// The bytes of `part` in `text`, which it is a slice of.
pub(super) fn span_in(text: &str, part: &str) -> Span<usize> {
    let start = part.as_ptr() as usize - text.as_ptr() as usize;
    start..start + part.len()
}
