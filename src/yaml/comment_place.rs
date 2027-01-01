//! What the text at the cursor completes in a `# hydrust:` or `# @package` comment.

use std::ops::Range as Span;

use tower_lsp::lsp_types::Position;

use super::comments::{
    FRAGMENT, IGNORE, RUN, directive_list_start, header_comments, split_top_level,
};
use super::completion::CompletedText;
use super::model::InstantiateDirectives;
use super::package::{PACKAGE_DIRECTIVE, header_line};
use super::position::{line_range, utf16_col_to_byte_offset, utf16_len};

/// What is written at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommentPlace {
    /// The name of a directive, one of `names`.
    Directive {
        text: CompletedText,
        names: &'static [&'static str],
    },
    /// A rule in `ignore[...]`. `written` has the other ones.
    IgnoredRule {
        text: CompletedText,
        written: Vec<String>,
    },
    Convert(CompletedText),
    Recursive(CompletedText),
    Run(RunText),
    /// The package in a `# @package` header.
    Package(CompletedText),
}

/// The text between the brackets of a `run` directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunText {
    pub(crate) text: String,
    /// The byte offset of the cursor in `text`.
    pub(crate) cursor: usize,
    start: Position,
}

const HEADER_NAMES: &[&str] = &[
    RUN,
    FRAGMENT,
    IGNORE,
    InstantiateDirectives::CONVERT,
    InstantiateDirectives::RECURSIVE,
];

impl CommentPlace {
    /// The place at `position` of the document `text`.
    pub(crate) fn at(text: &str, position: Position) -> Option<Self> {
        let line = text.lines().nth(position.line as usize)?;
        let cursor = Cursor {
            line,
            line_number: position.line,
            byte: utf16_col_to_byte_offset(line, position.character as usize),
        };
        match directive_list_start(line) {
            Some(list) => cursor.directive_place(text, list),
            None => cursor.package_place(text),
        }
    }
}

impl RunText {
    /// The argument that the cursor is in, also if it is empty. `None` inside quotes.
    pub(crate) fn argument_at_cursor(&self) -> Option<Span<usize>> {
        let (before, after) = self.text.split_at(self.cursor);
        let mut quote = None;
        let mut start = 0;
        for (index, ch) in before.char_indices() {
            match quote {
                Some(open) if ch == open => quote = None,
                Some(_) => {}
                None if ch == '\'' || ch == '"' => quote = Some(ch),
                None if ch.is_whitespace() => start = index + ch.len_utf8(),
                None => {}
            }
        }
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        quote.is_none().then_some(start..self.cursor + end)
    }

    /// The text from the byte `start` that the cursor is in. After the cursor, it has the
    /// characters for which `is_part` is true.
    pub(crate) fn completed(&self, start: usize, is_part: impl Fn(char) -> bool) -> CompletedText {
        let cursor = Cursor {
            line: &self.text,
            line_number: self.start.line,
            byte: self.cursor,
        };
        let mut text = cursor.completed(start, is_part);
        text.range.start.character += self.start.character;
        text.range.end.character += self.start.character;
        text
    }
}

struct Cursor<'a> {
    line: &'a str,
    line_number: u32,
    byte: usize,
}

impl Cursor<'_> {
    fn completed(&self, start: usize, is_part: impl Fn(char) -> bool) -> CompletedText {
        let written = &self.line[start..self.byte];
        let partial = written.trim_start();
        let start = self.byte - partial.len();
        let after = &self.line[self.byte..];
        let end = self.byte + after.find(|ch| !is_part(ch)).unwrap_or(after.len());
        let column = |byte| utf16_len(&self.line[..byte]);
        CompletedText {
            partial: partial.to_string(),
            range: line_range(self.line_number, column(start), column(end)),
            is_quoted: false,
            needs_space: false,
            needs_comma: false,
        }
    }

    /// The place in the list of directives that starts at the byte `list`.
    fn directive_place(&self, text: &str, list: usize) -> Option<CommentPlace> {
        let written = self.line.get(list..self.byte)?;
        let is_in_header = header_comments(text).any(|(line, _)| line == self.line_number);
        if !is_in_header && self.line.trim_start().starts_with('#') {
            return None;
        }
        let names = if is_in_header {
            HEADER_NAMES
        } else {
            &[IGNORE]
        };
        let is_name = |ch: char| ch.is_alphanumeric() || ['_', '-'].contains(&ch);
        let (offset, entry) = split_top_level(written).last()?;
        let start = list + offset;
        let Some((name, value)) = entry.split_once('[') else {
            let mut text = self.completed(start, is_name);
            text.needs_space = entry.is_empty();
            let is_one_name = text.partial.chars().all(is_name);
            return is_one_name.then_some(CommentPlace::Directive { text, names });
        };
        let name = name.trim();
        if !names.contains(&name) || closing_bracket(value).is_some() {
            return None;
        }
        let start = self.byte - value.len();
        let rest = &self.line[start..];
        let whole = &rest[..closing_bracket(rest).unwrap_or(rest.len())];
        match name {
            RUN => Some(CommentPlace::Run(RunText {
                text: whole.to_string(),
                cursor: value.len(),
                start: Position::new(self.line_number, utf16_len(&self.line[..start])),
            })),
            IGNORE => {
                let part = value.rfind(',').map_or(0, |comma| comma + 1);
                let after = &whole[value.len()..];
                let after = after.split_once(',').map_or("", |(_, after)| after);
                let others = value[..part].split(',').chain(after.split(','));
                let others = others.map(str::trim).filter(|rule| !rule.is_empty());
                Some(CommentPlace::IgnoredRule {
                    text: self.completed(start + part, is_name),
                    written: others.map(str::to_string).collect(),
                })
            }
            InstantiateDirectives::CONVERT => {
                Some(CommentPlace::Convert(self.completed(start, is_name)))
            }
            InstantiateDirectives::RECURSIVE => {
                Some(CommentPlace::Recursive(self.completed(start, is_name)))
            }
            _ => None,
        }
    }

    fn package_place(&self, text: &str) -> Option<CommentPlace> {
        let above = text.lines().take(self.line_number as usize);
        let mut above = above.filter(|line| !line.trim().is_empty());
        if !above.all(|line| header_line(line).is_some()) {
            return None;
        }
        header_line(self.line)?;
        let directive = self.line.find(PACKAGE_DIRECTIVE)? + PACKAGE_DIRECTIVE.len();
        let written = self.line.get(directive..self.byte)?;
        let package = written.trim_start_matches(' ');
        if package.len() == written.len() || package.contains([' ', '.']) {
            return None;
        }
        let text = self.completed(directive, |ch| !ch.is_whitespace());
        Some(CommentPlace::Package(text))
    }
}

/// The byte offset of the `]` that closes the bracket before `text`.
fn closing_bracket(text: &str) -> Option<usize> {
    let mut depth = 0;
    text.char_indices().find_map(|(index, ch)| {
        match ch {
            '[' => depth += 1,
            ']' if depth == 0 => return Some(index),
            ']' => depth -= 1,
            _ => {}
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The place at the cursor `|` of `text`, and the text that a completion replaces.
    fn place(text: &str) -> String {
        let before = text.split('|').next().unwrap();
        let line = before.matches('\n').count();
        let column = utf16_len(before.rsplit('\n').next().unwrap());
        let text = text.replacen('|', "", 1);
        let shown = |completed: &CompletedText| {
            let line = text.lines().nth(line).unwrap_or_default();
            let offset = |column: u32| utf16_col_to_byte_offset(line, column as usize);
            let range = completed.range;
            let replaced = &line[offset(range.start.character)..offset(range.end.character)];
            let space = if completed.needs_space { " space" } else { "" };
            format!("`{}` `{replaced}`{space}", completed.partial)
        };
        match CommentPlace::at(&text, Position::new(line as u32, column)) {
            None => "none".to_string(),
            Some(CommentPlace::Directive { text, names }) => {
                format!("{} names {}", names.len(), shown(&text))
            }
            Some(CommentPlace::IgnoredRule { text, written }) => {
                format!("rule {} {}", shown(&text), written.join(" "))
                    .trim_end()
                    .to_string()
            }
            Some(CommentPlace::Convert(text)) => format!("convert {}", shown(&text)),
            Some(CommentPlace::Recursive(text)) => format!("recursive {}", shown(&text)),
            Some(CommentPlace::Package(text)) => format!("package {}", shown(&text)),
            Some(CommentPlace::Run(run)) => match run.argument_at_cursor() {
                None => "run in quotes".to_string(),
                Some(argument) => {
                    let text = run.completed(argument.start, |ch| !ch.is_whitespace());
                    format!("run {} of `{}`", shown(&text), run.text)
                }
            },
        }
    }

    #[test]
    fn a_directive_is_at_the_cursor() {
        for (text, expected) in [
            ("# hydrust: |", "5 names `` ``"),
            ("# hydrust:|", "5 names `` `` space"),
            ("# hydrust: fr|ag", "5 names `fr` `frag`"),
            ("# hydrust: fragment, |", "5 names `` ``"),
            ("# hydrust: ignore[a, b], r|un[]", "5 names `r` `run`"),
            ("# hydrust: ignore[mi|ss-x]", "rule `mi` `miss-x`"),
            ("# hydrust: ignore[a-b, |, c]", "rule `` `` a-b c"),
            ("# hydrust: ignore[a,b|", "rule `b` `b` a"),
            ("# hydrust: convert[a|ll]", "convert `a` `all`"),
            ("# hydrust: recursive[|]", "recursive `` ``"),
            ("# 😀 # hydrust: ignore[a|]", "rule `a` `a`"),
            ("a: 1  # hydrust: |", "1 names `` ``"),
            ("a: 1  # hydrust: ignore[|]", "rule `` ``"),
            ("a: 1  # hydrust: run[|]", "none"),
            ("a: 1\n# hydrust: |", "none"),
            ("# hydrust: ignore[a]|", "none"),
            ("# hydrust: ignore a|", "none"),
            ("# hydrust: other[|]", "none"),
            ("# hydr|ust: run", "none"),
        ] {
            assert_eq!(place(text), expected, "{text}");
        }
    }

    #[test]
    fn an_argument_of_a_run_directive_is_at_the_cursor() {
        for (text, expected) in [
            ("run[|]", "run `` `` of ``"),
            ("run[-cn a d|b=1 x=2]", "run `d` `db=1` of `-cn a db=1 x=2`"),
            ("run[a=[1,2] b=|", "run `b=` `b=` of `a=[1,2] b=`"),
            ("run[a='😀 x' b=|]", "run `b=` `b=` of `a='😀 x' b=`"),
            ("run[a='b |c']", "run in quotes"),
        ] {
            assert_eq!(place(&format!("# hydrust: {text}")), expected, "{text}");
        }
    }

    #[test]
    fn the_package_is_at_the_cursor_in_a_header() {
        for (text, expected) in [
            ("# @package |", "package `` ``"),
            ("# @package _gl|obal_\na: 1", "package `_gl` `_global_`"),
            ("\n# @x y\n#@package  _|", "package `_` `_`"),
            ("# @package|", "none"),
            ("# @package a.|", "none"),
            ("# @package a |", "none"),
            ("# note\n# @package |", "none"),
            ("a: 1\n# @package |", "none"),
        ] {
            assert_eq!(place(text), expected, "{text}");
        }
    }
}
