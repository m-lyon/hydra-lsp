//! What the text at the cursor completes, on a line that can be half written.

use std::ops::Range as ByteRange;

use tower_lsp::lsp_types::{Position, Range};

use super::defaults::DEFAULTS_KEY;
use super::detect::value_after_key;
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
        let lines: Vec<&str> = text.lines().take(position.line as usize + 1).collect();
        let line = match lines.get(position.line as usize) {
            Some(line) => line,
            // `lines` leaves out an empty last line.
            None => "",
        };
        let cursor = utf16_col_to_byte_offset(line, position.character as usize);
        let above = &lines[..lines.len().min(position.line as usize)];
        let written = Written::on(line, cursor, position.line)?;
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
                }
            }
            Self::Default(_) => LineEdit {
                range: LineColumns {
                    line,
                    start: 0,
                    end: utf16_len(text.lines().nth(line as usize).unwrap_or_default()),
                },
                inserts: Inserted::Nothing,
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
        let edited = format!("{}{key}{colon}{}", &line[..start], &line[end..]);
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

/// The flow collections that are open at the cursor, and the text of the entry or the item that
/// the cursor is in.
struct Written<'a> {
    line: &'a str,
    line_number: u32,
    cursor: usize,
    /// Where the entry or the item starts.
    start: usize,
    /// The innermost open bracket.
    bracket: Option<char>,
}

impl<'a> Written<'a> {
    /// `None` in a comment, and after a value that is complete.
    fn on(line: &'a str, cursor: usize, line_number: u32) -> Option<Self> {
        let mut brackets = Vec::new();
        let mut quote = None;
        let mut start = 0;
        let mut previous = ' ';
        for (index, ch) in line[..cursor].char_indices() {
            // A quote or a bracket has its meaning only at the start of a token.
            let is_token_start = || {
                let before = line[start..index].trim_end();
                before.is_empty()
                    || previous == ' ' && (before.ends_with(':') || before.ends_with('-'))
            };
            match (quote, ch) {
                (Some(open), _) if ch == open && !(open == '"' && previous == '\\') => quote = None,
                (Some(_), _) => {}
                (None, '#') if previous.is_whitespace() => return None,
                (None, '"' | '\'') if is_token_start() => quote = Some(ch),
                (None, '{' | '[')
                    if is_token_start() || !brackets.is_empty() && previous != '$' =>
                {
                    brackets.push((ch, start));
                    start = index + 1;
                }
                // The `}` of an interpolation must not close the mapping that it is in.
                (None, '{') if !brackets.is_empty() => brackets.push(('$', start)),
                (None, '}' | ']') if !brackets.is_empty() => {
                    start = brackets.pop().map_or(start, |(_, start)| start);
                }
                (None, ',') if !brackets.is_empty() => start = index + 1,
                _ => {}
            }
            previous = ch;
        }
        Some(Self {
            line,
            line_number,
            cursor,
            start,
            bracket: brackets
                .iter()
                .map(|(bracket, _)| *bracket)
                .rfind(|bracket| *bracket != '$'),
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
                // A line of a flow mapping can have its opening bracket on a line above.
                let is_end = |ch: char| ch.is_whitespace() || [':', ',', ']', '}'].contains(&ch);
                let interpolation = match after.starts_with("${") {
                    true => after.find('}').map_or(0, |close| close + 1),
                    false => 0,
                };
                let rest = &after[interpolation..];
                let end = interpolation + rest.find(is_end).unwrap_or(rest.len());
                (written, start, end)
            }
        };
        Some(CompletedText {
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
            // The comma can end an entry of a flow mapping that is opened on a line above.
            if self.bracket.is_none() && !text.is_quoted && text.partial.contains(',') {
                return None;
            }
            return Some(CompletionPlace::Value {
                key_start: self.range(start + blank..self.cursor).start,
                key: key.trim().trim_matches(['"', '\'']).to_string(),
                text,
            });
        }
        let text = self.completed(start)?;
        let is_key = |text: &str| text.chars().all(|ch| ch.is_alphanumeric() || ch == '_');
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
            ("  _partial_: tr|ue,", "_partial_ = `tr` `true`"),
            ("  a: re|lu}", "a = `re` `relu`"),
            ("  a: |${b}", "a = `` `${b}`"),
            ("  _target_: café|", "_target_ = `café` `café`"),
            ("  😀: re|", "😀 = `re` `re`"),
            ("  a: b, c|", "none"),
            ("m: {_target_: m.X,\n  a: true, b: |}", "none"),
            ("m: {a: 1,\n  _target_: m.X, b: |}", "none"),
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
