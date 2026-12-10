//! What the cursor is on in a parsed document.

use tower_lsp::lsp_types::Position;

use super::model::{
    ArgKind, EntryKind, HydraObject, InlineArgsText, LineEntry, Parameter, ParsedContent,
};
use super::position::utf16_col_to_byte_offset;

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
        let positional = |index| {
            let (num_args, keyword_keys) = count_param_kinds(&hydra_object.parameters);
            ResolvedParameterContext::Positional {
                index,
                num_args,
                keyword_keys,
            }
        };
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
                positional(count_flow_commas(text_after_bracket, 0, end))
            }
        };
        Some((hydra_object, resolved))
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

/// Count top-level commas in a slice of a YAML flow sequence.
///
/// Tracks `[]` / `{}` nesting depth and quoted strings so commas inside
/// nested structures or string literals are not counted.
fn count_flow_commas(line: &str, start: usize, end: usize) -> u32 {
    let mut depth = 0u32;
    let mut count = 0u32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for ch in line[start..end].chars() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    use tower_lsp::lsp_types::Position;

    use crate::yaml::parse::parse;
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
    fn test_count_flow_commas_ignores_commas_in_quotes() {
        // "a,b" contains a comma but it should not be counted
        let line = r#""a,b", "c", d"#;
        assert_eq!(count_flow_commas(line, 0, line.len()), 2);
    }

    #[test]
    fn test_count_flow_commas_single_quotes() {
        let line = "'a,b', c";
        assert_eq!(count_flow_commas(line, 0, line.len()), 1);
    }

    #[test]
    fn test_count_flow_commas_nested_brackets_with_quotes() {
        let line = r#"["a,b", [1,2]], c"#;
        assert_eq!(count_flow_commas(line, 0, line.len()), 1);
    }

    #[test]
    fn test_count_flow_commas_escaped_quotes() {
        // Escaped quote should not end the quoted state
        let line = r#""a\"b,c", d"#;
        assert_eq!(count_flow_commas(line, 0, line.len()), 1);
    }
}
