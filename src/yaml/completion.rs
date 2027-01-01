//! What the text at the cursor completes, on a line that can be half written.

use std::ops::Range as ByteRange;

use tower_lsp::lsp_types::{Position, Range};

use super::detect::value_after_key;
use super::keywords::DEFAULTS_KEY;
use super::position::{line_range, utf16_col_to_byte_offset, utf16_len};

/// What is written at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionPlace {
    /// The key of a mapping entry.
    Key {
        text: CompletedText,
        has_colon: bool,
    },
    /// The value of the entry with this key.
    Value {
        key: String,
        key_start: Position,
        text: CompletedText,
    },
    /// An entry of the defaults list of the document.
    Default(DefaultPlace),
}

/// The text that a completion replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedText {
    /// The part before the cursor, without an opening quote.
    pub partial: String,
    /// The part before and after the cursor, without quotes.
    pub range: Range,
    pub is_quoted: bool,
    /// Whether the text must start with a space, because it is directly after a colon.
    pub needs_space: bool,
    /// Whether the next entry of a flow mapping follows without a comma.
    pub needs_comma: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultPlace {
    /// The name of a config or of a group. `takes_group` if it follows `optional` or `override`.
    Name {
        text: CompletedText,
        takes_group: bool,
        has_colon: bool,
    },
    /// The option of a group.
    Option { group: String, text: CompletedText },
}

/// A change of one line that makes a half-written document parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineEdit {
    pub range: LineColumns,
    pub inserts: Inserted,
    /// Whether a comma follows the inserted text.
    pub adds_comma: bool,
}

/// The UTF-16 columns `start` to `end` of a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineColumns {
    pub line: u32,
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Inserted {
    Nothing,
    /// [`COMPLETED_KEY`].
    Key,
    /// [`COMPLETED_KEY`] and a colon.
    KeyWithColon,
}

/// The key that a [`LineEdit`] writes in place of the one that is being completed.
const COMPLETED_KEY: &str = "__hydrust_completed_key__";

impl CompletionPlace {
    /// The place at `position` of the document `text`.
    pub fn at(text: &str, position: Position) -> Option<Self> {
        let lines: Vec<&str> = text.lines().collect();
        let line_index = position.line as usize;
        // `lines` leaves out an empty last line.
        let line = lines.get(line_index).copied().unwrap_or_default();
        let cursor = utf16_col_to_byte_offset(line, position.character as usize);
        let above = &lines[..lines.len().min(line_index)];
        let below = lines.get(line_index + 1..).unwrap_or_default();
        let written = Written::on(line, cursor, above, below)?;
        if let Some(list) = DefaultsLines::above(above, line) {
            return written.default_place(list).map(Self::Default);
        }
        written.entry_place()
    }

    /// The edit with which the document parses, and has the entry at the cursor.
    pub fn edit(&self, text: &str, line: u32) -> LineEdit {
        let columns = |range: Range| LineColumns {
            line: range.start.line,
            start: range.start.character,
            end: range.end.character,
        };
        match self {
            Self::Key { text, has_colon } => LineEdit {
                range: columns(text.range),
                inserts: match has_colon {
                    true => Inserted::Key,
                    false => Inserted::KeyWithColon,
                },
                adds_comma: text.needs_comma && !has_colon,
            },
            Self::Value { text, .. } => {
                let quote = u32::from(text.is_quoted);
                let mut range = columns(text.range);
                range.start -= quote;
                LineEdit {
                    range: LineColumns {
                        end: range.end + quote,
                        ..range
                    },
                    inserts: Inserted::Nothing,
                    adds_comma: text.needs_comma,
                }
            }
            Self::Default(_) => LineEdit {
                range: LineColumns {
                    line,
                    start: 0,
                    end: utf16_len(text.lines().nth(line as usize).unwrap_or_default()),
                },
                inserts: Inserted::Nothing,
                adds_comma: false,
            },
        }
    }
}

impl LineEdit {
    pub fn apply(&self, text: &str) -> String {
        let mut lines: Vec<&str> = text.split('\n').collect();
        let Some(line) = lines.get_mut(self.range.line as usize) else {
            return text.to_string();
        };
        let start = utf16_col_to_byte_offset(line, self.range.start as usize);
        let end = utf16_col_to_byte_offset(line, self.range.end as usize).max(start);
        let (key, colon) = match self.inserts {
            Inserted::Nothing => ("", ""),
            Inserted::Key => (COMPLETED_KEY, ""),
            Inserted::KeyWithColon => (COMPLETED_KEY, ": "),
        };
        let comma = if self.adds_comma { "," } else { "" };
        let edited = format!("{}{key}{colon}{comma}{}", &line[..start], &line[end..]);
        *line = &edited;
        lines.join("\n")
    }

    /// Where the edited text starts.
    pub fn start(&self) -> Position {
        Position::new(self.range.line, self.range.start)
    }
}

/// The defaults list that a line is in.
struct DefaultsLines {
    /// The group of the entry above that the line gives an option of: `db` for a line `- mysql`
    /// below `- db:`.
    option_of: Option<String>,
}

impl DefaultsLines {
    /// The defaults list that `line` is an item of, below the lines `above`.
    fn above(above: &[&str], line: &str) -> Option<Self> {
        if value_after_key(line, DEFAULTS_KEY).is_some() {
            return Some(Self { option_of: None });
        }
        let mut indent = indent_of(line);
        let mut option_of = None;
        line.trim_start().starts_with('-').then_some(())?;
        for line in above.iter().rev() {
            let written = line.trim_start();
            if written.is_empty() || written.starts_with('#') {
                continue;
            }
            if value_after_key(line, DEFAULTS_KEY).is_some() {
                return Some(Self { option_of });
            }
            let item = written.strip_prefix('-')?;
            if indent_of(line) < indent {
                if option_of.is_some() {
                    return None;
                }
                let key = item.trim().strip_suffix(':')?;
                option_of = Some(group_name(key).to_string());
                indent = indent_of(line);
            }
        }
        None
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The group in the key of a defaults-list entry, such as `db` in `override db@backup`.
fn group_name(key: &str) -> &str {
    let key = without_keywords(key.trim().trim_matches(['"', '\''])).0;
    key.split('@').next().unwrap_or(key).trim()
}

/// `text` without `optional` and `override`, and whether it has one.
fn without_keywords(text: &str) -> (&str, bool) {
    let mut rest = text;
    while let Some(after) = ["optional", "override"].into_iter().find_map(|keyword| {
        let after = rest.strip_prefix(keyword)?;
        after.starts_with(' ').then(|| after.trim_start())
    }) {
        rest = after;
    }
    (rest, rest.len() != text.len())
}

/// The flow collections and the quote that are open at a place in the document.
#[derive(Default)]
struct OpenTokens {
    /// Each open bracket, and where the entry that has it starts. `$` is the `{` of an
    /// interpolation.
    brackets: Vec<(char, Option<usize>)>,
    quote: Option<char>,
    /// Where the entry or the item starts on the line, or `None` if it starts on a line above.
    start: Option<usize>,
    /// The smallest indentation that a line in the outermost open token can have.
    min_indent: usize,
}

impl OpenTokens {
    /// The tokens that are open below the lines `above`, at the start of `line`. `None` if `line`
    /// is in a block scalar.
    fn before(line: &str, above: &[&str]) -> Option<Self> {
        let mut open = Self::default();
        let mut block_scalar = None;
        for (index, line) in above.iter().chain([&line]).enumerate() {
            let is_last = index == above.len();
            let is_blank = line.trim().is_empty();
            if let Some(indent) = block_scalar {
                if is_blank && !is_last || indent_of(line) > indent {
                    if is_last {
                        return None;
                    }
                    continue;
                }
                block_scalar = None;
            }
            open.start_line(line, is_blank);
            if is_last {
                break;
            }
            let end = open.read(line);
            let written = &line[..end.unwrap_or(line.len())];
            if !open.is_open() {
                block_scalar = block_scalar_indent(written);
            }
            let is_complete = |start: usize| written[start..].trim().is_empty();
            open.start = open.start.filter(|start| is_complete(*start));
        }
        Some(open)
    }

    fn is_open(&self) -> bool {
        !self.brackets.is_empty() || self.quote.is_some()
    }

    fn start_line(&mut self, line: &str, is_blank: bool) {
        // Text with less indentation is not a part of the open token, so the token has no end yet.
        let closes = line.trim_start().starts_with(['}', ']']);
        let is_comment = self.quote.is_none() && line.trim_start().starts_with('#');
        if !is_blank && !is_comment && !closes && indent_of(line) < self.min_indent {
            *self = Self::default();
        }
        if !self.is_open() {
            // The content can align with a bracket that is the first text on its line.
            let starts_with_bracket = line.trim_start().starts_with(['{', '[']);
            self.min_indent = indent_of(line) + usize::from(!starts_with_bracket);
            self.start = Some(0);
        }
        self.start = self.start.map(|_| 0);
        for (_, start) in &mut self.brackets {
            *start = None;
        }
    }

    /// Reads `text`, the start of a line or all of it. Gives the start of a comment.
    fn read(&mut self, text: &str) -> Option<usize> {
        let mut previous = ' ';
        let mut closed_at = None;
        let mut is_escaped = false;
        for (index, ch) in text.char_indices() {
            // A quote or a bracket has its meaning only at the start of a token.
            let is_token_start = || {
                let mut before = text[self.start.unwrap_or(0)..index].trim_end();
                let last_word = |text: &str| text.rfind(' ').map_or(0, |space| space + 1);
                // An anchor or a tag can be before the token.
                while previous == ' ' && before[last_word(before)..].starts_with(['&', '!']) {
                    before = before[..last_word(before)].trim_end();
                }
                before.is_empty()
                    || previous == ' ' && (before.ends_with(':') || before.ends_with('-'))
            };
            let is_in_brackets = !self.brackets.is_empty();
            match (self.quote, ch) {
                (Some(open), _) if ch == open && !is_escaped => {
                    self.quote = None;
                    closed_at = Some(index);
                }
                (Some(_), _) => {}
                (None, '#') if previous.is_whitespace() => return Some(index),
                // `''` is an escaped quote inside a single-quoted text.
                (None, '\'') if previous == ch && closed_at == Some(index - 1) => {
                    self.quote = Some(ch)
                }
                (None, '"' | '\'') if is_token_start() => self.quote = Some(ch),
                (None, '{' | '[') if is_token_start() || is_in_brackets && previous != '$' => {
                    self.brackets.push((ch, self.start));
                    self.start = Some(index + 1);
                }
                // The `}` of an interpolation must not close the mapping that it is in.
                (None, '{') if is_in_brackets => self.brackets.push(('$', self.start)),
                (None, '}' | ']') => {
                    if let Some((_, start)) = self.brackets.pop() {
                        self.start = start;
                    }
                }
                (None, ',') if is_in_brackets => self.start = Some(index + 1),
                _ => {}
            }
            is_escaped = self.quote == Some('"') && ch == '\\' && !is_escaped;
            previous = ch;
        }
        None
    }
}

/// The indentation of the node that has a block scalar, if `line` starts one. The text of the
/// scalar has more indentation.
fn block_scalar_indent(line: &str) -> Option<usize> {
    let line = line.trim_end();
    let header = line.rfind([' ', '\t']).map_or(0, |space| space + 1);
    let is_header = line[header..].starts_with(['|', '>'])
        && line[header + 1..]
            .chars()
            .all(|ch| ch.is_ascii_digit() || ['+', '-'].contains(&ch));
    is_header.then_some(())?;
    let mut indent = indent_of(line);
    while let Some(item) = line[indent..].strip_prefix("- ") {
        let item = line.len() - item.trim_start().len();
        if item == header {
            break;
        }
        indent = item;
    }
    Some(indent)
}

/// The text of the entry or the item that the cursor is in.
struct Written<'a> {
    line: &'a str,
    line_number: u32,
    cursor: usize,
    /// Where the entry or the item starts.
    start: usize,
    /// The innermost open bracket.
    bracket: Option<char>,
    below: &'a [&'a str],
}

impl<'a> Written<'a> {
    /// `None` in a comment or a block scalar, after a value that is complete, and in an entry that
    /// starts on a line above.
    fn on(line: &'a str, cursor: usize, above: &[&str], below: &'a [&'a str]) -> Option<Self> {
        let mut open = OpenTokens::before(line, above)?;
        if open.quote.is_some() || open.read(&line[..cursor]).is_some() {
            return None;
        }
        let brackets = open.brackets.iter().map(|(bracket, _)| *bracket);
        Some(Self {
            line,
            line_number: above.len() as u32,
            cursor,
            start: open.start?,
            bracket: brackets.rev().find(|bracket| *bracket != '$'),
            below,
        })
    }

    /// The text from `start`, a byte offset, that the cursor is in.
    fn completed(&self, start: usize) -> Option<CompletedText> {
        let written = &self.line[start..self.cursor];
        let blank = written.len() - written.trim_start().len();
        let start = start + blank;
        let written = written.trim_start();
        let after = &self.line[self.cursor..];
        let quote = written.chars().next().filter(|ch| ['"', '\''].contains(ch));
        let needs_space = blank == 0 && quote.is_none() && self.line[..start].ends_with(':');
        let (partial, start, end) = match quote {
            Some(quote) => {
                let partial = &written[1..];
                if partial.contains(quote) {
                    return None;
                }
                (
                    partial,
                    start + 1,
                    after.find(quote).unwrap_or(after.trim_end().len()),
                )
            }
            None => {
                let is_end = |ch: char| {
                    ch.is_whitespace()
                        || ch == ':'
                        || self.bracket.is_some() && [',', ']', '}'].contains(&ch)
                };
                let interpolation = match after.starts_with("${") {
                    true => after.find('}').map_or(0, |close| close + 1),
                    false => 0,
                };
                let rest = &after[interpolation..];
                let end = interpolation + rest.find(is_end).unwrap_or(rest.len());
                (written, start, end)
            }
        };
        let is_after_text = |(index, line): (usize, &'a str)| {
            let line = line.trim_start();
            let is_comment = line.starts_with('#') && (index > 0 || after[end..].starts_with(' '));
            (!line.is_empty() && !is_comment).then_some(line)
        };
        let end_quote = usize::from(quote.is_some() && after[end..].starts_with(['"', '\'']));
        let rest = [&after[end + end_quote..]].into_iter();
        let mut rest = rest.chain(self.below.iter().copied()).enumerate();
        let next = rest.find_map(is_after_text);
        Some(CompletedText {
            needs_comma: self.bracket == Some('{')
                && next.is_some_and(|next| !next.starts_with([',', '}'])),
            partial: partial.to_string(),
            range: self.range(start..self.cursor + end),
            is_quoted: quote.is_some(),
            needs_space,
        })
    }

    fn range(&self, bytes: ByteRange<usize>) -> Range {
        let column = |offset| utf16_len(&self.line[..offset]);
        line_range(self.line_number, column(bytes.start), column(bytes.end))
    }

    fn has_colon_after(&self, text: &CompletedText) -> bool {
        let end = utf16_col_to_byte_offset(self.line, text.range.end.character as usize);
        let after = self.line[end..].trim_start_matches(['"', '\'']);
        after.trim_start().starts_with(':')
    }

    /// Where the entry starts, after the dashes of the list items that it is in.
    fn entry_start(&self) -> usize {
        let mut start = self.start;
        loop {
            let rest = &self.line[start..self.cursor];
            let blank = rest.len() - rest.trim_start().len();
            match rest.trim_start().strip_prefix("- ") {
                Some(_) if self.bracket.is_none() => start += blank + 2,
                _ => return start,
            }
        }
    }

    fn entry_place(&self) -> Option<CompletionPlace> {
        if self.bracket == Some('[') {
            return None;
        }
        let start = self.entry_start();
        let written = &self.line[start..self.cursor];
        let blank = written.len() - written.trim_start().len();
        if let Some(colon) = key_colon(written.trim_start()) {
            let key = &written.trim_start()[..colon];
            let text = self.completed(start + blank + colon + 1)?;
            if !text.is_quoted
                && text
                    .partial
                    .starts_with(['[', '{', '&', '*', '|', '>', '!'])
            {
                return None;
            }
            return Some(CompletionPlace::Value {
                key_start: self.range(start + blank..self.cursor).start,
                key: key.trim().trim_matches(['"', '\'']).to_string(),
                text,
            });
        }
        let text = self.completed(start)?;
        let is_key = |text: &str| {
            !text.starts_with('-')
                && text
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || ['_', '-'].contains(&ch))
        };
        if text.is_quoted || !is_key(&text.partial) {
            return None;
        }
        let has_colon = self.has_colon_after(&text);
        // A cursor before the text that is there, such as in the indentation, is on no key.
        let after = &self.line[self.cursor..];
        if text.partial.is_empty() && !has_colon && !after.trim_start().is_empty() {
            let closes = self.bracket.is_some() && after.trim_start().starts_with(['}', ',']);
            closes.then_some(())?;
        }
        Some(CompletionPlace::Key { text, has_colon })
    }

    fn default_place(&self, list: DefaultsLines) -> Option<DefaultPlace> {
        let is_in_list =
            self.bracket.is_some() && value_after_key(self.line, DEFAULTS_KEY).is_some();
        let start = self.entry_start();
        let written = &self.line[start..self.cursor];
        if let Some(group) = list.option_of {
            return Some(DefaultPlace::Option {
                group,
                text: self.completed(start)?,
            });
        }
        // `db: [mysql, |`: the group is before the bracket.
        let outer = (self.bracket == Some('[') && !is_in_list).then(|| {
            let bracket = self.line[..self.start].rfind('[').unwrap_or(0);
            self.line[..bracket].trim().trim_start_matches('-')
        });
        if let Some(key) = outer {
            return Some(DefaultPlace::Option {
                group: group_name(key.trim().strip_suffix(':')?).to_string(),
                text: self.completed(self.start)?,
            });
        }
        if self.bracket.is_none() && !self.line[..start].trim_end().ends_with('-') {
            return None;
        }
        if let Some(colon) = written.find(':') {
            return Some(DefaultPlace::Option {
                group: group_name(&written[..colon]).to_string(),
                text: self.completed(start + colon + 1)?,
            });
        }
        let blank = written.len() - written.trim_start().len();
        let (name, takes_group) = without_keywords(written.trim_start());
        let text = self.completed(start + blank + written.trim_start().len() - name.len())?;
        if text.partial.contains(['@', ' ']) {
            return None;
        }
        Some(DefaultPlace::Name {
            has_colon: self.has_colon_after(&text),
            text,
            takes_group,
        })
    }
}

/// The byte offset of the `:` that ends the mapping key at the start of
/// `text`, or `None` while the key is still being written.
fn key_colon(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    if let Some(&(_, quote @ ('"' | '\''))) = chars.peek() {
        chars.next();
        let mut escaped = false;
        loop {
            let (_, ch) = chars.next()?;
            if escaped {
                escaped = false;
            } else if ch == '\\' && quote == '"' {
                escaped = true;
            } else if ch == quote {
                // `''` is an escaped quote inside a single-quoted key.
                if quote == '\'' && chars.next_if(|&(_, next)| next == '\'').is_some() {
                    continue;
                }
                break;
            }
        }
        return chars.find(|&(_, ch)| ch == ':').map(|(i, _)| i);
    }
    while let Some((i, ch)) = chars.next() {
        if ch == ':'
            && chars
                .peek()
                .is_none_or(|&(_, next)| next.is_whitespace() || ",[]{}".contains(next))
        {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The place at the cursor `|` of the last line of `text`, in short: what kind it is, then
    /// the text before the cursor, then the text that a completion replaces.
    fn place(text: &str) -> String {
        let before = text.split('|').next().unwrap();
        let line = before.matches('\n').count() as u32;
        let column = utf16_len(before.rsplit('\n').next().unwrap());
        let text = text.replacen('|', "", 1);
        let shown = |completed: &CompletedText| {
            let line = text.lines().nth(line as usize).unwrap_or_default();
            let offset = |column: u32| utf16_col_to_byte_offset(line, column as usize);
            let range = completed.range;
            let replaced = &line[offset(range.start.character)..offset(range.end.character)];
            let quoted = if completed.is_quoted { " quoted" } else { "" };
            let space = if completed.needs_space { " space" } else { "" };
            format!("`{}` `{replaced}`{quoted}{space}", completed.partial)
        };
        match CompletionPlace::at(&text, Position::new(line, column)) {
            None => "none".to_string(),
            Some(CompletionPlace::Key { text, has_colon }) => {
                format!(
                    "key {}{}",
                    shown(&text),
                    if has_colon { " colon" } else { "" }
                )
            }
            Some(CompletionPlace::Value { key, text, .. }) => format!("{key} = {}", shown(&text)),
            Some(CompletionPlace::Default(DefaultPlace::Name {
                text,
                takes_group,
                has_colon,
            })) => format!(
                "{} {}{}",
                if takes_group { "group" } else { "name" },
                shown(&text),
                if has_colon { " colon" } else { "" }
            ),
            Some(CompletionPlace::Default(DefaultPlace::Option { group, text })) => {
                format!("option of {group} {}", shown(&text))
            }
        }
    }

    #[test]
    fn a_key_or_a_value_is_at_the_cursor() {
        for (text, expected) in [
            ("  hid|", "key `hid` `hid`"),
            ("  |", "key `` ``"),
            ("a:\n|", "key `` ``"),
            ("  hid|den: 3", "key `hid` `hidden` colon"),
            ("  |hidden: 3", "key `` `hidden` colon"),
            ("  - lr|", "key `lr` `lr`"),
            ("  batch-s|ize: 1", "key `batch-s` `batch-size` colon"),
            ("  -|", "none"),
            ("  a: |", "a = `` ``"),
            ("  a:|", "a = `` `` space"),
            ("  a: re|lu # x", "a = `re` `relu`"),
            ("  a: 're|lu'", "a = `re` `relu` quoted"),
            ("  a: \"re|", "a = `re` `re` quoted"),
            ("m: {\"a\":\"re|\"}", "a = `re` `re` quoted"),
            ("  _target_: m.li|near.X", "_target_ = `m.li` `m.linear.X`"),
            ("  - _target_: m.|", "_target_ = `m.` `m.`"),
            ("m: {_target_: m.X, l|}", "key `l` `l`"),
            ("m: {_target_: m.X, |}", "key `` ``"),
            ("m: {_target_: m.|X, lr: 1}", "_target_ = `m.` `m.X`"),
            ("m: {a: {b: 1}, l|r: 1}", "key `l` `lr` colon"),
            ("m: {a: ${x}, l|r: 1}", "key `l` `lr` colon"),
            ("m: {a: ${f:x,${y}}, b: re|lu}", "b = `re` `relu`"),
            ("m: [${x}, b|]", "none"),
            ("m: [${x|", "none"),
            ("  a: ${b}|", "a = `${b}` `${b}`"),
            ("  a: |${b}", "a = `` `${b}`"),
            ("  _target_: café|", "_target_ = `café` `café`"),
            ("  😀: re|", "😀 = `re` `re`"),
            ("  a: b, c|", "a = `b, c` `b, c`"),
            ("m: {_target_: m.X,\n  a: true, b: |}", "b = `` ``"),
            ("m: {a: 1,\n  _target_: m.X, b|: 2}", "key `b` `b` colon"),
            ("m: {\n  a: re|lu,\n}", "a = `re` `relu`"),
            ("m: {\n\n  # {\n  a: 1, # {\n  b: re|lu}", "b = `re` `relu`"),
            ("m: {\n  a: 1,\n# x\n  b: re|lu}", "b = `re` `relu`"),
            ("m:\n  {\n  a: 1,\n  b: re|lu}", "b = `re` `relu`"),
            ("m: &x {\n  a: re|lu,\n  b: 1}", "a = `re` `relu`"),
            ("m: &x !!map {\n  a: re|lu}", "a = `re` `relu`"),
            ("m: b {\n  a: b, c|", "a = `b, c` `b, c`"),
            ("m: !x a${b\n  a: b, c|", "a = `b, c` `b, c`"),
            ("m: {a: {b: 1,\n  c: 2}, d: re|}", "d = `re` `re`"),
            ("m: {a: 1, b: {\n  c: 2,\n}, d|}", "key `d` `d`"),
            ("m: {a: 'it''s {', b: \"\\\\\",\n  c: |}", "c = `` ``"),
            ("m: {a: ${x}, b: ${f:x,\n  ${y}}, c: |}", "c = `` ``"),
            ("m: {a: [1,\n  2, b|]}", "none"),
            ("m: {a:\n  b|}", "none"),
            ("m: {a: 'b\n  c|'}", "none"),
            ("a: b''c\n  {\nd: e|", "d = `e` `e`"),
            ("m: {a: 1,\n  b: 2}\nc: d, e|", "c = `d, e` `d, e`"),
            ("m: {a: 1\nc: d, e|", "c = `d, e` `d, e`"),
            ("a: >\n  m: {\n  # x\nb: c, d|", "b = `c, d` `c, d`"),
            ("- a: >-\n    {\n  b: c, d|", "b = `c, d` `c, d`"),
            ("a: \"b\n  {\"\nc: d, e|", "c = `d, e` `d, e`"),
            ("  a: 'b, c|'", "a = `b, c` `b, c` quoted"),
            ("  # a|", "none"),
            ("  a: b # c|", "none"),
            ("  a: [b|]", "none"),
            ("  a b|", "none"),
            (" | a: 1", "none"),
            ("  a: 'b' |", "none"),
        ] {
            assert_eq!(place(text), expected, "{text}");
        }
    }

    #[test]
    fn an_entry_of_the_defaults_list_is_at_the_cursor() {
        for (item, expected) in [
            ("- |", "name `` ``"),
            ("- d|", "name `d` `d`"),
            ("- d|b: mysql", "name `d` `db` colon"),
            ("- /db/my|sql", "name `/db/my` `/db/mysql`"),
            ("- override d|", "group `d` `d`"),
            ("- db: |", "option of db `` ``"),
            ("- db:|", "option of db `` `` space"),
            ("- override db@backup: my|", "option of db `my` `my`"),
            ("- db: 'my|", "option of db `my` `my` quoted"),
            ("- db: [mysql, p|]", "option of db `p` `p`"),
            ("- db:\n    - my|", "option of db `my` `my`"),
            ("- db@|", "none"),
            ("  |", "key `` ``"),
        ] {
            for above in ["defaults:\n  ", "# x\ndefaults:\n  - _self_\n\n  # y\n  "] {
                assert_eq!(place(&format!("{above}{item}")), expected, "{item}");
            }
        }
        assert_eq!(place("defaults: [d|]"), "name `d` `d`");
        assert_eq!(place("defaults: [db: m|]"), "option of db `m` `m`");
        assert_eq!(place("a:\n  - b\n  - c|"), "key `c` `c`");
        assert_eq!(place("defaults:\n  - a\nb:\n  - c|"), "key `c` `c`");
    }

    #[test]
    fn the_edit_makes_the_line_parse() {
        for (text, expected) in [
            ("a:\n  hid|\n  b: 1", "a:\n  KEY: \n  b: 1"),
            ("a:\n  hid|den: 3", "a:\n  KEY: 3"),
            ("a: \"re|", "a: "),
            ("a: 're|lu'", "a: "),
            ("defaults:\n  - d|\na: 1", "defaults:\n\na: 1"),
            ("m: {\n  a|\n  b: 1}", "m: {\n  KEY: ,\n  b: 1}"),
            (
                "m: {\n  a: 'x|' # c\n\n  b: 1}",
                "m: {\n  a: , # c\n\n  b: 1}",
            ),
            ("m: {\n  a: |,\n  b: 1}", "m: {\n  a: ,\n  b: 1}"),
            ("m: {\n  a|\n  # c\n}", "m: {\n  KEY: \n  # c\n}"),
        ] {
            let before = text.split('|').next().unwrap();
            let line = before.matches('\n').count() as u32;
            let column = utf16_len(before.rsplit('\n').next().unwrap());
            let text = text.replacen('|', "", 1);
            let place = CompletionPlace::at(&text, Position::new(line, column)).unwrap();
            let edited = place.edit(&text, line).apply(&text);
            assert_eq!(edited.replace(COMPLETED_KEY, "KEY"), expected, "{text}");
        }
    }

    #[test]
    fn test_key_colon() {
        for (text, expected) in [
            ("a: 1", Some(1)),
            ("a:", Some(1)),
            ("a:b: 1", Some(3)),
            ("'it''s': 1", Some(7)),
            (r#""a\":b": 1"#, Some(7)),
            ("a", None),
        ] {
            assert_eq!(key_colon(text), expected, "{text}");
        }
    }
}
