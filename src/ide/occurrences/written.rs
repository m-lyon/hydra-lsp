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
    /// The name is between these lines and columns, in a text with quotes or escapes. It cannot
    /// change, for this reason.
    Escaped {
        path: SystemPathBuf,
        start: (u32, u32),
        end: (u32, u32),
        reason: String,
    },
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
    /// The file does not have the text one character for one.
    Unclear {
        /// The place in a message.
        shown: String,
        /// `None` if the file is not on disk.
        path: Option<SystemPathBuf>,
        range: Range,
    },
}

impl Written {
    /// `text`, which `path` has at `range`. `shown` is `path` as a message shows it.
    pub(super) fn in_file(path: &SystemPath, shown: &str, text: &RangedText) -> Self {
        let RangedText { text, range } = text;
        let length = range.end.character.checked_sub(range.start.character);
        let is_same = range.start.line == range.end.line && length == Some(utf16_len(text));
        if !is_same {
            return Self::unclear(text, shown, Some(path), *range);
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
            return Self::unclear(&text.text, file.path(db).as_str(), None, text.range);
        };
        let shown = shown_path(db, python, path);
        match text_in(source_text(db, file).as_str(), text.range) {
            Some(found) if found == text.text => Self::in_file(path, &shown, text),
            _ => Self::unclear(&text.text, &shown, Some(path), text.range),
        }
    }

    /// `text`, whose characters are at `characters` of `path`.
    pub(super) fn at(path: &SystemPath, text: String, characters: Vec<(usize, Position)>) -> Self {
        let path = path.to_path_buf();
        let place = Place::File { path, characters };
        Self { text, place }
    }

    /// `text`, which is somewhere in `range` of the file `shown`.
    pub(super) fn unclear(
        text: &str,
        shown: &str,
        path: Option<&SystemPath>,
        range: Range,
    ) -> Self {
        Self {
            text: text.to_string(),
            place: Place::Unclear {
                shown: format!("{shown}:{}", range.start.line + 1),
                path: path.map(SystemPath::to_path_buf),
                range,
            },
        }
    }

    /// The file that has the text. `None` if the file is not on disk.
    pub(super) fn path(&self) -> Option<&SystemPath> {
        match &self.place {
            Place::File { path, .. } => Some(path),
            Place::Unclear { path, .. } => path.as_deref(),
        }
    }

    pub(super) fn site(&self, span: Span<usize>) -> Site {
        let text = &self.text[span.clone()];
        let (shown, place) = match &self.place {
            Place::File { path, characters } => {
                let index = |offset: usize| characters.partition_point(|(at, _)| *at < offset);
                let characters = &characters[index(span.start)..index(span.end)];
                let mut range = None;
                if let (Some((_, first)), Some((_, last))) = (characters.first(), characters.last())
                {
                    let width = text.chars().next_back().map_or(0, char::len_utf16) as u32;
                    let end = Position::new(last.line, last.character + width);
                    let is_whole = end.line == first.line
                        && end.character.checked_sub(first.character) == Some(utf16_len(text));
                    if is_whole {
                        return Site::text(path, Range::new(*first, end));
                    }
                    range = Some(Range::new(*first, end));
                }
                let line = range.map_or(1, |range| range.start.line + 1);
                (format!("{path}:{line}"), Some(path).zip(range))
            }
            Place::Unclear { shown, path, range } => {
                (shown.clone(), path.as_ref().map(|path| (path, *range)))
            }
        };
        let reason =
            format!("hydrust cannot change `{text}` at {shown}, because of its quotes or escapes");
        match place {
            Some((path, range)) => Site::Escaped {
                path: path.clone(),
                start: (range.start.line, range.start.character),
                end: (range.end.line, range.end.character),
                reason,
            },
            None => Site::Blocked(reason),
        }
    }
}

/// The text at `range`, a part of one line of `text`.
pub(crate) fn text_in(text: &str, range: Range) -> Option<&str> {
    let line = text.lines().nth(range.start.line as usize)?;
    let byte = |column: u32| utf16_col_to_byte_offset(line, column as usize);
    let span = byte(range.start.character)..byte(range.end.character);
    (range.start.line == range.end.line)
        .then(|| line.get(span))
        .flatten()
}

pub(crate) fn text_range(range: Range, lines: &LineIndex, text: &str) -> TextRange {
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
