//! What the cursor is on in a parsed document.

use tower_lsp::lsp_types::{Position, Range};

use super::defaults::DEFAULTS_KEY;
use super::keywords::{ARGS_KEY, HYDRA_KEYWORDS, TARGET_KEY};
use super::model::{
    ArgKind, EntryKind, HydraObject, InlineArgsText, LineEntry, Parameter, ParsedContent,
};
use super::position::utf16_col_to_byte_offset;
use super::tree::{ConfigEntry, ConfigNode};

impl ParsedContent {
    /// The entry under the cursor position.
    pub(super) fn entry_at(&self, position: Position) -> Option<&LineEntry> {
        let entries = self.line_entries.get(&position.line)?;
        entries
            .iter()
            .rev()
            .find(|entry| entry.start <= position.character)
            .or(entries.first())
    }
}

impl ParsedContent {
    /// Look up the [`HydraObject`] whose `_target_` value contains the cursor
    /// position. Returns `None` when the cursor is on any other entry, or
    /// outside the value range.
    pub fn target_at_position(&self, position: Position) -> Option<&HydraObject> {
        let entry = self.entry_at(position)?;
        if !matches!(entry.kind, EntryKind::Target) {
            return None;
        }
        let hydra_object = &self.hydra_objects[entry.object_index];
        (position.character > hydra_object.target.value_start
            && position.character < hydra_object.target_value_end())
        .then_some(hydra_object)
    }
}

impl ParsedContent {
    /// Look up the parameter under the cursor, with the Hydra object it
    /// belongs to. Returns `None` on a `_target_` entry, an instantiate flag,
    /// or an unrelated line.
    pub fn parameter_at(
        &self,
        position: Position,
    ) -> Option<(&HydraObject, ResolvedParameterContext)> {
        let entry = self.entry_at(position)?;
        let hydra_object = &self.hydra_objects[entry.object_index];
        let positional =
            |index| ResolvedParameterContext::positional(index, &hydra_object.parameters);
        let resolved = match &entry.kind {
            // Instantiate flags support completion, not Python signature help.
            EntryKind::Target | EntryKind::InstantiateFlag(_) => return None,
            EntryKind::Keyword(key) => ResolvedParameterContext::Keyword(key.clone()),
            EntryKind::Positional(index) => positional(*index),
            EntryKind::InlineArgs(InlineArgsText {
                bracket_col,
                text_after_bracket,
            }) => {
                // `position.character` and `bracket_col` are both UTF-16
                // columns, so their difference is the cursor's UTF-16 offset
                // into `text_after_bracket`. Convert that to a byte offset
                // before slicing/counting commas.
                let cursor_utf16 =
                    (position.character as usize).saturating_sub(*bracket_col as usize + 1);
                let end = utf16_col_to_byte_offset(text_after_bracket, cursor_utf16);
                positional(count_flow_commas(&text_after_bracket[..end]))
            }
        };
        Some((hydra_object, resolved))
    }
}

/// An entry of a mapping, as the call that the mapping can describe takes it. The mapping
/// itself can have no `_target_`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MappingEntry {
    /// The range of the mapping.
    pub(crate) mapping: Range,
    pub(crate) argument: EntryArgument,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryArgument {
    Keyword(String),
    /// The item of `_args_` with this index.
    Positional(u32),
    /// Another key that is no argument: a Hydra keyword such as `_target_`, or the defaults
    /// list of the document.
    HydraKeyword,
}

impl ParsedContent {
    /// The mapping entries that the cursor can be on, innermost first: those that start at
    /// or before it on its line, or else the first entry of the line. The mapping of each one
    /// encloses the innermost.
    pub(crate) fn mapping_entries_at(&self, position: Position) -> Vec<MappingEntry> {
        let mut found = Vec::new();
        if let Some(tree) = &self.tree {
            collect_mapping_entries(tree, position, &mut found);
            for (_, entry) in &mut found {
                if entry.mapping == tree.range
                    && entry.argument == EntryArgument::Keyword(DEFAULTS_KEY.to_string())
                {
                    entry.argument = EntryArgument::HydraKeyword;
                }
            }
        }
        found.sort_by_key(|(start, _)| *start);
        let before = found.partition_point(|(start, _)| *start <= position.character);
        found.truncate(before.max(1));
        if let Some((start, _)) = found.last() {
            let innermost = Position::new(position.line, *start);
            found.retain(|(_, MappingEntry { mapping, .. })| {
                mapping.start <= innermost && innermost <= mapping.end
            });
        }
        found.into_iter().rev().map(|(_, entry)| entry).collect()
    }
}

/// The argument that the cursor is on. Its mapping can have no `_target_`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArgumentAtCursor {
    pub(crate) entry: MappingEntry,
    /// The key with its value, or the item of `_args_`.
    pub(crate) range: Range,
    /// Where the `_target_` key of the mapping is.
    pub(crate) target_key: Option<Position>,
}

impl ParsedContent {
    /// The mapping entries that have the cursor on them, innermost first. An entry counts only on
    /// the line of its key, and an item of `_args_` only on its first line.
    pub(crate) fn arguments_at(&self, position: Position) -> Vec<ArgumentAtCursor> {
        let mut found = Vec::new();
        if let Some(tree) = &self.tree {
            collect_arguments(tree, tree, position, &mut found);
        }
        found.reverse();
        found
    }

    /// The keys that the mapping at `mapping` has in the document.
    pub(crate) fn keys_of(&self, mapping: Range) -> Vec<&str> {
        fn find(node: &ConfigNode, mapping: Range) -> Option<&ConfigNode> {
            let is_mapping = node.entries_written_here().next().is_some();
            if is_mapping && node.range == mapping {
                return Some(node);
            }
            let values = node.entries_written_here().map(|entry| &entry.value);
            let mut inner = values.chain(node.items_written_here());
            inner.find_map(|node| find(node, mapping))
        }
        let found = self.tree.as_ref().and_then(|tree| find(tree, mapping));
        let entries = found.into_iter().flat_map(ConfigNode::entries_written_here);
        entries.filter_map(ConfigEntry::key_text).collect()
    }

    /// The object whose `_target_` key is at `key`.
    pub(crate) fn object_with_target_at(&self, key: Position) -> Option<&HydraObject> {
        self.hydra_objects
            .iter()
            .find(|object| Position::new(object.target.line, object.target.key_start) == key)
    }
}

/// Add the entries in `node` that have the cursor on them, outermost first.
fn collect_arguments(
    root: &ConfigNode,
    node: &ConfigNode,
    position: Position,
    found: &mut Vec<ArgumentAtCursor>,
) {
    if position.line < node.range.start.line || node.range.end.line < position.line {
        return;
    }
    let is_on = |range: Range| {
        range.start.line == position.line && range.start <= position && position < range.end
    };
    let target = node
        .entries_written_here()
        .find(|entry| entry.key_text() == Some(TARGET_KEY));
    let mut add = |range, argument| {
        if is_on(range) {
            found.push(ArgumentAtCursor {
                entry: MappingEntry {
                    mapping: node.range,
                    argument,
                },
                range,
                target_key: target.map(|entry| entry.key.range.start),
            });
        }
    };
    for entry in node.entries_written_here() {
        let key = entry.key_text().unwrap_or_default();
        let is_defaults_list = key == DEFAULTS_KEY && std::ptr::eq(node, root);
        let argument = if HYDRA_KEYWORDS.contains(&key) || is_defaults_list || entry.is_merge_key()
        {
            EntryArgument::HydraKeyword
        } else {
            EntryArgument::Keyword(key.to_string())
        };
        add(entry_range(entry), argument);
        if key == ARGS_KEY {
            for (index, item) in entry.value.items_written_here().enumerate() {
                // An item with no position has the range of the whole list.
                if item.range != entry.value.range {
                    add(item.range, EntryArgument::Positional(index as u32));
                }
            }
        }
    }
    for entry in node.entries_written_here() {
        collect_arguments(root, &entry.value, position, found);
    }
    for item in node.items_written_here() {
        collect_arguments(root, item, position, found);
    }
}

/// The key of `entry`, with its value if that starts on the same line.
fn entry_range(entry: &ConfigEntry) -> Range {
    let (key, value) = (entry.key.range, entry.value.range);
    let is_beside = value.start.line == key.end.line && value.start >= key.end;
    Range::new(key.start, if is_beside { value.end } else { key.end })
}

/// Add the entries of the mappings in `node` that start on the line of the cursor, each with
/// its column.
fn collect_mapping_entries(
    node: &ConfigNode,
    position: Position,
    found: &mut Vec<(u32, MappingEntry)>,
) {
    let line = position.line;
    if line < node.range.start.line || node.range.end.line < line {
        return;
    }
    for item in node.items_written_here() {
        collect_mapping_entries(item, position, found);
    }
    for entry in node.entries_written_here() {
        let key = entry.key_text().unwrap_or_default();
        let key_start = entry.key.range.start;
        let args = (key == ARGS_KEY).then(|| entry.value.items()).flatten();
        let mut add = |start: Position, argument| {
            if start.line == line {
                let mapping = node.range;
                found.push((start.character, MappingEntry { mapping, argument }));
            }
        };
        let argument = match args {
            Some(items) => {
                let passed = items.iter().filter(|item| item.range.end < position);
                EntryArgument::Positional(passed.count() as u32)
            }
            None if HYDRA_KEYWORDS.contains(&key) => EntryArgument::HydraKeyword,
            None => EntryArgument::Keyword(key.to_string()),
        };
        add(key_start, argument);
        for (index, item) in args.unwrap_or_default().iter().enumerate() {
            if item.range.start.line != key_start.line {
                let argument = EntryArgument::Positional(index as u32);
                add(item.range.start, argument);
            }
        }
        collect_mapping_entries(&entry.value, position, found);
    }
}

/// Resolved parameter context returned by [`ParsedContent::parameter_at`].
///
/// Inline `_args_` sequences are resolved to a concrete `Positional` index
/// using the cursor column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedParameterContext {
    Keyword(String),
    /// Positional parameter context from `_args_`.
    Positional {
        index: u32,
        num_args: u32,
        keyword_keys: Vec<String>,
    },
}

impl ResolvedParameterContext {
    /// The item `index` of `_args_`, in a call with `parameters`.
    pub(crate) fn positional(index: u32, parameters: &[Parameter]) -> Self {
        let (num_args, keyword_keys) = count_param_kinds(parameters);
        Self::Positional {
            index,
            num_args,
            keyword_keys,
        }
    }
}

/// Count positional args and collect keyword keys from a parameter list.
fn count_param_kinds(parameters: &[Parameter]) -> (u32, Vec<String>) {
    let mut num_args = 0u32;
    let mut kw_keys = Vec::new();
    for p in parameters {
        match &p.kind {
            ArgKind::Positional => num_args += 1,
            ArgKind::Keyword { key, .. } => kw_keys.push(key.clone()),
        }
    }
    (num_args, kw_keys)
}

/// Count the commas of a YAML flow sequence in `text`, the start of its content. A comma in a
/// nested collection or in a quoted string does not count.
fn count_flow_commas(text: &str) -> u32 {
    let mut depth = 0u32;
    let mut count = 0u32;
    // A quote in the middle of a plain scalar, such as `don't`, is a character.
    let mut at_start = true;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' | '\'' if at_start => {
                while let Some(quoted) = chars.next() {
                    let is_escape = match ch {
                        '"' => quoted == '\\',
                        _ => quoted == ch && chars.peek() == Some(&ch),
                    };
                    if is_escape {
                        chars.next();
                    } else if quoted == ch {
                        break;
                    }
                }
            }
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => count += 1,
            _ => {}
        }
        at_start = matches!(ch, '[' | '{' | ',' | ':') || (at_start && ch.is_whitespace());
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    use tower_lsp::lsp_types::Position;

    use crate::yaml::parse::parse;
    use crate::yaml::position::utf16_len;
    use crate::yaml::test_support::{positional, target_and_parameter};

    #[test]
    fn test_find_target_at_position_positive() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(2, 15);
        let parsed = parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_find_target_at_position_negative_line() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(1, 2); // Line without _target_
        let parsed = parse(content).unwrap();
        assert!(parsed.target_at_position(position).is_none());
    }

    #[test]
    fn test_find_target_at_position_negative_col_before() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(2, 11); // Column before _target_ value
        let parsed = parse(content).unwrap();
        assert!(parsed.target_at_position(position).is_none());
    }

    #[test]
    fn test_find_target_at_position_negative_col_after() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(2, 27); // Column after _target_
        let parsed = parse(content).unwrap();
        assert!(parsed.target_at_position(position).is_none());
    }

    #[test]
    fn test_find_target_at_position_with_quotes() {
        let content = r#"
model:
  "_target_": myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 20); // In the value part
        let parsed = parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2); // Position of opening quote
    }

    #[test]
    fn test_find_target_at_position_with_whitespace() {
        let content = r#"
model:
  _target_   : myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 20); // In the value part
        let parsed = parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_find_target_at_position_with_quoted_value() {
        let content = r#"
model:
  _target_: "myproject.Model"
  hidden_size: 256
"#;
        // Position in the middle of the value (inside quotes)
        let position = Position::new(2, 20);
        let parsed = parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
    }

    #[test]
    fn test_parameter_at_on_param() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(3, 5); // on hidden_size line
        let parsed = parse(content).unwrap();
        let (target_value, param_ctx) = target_and_parameter(&parsed, position).unwrap();
        assert_eq!(target_value, "myproject.Model");
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("hidden_size".to_string())
        );
    }

    #[test]
    fn test_parameter_at_on_target() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 10); // on _target_ line
        let parsed = parse(content).unwrap();
        assert!(target_and_parameter(&parsed, position).is_none());
    }

    #[test]
    fn test_parameter_at_second_target() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
optimizer:
  _target_: myproject.Optimizer
  lr: 0.001
"#;
        // Cursor on lr line (parameter of second target)
        let parsed = parse(content).unwrap();
        let (target_value, param_ctx) = target_and_parameter(&parsed, Position::new(6, 5)).unwrap();
        assert_eq!(target_value, "myproject.Optimizer");
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("lr".to_string())
        );
    }

    #[test]
    fn test_parameter_at_unrelated() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(1, 2); // on "model:" line
        let parsed = parse(content).unwrap();
        assert!(target_and_parameter(&parsed, position).is_none());
    }

    #[test]
    fn test_parameter_at_positional_arg() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_:
    - 10
    - 20
    - 30
  param: value
"#;
        let parsed = parse(content).unwrap();
        // Cursor on first positional arg (line 4: "    - 10")
        let (target_value, param_ctx) = target_and_parameter(&parsed, Position::new(4, 5)).unwrap();
        assert_eq!(target_value, "myproject.Model");
        assert_eq!(param_ctx, positional(0, 3, &["param"]));

        // Cursor on second positional arg (line 5: "    - 20")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(5, 5)).unwrap();
        assert_eq!(param_ctx, positional(1, 3, &["param"]));

        // Cursor on third positional arg (line 6: "    - 30")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(6, 5)).unwrap();
        assert_eq!(param_ctx, positional(2, 3, &["param"]));

        // Cursor on keyword param (line 7: "  param: value")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(7, 5)).unwrap();
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("param".to_string())
        );
    }

    #[test]
    fn test_parameter_at_empty_args() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_: []
  param: value
"#;
        let parsed = parse(content).unwrap();
        // Cursor on _args_ line (line 3), inside the empty brackets
        let (target, param_ctx) = target_and_parameter(&parsed, Position::new(3, 11)).unwrap();
        assert_eq!(target, "myproject.Model");
        assert_eq!(param_ctx, positional(0, 0, &["param"]));

        // Cursor on keyword param (line 4: "  param: value")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(4, 5)).unwrap();
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("param".to_string())
        );
    }

    #[test]
    fn test_utf16_target_at_position_uses_utf16_bounds() {
        let content = "model:\n  _target_: café.Modèle\n";
        let parsed = parse(content).unwrap();
        // value occupies UTF-16 cols 12..23 on line 1.
        assert!(
            parsed.target_at_position(Position::new(1, 15)).is_some(),
            "cursor inside the value (UTF-16) should resolve the target"
        );
        assert!(
            parsed.target_at_position(Position::new(1, 24)).is_none(),
            "cursor past the UTF-16 end should not resolve"
        );
    }

    #[test]
    fn test_utf16_inline_positional_with_astral_arg() {
        // Regression for the InlinePositional arithmetic: an astral arg before
        // the cursor must not shift the resolved positional index.
        //   line 2: "  _args_: [😀, x]"
        //   '[' at UTF-16 col 10; 😀 at 11-12; ',' at 13.
        let content = "model:\n  _target_: pkg.M\n  _args_: [😀, x]\n";
        let parsed = parse(content).unwrap();
        // Cursor at UTF-16 col 13 (just after 😀, before the comma) => arg 0.
        let (_target, resolved) = target_and_parameter(&parsed, Position::new(2, 13))
            .expect("expected an inline positional context");
        assert_eq!(
            resolved,
            positional(0, 2, &[]),
            "cursor before the first comma is positional arg 0 of 2"
        );
    }

    #[test]
    fn a_quote_is_read_as_yaml_reads_it() {
        for items in [
            r"['C:\', x]",
            "[don't, x]",
            "['it''s, y', x]",
            r#"["a\", b", x]"#,
        ] {
            let content = format!("_target_: pkg.M\n_args_: {items}\n");
            let character = "_args_: ".len() + items.len() - 1;
            let parsed = parse(&content).unwrap();
            let (_, resolved) =
                target_and_parameter(&parsed, Position::new(1, character as u32)).unwrap();
            assert_eq!(resolved, positional(1, 2, &[]), "{items}");
        }
    }

    #[test]
    fn each_args_list_on_a_line_has_its_own_items() {
        let content =
            "{a: {_target_: pkg.A, _args_: [1, 2]}, b: {_target_: pkg.B, _args_: [3, 4]}}\n";
        let parsed = parse(content).unwrap();
        let character = content.rfind('4').unwrap() as u32;
        let (object, resolved) =
            target_and_parameter(&parsed, Position::new(0, character)).unwrap();
        assert_eq!(object, "pkg.B");
        assert_eq!(resolved, positional(1, 2, &[]));
    }

    /// The start of the mapping and the argument of each entry at `position`.
    fn entries_at(content: &str, line: u32, character: u32) -> Vec<(Position, EntryArgument)> {
        parse(content)
            .unwrap()
            .mapping_entries_at(Position::new(line, character))
            .into_iter()
            .map(|entry| (entry.mapping.start, entry.argument))
            .collect()
    }

    /// `argument [range on its line] target line` for each argument at each `|` of `content`,
    /// innermost first.
    fn arguments(content: &str) -> Vec<Vec<String>> {
        let mut positions = Vec::new();
        for (line, text) in content.lines().enumerate() {
            for (index, _) in text.match_indices('|') {
                let before = text[..index].replace('|', "");
                positions.push(Position::new(line as u32, utf16_len(&before)));
            }
        }
        let parsed = parse(&content.replace('|', "")).unwrap();
        let shown = |found: ArgumentAtCursor| {
            let argument = match found.entry.argument {
                EntryArgument::Keyword(key) => key,
                EntryArgument::Positional(index) => format!("#{index}"),
                EntryArgument::HydraKeyword => "-".to_string(),
            };
            let (start, end) = (found.range.start, found.range.end);
            let target = found.target_key.map(|key| key.line);
            format!(
                "{argument} {}..{} {target:?}",
                start.character, end.character
            )
        };
        let positions = positions.into_iter();
        positions
            .map(|at| parsed.arguments_at(at).into_iter().map(shown).collect())
            .collect()
    }

    #[test]
    fn arguments_at_is_on_the_key_and_its_value() {
        let none: Vec<String> = Vec::new();
        assert_eq!(
            arguments("m:\n|  |_target_: a.B\n|  |lr|: |0.|1|  # |note\n  |b:\n    - |1\n"),
            [
                none.clone(),
                vec!["- 2..15 Some(1)".to_string()],
                none.clone(),
                vec!["lr 2..9 Some(1)".to_string()],
                vec!["lr 2..9 Some(1)".to_string()],
                vec!["lr 2..9 Some(1)".to_string()],
                vec!["lr 2..9 Some(1)".to_string()],
                none.clone(),
                none.clone(),
                vec!["b 2..3 Some(1)".to_string()],
                none,
            ]
        );
    }

    #[test]
    fn arguments_at_gives_the_items_of_args() {
        assert_eq!(
            arguments("x: &x 1\n|_args_: [|'é😀', |*x,| |[1, 2]]\n_target_: a.B\n"),
            [
                vec!["- 0..27 Some(2)"],
                vec!["#0 9..14 Some(2)", "- 0..27 Some(2)"],
                vec!["#1 16..18 Some(2)", "- 0..27 Some(2)"],
                vec!["- 0..27 Some(2)"],
                vec!["#2 20..26 Some(2)", "- 0..27 Some(2)"],
            ]
        );
        assert_eq!(
            arguments("|_args_:\n  - |3\n  - |a: 1\n    |b: 2\n"),
            [
                vec!["- 0..6 None"],
                vec!["#0 4..5 None"],
                vec!["a 4..8 None", "#1 4..8 None"],
                vec!["b 4..8 None"],
            ]
        );
    }

    #[test]
    fn arguments_at_gives_the_innermost_mapping_of_a_line_first() {
        assert_eq!(
            arguments("m: {_target_: a.B, |inner: {_target_: a.C, |lr: 1}}\n"),
            [
                vec!["inner 19..48 Some(0)", "m 0..49 None"],
                vec!["lr 42..47 Some(0)", "inner 19..48 Some(0)", "m 0..49 None"],
            ]
        );
    }

    #[test]
    fn arguments_at_leaves_out_merge_keys_and_the_defaults_list() {
        assert_eq!(
            arguments("|defaults: [a]\nm:\n  |<<: {b: 1}\n  |defaults: 1\n"),
            [
                vec!["- 0..13 None"],
                vec!["- 2..12 None"],
                vec!["defaults 2..13 None"],
            ]
        );
    }

    #[test]
    fn mapping_entries_at_needs_no_target() {
        let content = "model:\n  width: 3\n  cfg: {a: 1, b: 2}\n  _partial_: true\n";
        let model = Position::new(1, 2);
        let keyword = |key: &str| EntryArgument::Keyword(key.to_string());

        assert_eq!(entries_at(content, 1, 4), [(model, keyword("width"))]);
        assert_eq!(entries_at(content, 1, 0), [(model, keyword("width"))]);
        assert_eq!(
            entries_at(content, 2, 14),
            [
                (Position::new(2, 7), keyword("b")),
                (Position::new(2, 7), keyword("a")),
                (model, keyword("cfg")),
            ]
        );
        assert_eq!(
            entries_at(content, 3, 4),
            [(model, EntryArgument::HydraKeyword)]
        );
        assert_eq!(entries_at(content, 9, 0), []);
    }

    #[test]
    fn mapping_entries_at_counts_the_items_of_args() {
        let block = "_args_:\n  - 1\n  - 2\n";
        let root = Position::new(0, 0);
        assert_eq!(
            entries_at(block, 2, 4),
            [(root, EntryArgument::Positional(1))]
        );
        let flow = "_args_: [10, 20]\n";
        for (character, index) in [(9, 0), (11, 0), (12, 1), (14, 1)] {
            assert_eq!(
                entries_at(flow, 0, character),
                [(root, EntryArgument::Positional(index))]
            );
        }
    }

    #[test]
    fn mapping_entries_at_leaves_out_the_entries_of_an_alias() {
        let content = "base: &base\n  k: v\nother: *base\n";
        assert_eq!(
            entries_at(content, 2, 3),
            [(
                Position::new(0, 0),
                EntryArgument::Keyword("other".to_string())
            )]
        );
    }

    #[test]
    fn mapping_entries_at_gives_an_anchored_entry_once() {
        for content in ["{a: &x {k: 1}, b: *x}\n", "{a: &x [{k: 1}], b: *x}\n"] {
            for (character, count) in [(9, 1), (20, 0)] {
                let entries = entries_at(content, 0, character);
                let is_k =
                    |argument: &EntryArgument| *argument == EntryArgument::Keyword("k".into());
                let found = entries.iter().filter(|(_, argument)| is_k(argument));
                assert_eq!(found.count(), count, "{content}");
            }
        }
    }

    #[test]
    fn mapping_entries_at_leaves_out_a_sibling_mapping() {
        let content = "{enc: {width: 3}, name: x}\n";
        let keyword = |key: &str| EntryArgument::Keyword(key.to_string());
        let root = Position::new(0, 0);
        assert_eq!(
            entries_at(content, 0, 19),
            [(root, keyword("name")), (root, keyword("enc"))]
        );
        assert_eq!(
            entries_at(content, 0, 8),
            [
                (Position::new(0, 6), keyword("width")),
                (root, keyword("enc"))
            ]
        );
    }

    #[test]
    fn mapping_entries_at_takes_only_a_nested_defaults_as_an_argument() {
        let content = "defaults: [base]\nmodel:\n  defaults: [a]\n";
        assert_eq!(
            entries_at(content, 0, 3),
            [(Position::new(0, 0), EntryArgument::HydraKeyword)]
        );
        assert_eq!(
            entries_at(content, 2, 4),
            [(
                Position::new(2, 2),
                EntryArgument::Keyword("defaults".to_string())
            )]
        );
    }

    #[test]
    fn test_count_flow_commas_ignores_commas_in_quotes() {
        // "a,b" contains a comma but it should not be counted
        let line = r#""a,b", "c", d"#;
        assert_eq!(count_flow_commas(line), 2);
    }

    #[test]
    fn test_count_flow_commas_single_quotes() {
        let line = "'a,b', c";
        assert_eq!(count_flow_commas(line), 1);
    }

    #[test]
    fn test_count_flow_commas_nested_brackets_with_quotes() {
        let line = r#"["a,b", [1,2]], c"#;
        assert_eq!(count_flow_commas(line), 1);
    }

    #[test]
    fn test_count_flow_commas_escaped_quotes() {
        // Escaped quote should not end the quoted state
        let line = r#""a\"b,c", d"#;
        assert_eq!(count_flow_commas(line), 1);
    }
}
