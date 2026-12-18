//! What the cursor completes, from the parsed document or, for a line that is
//! mid-edit, from the raw text.

use tower_lsp::lsp_types::Position;

use super::keywords::{InstantiateFlag, TARGET_KEY};
use super::model::{EntryKind, ParsedContent, YamlParseError};
use super::position::utf16_col_to_byte_offset;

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

/// The text after the colon of a `_target_` key that starts `line`, or that starts a
/// list item on it.
fn target_key_value(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let line = line.strip_prefix("- ").map_or(line, str::trim_start);
    ["", "\"", "'"].into_iter().find_map(|quote| {
        line.strip_prefix(quote)?
            .strip_prefix(TARGET_KEY)?
            .strip_prefix(quote)?
            .trim_start()
            .strip_prefix(':')
    })
}

impl ParsedContent {
    /// Determine completion context from the entry under the cursor.
    ///
    /// Returns `None` when the cursor line holds no entry, such as a parent
    /// mapping key, a blank line or a comment. Callers should fall back to
    /// `completion_context_from_text` in that case.
    ///
    /// `line_text` is only the current line (not the full document), truncated
    /// at `position.character` by the caller or sliced here. Providing only
    /// the single line avoids the full-document `String` clone on the hot path.
    pub fn completion_context_at(
        &self,
        position: Position,
        line_text: &str,
    ) -> Option<CompletionContext> {
        let entry = self.entry_at(position)?;
        let hydra_object = &self.hydra_objects[entry.object_index];
        let cursor_col = utf16_col_to_byte_offset(line_text, position.character as usize);
        let start_col = utf16_col_to_byte_offset(line_text, entry.start as usize).min(cursor_col);
        let entry_text = &line_text[start_col..cursor_col];
        let value_partial =
            key_colon(entry_text).map(|colon| entry_text[colon + 1..].trim().to_string());

        Some(match (&entry.kind, value_partial) {
            (EntryKind::Target, _) => {
                // `value_start` is a UTF-16 column; convert it to a byte offset so it
                // can slice `line_text` alongside the (already byte-based) cursor.
                let value_start =
                    utf16_col_to_byte_offset(line_text, hydra_object.target.value_start as usize)
                        .min(cursor_col);
                let partial = line_text[value_start..cursor_col].trim().to_string();
                CompletionContext::TargetValue { partial }
            }
            (EntryKind::Keyword(_) | EntryKind::InstantiateFlag(_), None) => {
                CompletionContext::ParameterKey {
                    target: hydra_object.target.value.clone(),
                    partial: entry_text.trim().to_string(),
                }
            }
            (EntryKind::Keyword(key), Some(partial)) => CompletionContext::ParameterValue {
                target: hydra_object.target.value.clone(),
                parameter: key.clone(),
                partial,
            },
            (EntryKind::InstantiateFlag(flag), Some(partial)) => {
                CompletionContext::InstantiateFlagValue {
                    flag: *flag,
                    partial,
                }
            }
            (EntryKind::Positional(_) | EntryKind::InlineArgs(_), _) => CompletionContext::Unknown,
        })
    }
}

/// Get completion context at a position by scanning the raw text.
///
/// This is line-based: it reads the key before the line's first `:`, so on
/// a flow mapping with several entries on one line it can name the wrong
/// one. It only runs when [`ParsedContent::completion_context_at`] finds no
/// entry, such as in a document that does not parse.
pub fn completion_context_from_text(
    content: &str,
    position: Position,
) -> Result<CompletionContext, YamlParseError> {
    let lines: Vec<&str> = content.lines().collect();
    if position.line as usize >= lines.len() {
        return Ok(CompletionContext::Unknown);
    }

    let line = lines[position.line as usize];
    let char_pos = utf16_col_to_byte_offset(line, position.character as usize);
    let prefix = &line[..char_pos];

    // Check if we're completing a _target_ value
    if let Some(partial) = target_key_value(prefix) {
        return Ok(CompletionContext::TargetValue {
            partial: partial.trim().to_string(),
        });
    }

    // Check if we're completing a parameter key
    // Look for _target_ in previous lines to get context
    if let Ok(Some(target_value)) = find_target_in_scope(content, position) {
        // We're in a scope with a _target_, so we might be completing parameters
        let trimmed = prefix.trim();
        if !trimmed.is_empty() {
            if trimmed.contains(':') {
                // Likely completing a parameter value
                let parts: Vec<&str> = trimmed.splitn(2, ':').collect();
                let param_key = parts[0].trim();
                let partial_value = parts[1].trim();
                if let Some(flag) = InstantiateFlag::from_key(param_key) {
                    return Ok(CompletionContext::InstantiateFlagValue {
                        flag,
                        partial: partial_value.to_string(),
                    });
                }
                return Ok(CompletionContext::ParameterValue {
                    target: target_value.to_string(),
                    parameter: param_key.to_string(),
                    partial: partial_value.to_string(),
                });
            } else {
                // Completing a parameter key
                return Ok(CompletionContext::ParameterKey {
                    target: target_value.to_string(),
                    partial: trimmed.to_string(),
                });
            }
        }
    }

    Ok(CompletionContext::Unknown)
}

/// Find the `_target_` value in the current scope (same indentation level)
fn find_target_in_scope(content: &str, position: Position) -> Result<Option<&str>, YamlParseError> {
    let lines: Vec<&str> = content.lines().collect();
    if position.line as usize >= lines.len() {
        return Ok(None);
    }

    // Get current indentation level
    let current_line = lines[position.line as usize];
    let current_indent = current_line.len() - current_line.trim_start().len();

    // Search backwards for _target_ at same indentation
    for i in (0..=position.line as usize).rev() {
        let line = lines[i];
        let line_indent = line.len() - line.trim_start().len();

        // If we hit a line with less indentation, we've left the scope
        if line_indent < current_indent && !line.trim().is_empty() {
            break;
        }

        // Check if this line has _target_
        if line_indent == current_indent
            && let Some(value) = target_key_value(line)
        {
            return Ok(Some(value.trim().trim_matches('"').trim_matches('\'')));
        }
    }

    Ok(None)
}

/// Represents the context for code completion in a YAML file. The context can be
/// either completing a target value, a parameter key for a specific target, or unknown.
#[derive(Debug, PartialEq, Eq)]
pub enum CompletionContext {
    TargetValue {
        partial: String,
    },
    ParameterKey {
        target: String,
        partial: String,
    },
    ParameterValue {
        target: String,
        parameter: String,
        partial: String,
    },
    /// The value of `_partial_`, `_recursive_` or `_convert_`.
    InstantiateFlagValue {
        flag: InstantiateFlag,
        partial: String,
    },
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    use tower_lsp::lsp_types::Position;

    use crate::yaml::lookup::ResolvedParameterContext;
    use crate::yaml::parse;
    use crate::yaml::test_support::{positional, target_and_parameter};

    /// The position on `line` just after the first `needle`.
    fn after(content: &str, line: u32, needle: &str) -> Position {
        let text = content.lines().nth(line as usize).unwrap();
        let col = text
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {text:?}"));
        Position::new(line, (col + needle.len()) as u32)
    }

    fn completion(parsed: &ParsedContent, content: &str, position: Position) -> CompletionContext {
        let line = content.lines().nth(position.line as usize).unwrap();
        parsed.completion_context_at(position, line).unwrap()
    }

    fn keyword(key: &str) -> ResolvedParameterContext {
        ResolvedParameterContext::Keyword(key.to_string())
    }

    fn parameter_value(target: &str, parameter: &str, partial: &str) -> CompletionContext {
        CompletionContext::ParameterValue {
            target: target.to_string(),
            parameter: parameter.to_string(),
            partial: partial.to_string(),
        }
    }

    #[test]
    fn test_get_completion_context_target_value() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 15); // After _target_:
        let context = completion_context_from_text(content, position).unwrap();
        match context {
            CompletionContext::TargetValue { partial } => {
                assert_eq!(partial, "myp");
            }
            _ => panic!("Expected TargetValue context"),
        }
    }

    #[test]
    fn test_get_completion_context_parameter_key() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(3, 6); // On hidden_size key
        let context = completion_context_from_text(content, position).unwrap();
        match context {
            CompletionContext::ParameterKey { target, partial } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(partial, "hidd");
            }
            _ => panic!("Expected ParameterKey context"),
        }
    }
    #[test]
    fn test_get_completion_context_parameter_value() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(3, 17);
        let context = completion_context_from_text(content, position).unwrap();
        match context {
            CompletionContext::ParameterValue {
                target,
                parameter,
                partial,
            } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(parameter, "hidden_size");
                assert_eq!(partial, "25");
            }
            _ => panic!("Expected ParameterValue context"),
        }
    }

    #[test]
    fn test_completion_context_recursive_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: t
"#;
        let position = Position::new(3, 16);
        assert_eq!(
            completion_context_from_text(content, position).unwrap(),
            CompletionContext::InstantiateFlagValue {
                flag: InstantiateFlag::Recursive,
                partial: "t".to_string(),
            }
        );
    }

    #[test]
    fn test_completion_context_convert_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _convert_: par
"#;
        let position = Position::new(3, 17);
        assert_eq!(
            completion_context_from_text(content, position).unwrap(),
            CompletionContext::InstantiateFlagValue {
                flag: InstantiateFlag::Convert,
                partial: "par".to_string(),
            }
        );
    }

    #[test]
    fn test_completion_context_at_target_value_partial() {
        // Cursor mid-way through the target value on a fully-parsed line.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        // Line 2: "  _target_: myproject.Model"
        //          0123456789012345678
        // value_start for "myproject.Model" is 12 (after "_target_: ").
        let parsed = parse(content).unwrap();
        // cursor at col 15 → "myp" typed so far
        let ctx = parsed
            .completion_context_at(Position::new(2, 15), "  _target_: myproject.Model")
            .unwrap();
        match ctx {
            CompletionContext::TargetValue { partial } => assert_eq!(partial, "myp"),
            _ => panic!("expected TargetValue"),
        }
    }

    #[test]
    fn test_completion_context_at_target_value_full() {
        // Cursor past the end of the value — partial is the full value.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = parse(content).unwrap();
        let line = "  _target_: myproject.Model";
        let ctx = parsed
            .completion_context_at(Position::new(2, line.len() as u32), line)
            .unwrap();
        match ctx {
            CompletionContext::TargetValue { partial } => {
                assert_eq!(partial, "myproject.Model")
            }
            _ => panic!("expected TargetValue"),
        }
    }

    #[test]
    fn test_completion_context_at_parameter_key() {
        // Cursor on a parameter line, before the colon → ParameterKey.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = parse(content).unwrap();
        // Line 3: "  hidden_size: 256", cursor at col 6 → "hidd"
        let ctx = parsed
            .completion_context_at(Position::new(3, 6), "  hidden_size: 256")
            .unwrap();
        match ctx {
            CompletionContext::ParameterKey { target, partial } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(partial, "hidd");
            }
            _ => panic!("expected ParameterKey, got {:?}", ctx),
        }
    }

    #[test]
    fn test_completion_context_at_parameter_value() {
        // Cursor after the colon → ParameterValue.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = parse(content).unwrap();
        // Line 3: "  hidden_size: 256", cursor at col 17 → "25"
        let ctx = parsed
            .completion_context_at(Position::new(3, 17), "  hidden_size: 256")
            .unwrap();
        match ctx {
            CompletionContext::ParameterValue {
                target,
                parameter,
                partial,
            } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(parameter, "hidden_size");
                assert_eq!(partial, "25");
            }
            _ => panic!("expected ParameterValue, got {:?}", ctx),
        }
    }

    #[test]
    fn test_completion_context_at_instantiate_flag_values() {
        for (flag, value, partial) in [
            (InstantiateFlag::Partial, "true", "t"),
            (InstantiateFlag::Recursive, "false", "f"),
            (InstantiateFlag::Convert, "partial", "par"),
            (InstantiateFlag::Partial, "t", "t"),
            (InstantiateFlag::Convert, "", ""),
        ] {
            let key = flag.key();
            let line = format!("  {key}: {value}");
            let content = format!("model:\n  _target_: myproject.Model\n{line}\n");
            let parsed = parse(&content).unwrap();
            assert!(target_and_parameter(&parsed, Position::new(2, 5)).is_none());
            assert_eq!(
                parsed.completion_context_at(Position::new(2, 5), &line),
                Some(CompletionContext::ParameterKey {
                    target: "myproject.Model".to_string(),
                    partial: key[..3].to_string(),
                })
            );
            let column = 2 + key.len() + 2 + partial.len();
            assert_eq!(
                parsed.completion_context_at(Position::new(2, column as u32), &line),
                Some(CompletionContext::InstantiateFlagValue {
                    flag,
                    partial: partial.to_string(),
                }),
                "on {line:?}"
            );
        }
    }

    #[test]
    fn test_completion_context_at_nested_instantiate_flags() {
        let content = "model:\n  _target_: myproject.Outer\n  _partial_: true\n  child:\n    _target_: myproject.Inner\n    _recursive_: false\n    _convert_: all\n";
        let parsed = parse(content).unwrap();
        for (line_number, target, flag, value) in [
            (2, "myproject.Outer", InstantiateFlag::Partial, "true"),
            (5, "myproject.Inner", InstantiateFlag::Recursive, "false"),
            (6, "myproject.Inner", InstantiateFlag::Convert, "all"),
        ] {
            let line = content.lines().nth(line_number).unwrap();
            let on_value = Position::new(line_number as u32, line.len() as u32);
            assert_eq!(
                parsed.completion_context_at(on_value, line),
                Some(CompletionContext::InstantiateFlagValue {
                    flag,
                    partial: value.to_string(),
                })
            );
            assert!(parsed.parameter_at(on_value).is_none());
            let key_column = line.find('_').unwrap() + 3;
            assert_eq!(
                parsed.completion_context_at(
                    Position::new(line_number as u32, key_column as u32),
                    line
                ),
                Some(CompletionContext::ParameterKey {
                    target: target.to_string(),
                    partial: flag.key()[..3].to_string(),
                })
            );
        }
    }

    #[test]
    fn test_completion_context_at_unrecognized_line_returns_none() {
        // Cursor on a line with no entry
        // (e.g. a parent mapping key line).
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = parse(content).unwrap();
        // Line 1: "model:" — not a target or parameter line.
        let ctx = parsed.completion_context_at(Position::new(1, 3), "model:");
        assert!(ctx.is_none(), "expected None for non-target/param line");
    }

    #[test]
    fn test_completion_context_at_positional_args_unknown() {
        // Cursor on an _args_ positional line → Unknown (no key completion).
        let content = "\nmodel:\n  _target_: myproject.Model\n  _args_:\n    - val\n";
        let parsed = parse(content).unwrap();
        // Line 4: "    - val" — a Positional parameter line.
        let ctx = parsed
            .completion_context_at(Position::new(4, 5), "    - val")
            .unwrap();
        assert!(
            matches!(ctx, CompletionContext::Unknown),
            "expected Unknown for positional args"
        );
    }

    #[test]
    fn test_completion_context_at_non_ascii_param_key() {
        // Regression: a multi-byte character before the cursor must not cause a
        // mid-`char` byte slice panic. UTF-16 column 6 lands inside the `é`'s
        // UTF-8 byte sequence when treated as a byte index.
        let content = "\nmodel:\n  _target_: myproject.Model\n  café: 256\n";
        let parsed = parse(content).unwrap();
        let ctx = parsed
            .completion_context_at(Position::new(3, 6), "  café: 256")
            .expect("expected a completion context, not a panic");
        match ctx {
            CompletionContext::ParameterKey { target, partial } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(partial, "café");
            }
            _ => panic!("expected ParameterKey, got {:?}", ctx),
        }
    }

    #[test]
    fn test_completion_context_at_non_ascii_target_value() {
        // Regression: non-ASCII inside a `_target_` value must not panic the
        // value slice.
        let content = "\nmodel:\n  _target_: café.Model\n";
        let parsed = parse(content).unwrap();
        let line = "  _target_: café.Model";
        // UTF-16 column 16 is just after `é` (1 unit) but byte 16 is mid-`é`.
        let ctx = parsed
            .completion_context_at(Position::new(2, 16), line)
            .expect("expected a completion context, not a panic");
        match ctx {
            CompletionContext::TargetValue { partial } => assert_eq!(partial, "café"),
            _ => panic!("expected TargetValue, got {:?}", ctx),
        }
    }

    #[test]
    fn test_key_colon() {
        assert_eq!(key_colon("lr: 1"), Some(2));
        assert_eq!(key_colon("lr:"), Some(2));
        assert_eq!(key_colon("lr"), None);
        assert_eq!(key_colon("a:b: 1"), Some(3));
        assert_eq!(key_colon("lr:1, wd: 2"), Some(8));
        assert_eq!(key_colon("\"a: b\": 1"), Some(6));
        assert_eq!(key_colon("\"a\\\": b\":1"), Some(8));
        assert_eq!(key_colon("'it''s: x' : 1"), Some(11));
        assert_eq!(key_colon("\"unclosed: 1"), None);
    }

    #[test]
    fn test_flow_mapping_each_key_and_value() {
        let content = "model: {_target_: m.Model, lr: 1, wd: 22}\n";
        let parsed = parse(content).unwrap();

        let target = parsed
            .target_at_position(after(content, 0, "m.Mo"))
            .unwrap();
        assert_eq!(target.target.value, "m.Model");
        assert_eq!(
            completion(&parsed, content, after(content, 0, "m.Mo")),
            CompletionContext::TargetValue {
                partial: "m.Mo".to_string()
            }
        );

        for (key, value) in [("lr", "1"), ("wd", "22")] {
            let on_key = after(content, 0, &format!(", {}", &key[..1]));
            let on_value = after(content, 0, &format!("{key}: {}", &value[..1]));
            for position in [on_key, on_value] {
                assert_eq!(
                    target_and_parameter(&parsed, position),
                    Some(("m.Model".to_string(), keyword(key)))
                );
                assert!(parsed.target_at_position(position).is_none());
            }
            assert_eq!(
                completion(&parsed, content, on_key),
                CompletionContext::ParameterKey {
                    target: "m.Model".to_string(),
                    partial: key[..1].to_string(),
                }
            );
            assert_eq!(
                completion(&parsed, content, on_value),
                parameter_value("m.Model", key, &value[..1])
            );
        }

        assert_eq!(
            completion(&parsed, content, after(content, 0, "lr: ")),
            parameter_value("m.Model", "lr", "")
        );
    }

    #[test]
    fn test_flow_mapping_nested_targets_on_one_line() {
        let content = "model: {_target_: m.Outer, child: {_target_: m.Inner}}\n";
        let parsed = parse(content).unwrap();

        let outer = parsed
            .target_at_position(after(content, 0, "m.Ou"))
            .unwrap();
        assert_eq!(outer.target.value, "m.Outer");
        assert_eq!(
            outer.target_prefix_at(after(content, 0, "_target_: m").character),
            Some("m")
        );
        let inner = parsed
            .target_at_position(after(content, 0, "m.In"))
            .unwrap();
        assert_eq!(inner.target.value, "m.Inner");

        assert_eq!(
            target_and_parameter(&parsed, after(content, 0, "chi")),
            Some(("m.Outer".to_string(), keyword("child")))
        );
    }

    #[test]
    fn test_multi_line_flow_mapping_shared_parameter_line() {
        let content = "model: {_target_: m.Model,\n  lr: 1, wd: 2}\n";
        let parsed = parse(content).unwrap();
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "lr:")),
            Some(("m.Model".to_string(), keyword("lr")))
        );
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "wd:")),
            Some(("m.Model".to_string(), keyword("wd")))
        );
    }

    #[test]
    fn test_multi_line_flow_mapping_inline_args_then_keyword() {
        let content = "model: {_target_: m.Model,\n  _args_: [1, 2], lr: 3}\n";
        let parsed = parse(content).unwrap();
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "lr: 3")),
            Some(("m.Model".to_string(), keyword("lr")))
        );
        assert_eq!(
            completion(&parsed, content, after(content, 1, "lr: 3")),
            parameter_value("m.Model", "lr", "3")
        );
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "[1, ")),
            Some(("m.Model".to_string(), positional(1, 2, &["lr"])))
        );
    }

    /// `_partial_` on a line with a regular parameter must not hide it from
    /// signature help.
    #[test]
    fn test_flow_mapping_instantiate_flag_shares_line_with_parameter() {
        let content = "model: {_target_: m.Model, _partial_: true, lr: 1}\n";
        let parsed = parse(content).unwrap();
        assert_eq!(
            target_and_parameter(&parsed, after(content, 0, "lr: ")),
            Some(("m.Model".to_string(), keyword("lr")))
        );
        let on_partial = after(content, 0, "_partial_: t");
        assert!(target_and_parameter(&parsed, on_partial).is_none());
        assert_eq!(
            completion(&parsed, content, on_partial),
            CompletionContext::InstantiateFlagValue {
                flag: InstantiateFlag::Partial,
                partial: "t".to_string(),
            }
        );
    }

    fn has_target_key(content: &str) -> bool {
        content.lines().any(|line| target_key_value(line).is_some())
    }

    #[test]
    fn test_target_key_value() {
        assert_eq!(target_key_value("_target_: my.Model"), Some(" my.Model"));
        assert_eq!(target_key_value("  - '_target_' : a: b"), Some(" a: b"));
        assert_eq!(target_key_value("_target_:"), Some(""));
        assert_eq!(target_key_value("_target_"), None);
    }

    #[test]
    fn test_target_key_after_multibyte_whitespace() {
        // U+00A0 is two bytes long.
        assert_eq!(target_key_value("\u{a0}'_target_': x"), Some(" x"));
    }

    #[test]
    fn test_target_key_with_invalid_quotes() {
        // Opening quote only - this is invalid YAML but we should still not detect it as valid _target_
        let content1 = "model:\n  \"_target_: my.Model\n  param: 123";
        assert!(
            !has_target_key(content1),
            "Should not detect opening quote only"
        );

        // Closing quote only - this should not match our pattern
        let content2 = "model:\n  _target_\": my.Model\n  param: 123";
        assert!(
            !has_target_key(content2),
            "Should not detect closing quote only"
        );
    }

    #[test]
    fn test_target_key_with_whitespace_prefix() {
        // Valid: whitespace before _target_
        let yaml = "  _target_: some.module.Class";
        assert!(has_target_key(yaml));

        let yaml = "    _target_: another.Class";
        assert!(has_target_key(yaml));

        let yaml = "\t_target_: tab.Class";
        assert!(has_target_key(yaml));
    }

    #[test]
    fn test_target_key_with_list_item() {
        // Valid: dash with space before _target_
        let yaml = "- _target_: some.module.Class";
        assert!(has_target_key(yaml));

        let yaml = "  - _target_: another.Class";
        assert!(has_target_key(yaml));

        let yaml = "    - _target_: nested.Class";
        assert!(has_target_key(yaml));
    }

    #[test]
    fn test_target_key_with_quotes() {
        // Valid: quoted _target_ with whitespace prefix
        let yaml = "  \"_target_\": some.module.Class";
        assert!(has_target_key(yaml));

        let yaml = "  '_target_': another.Class";
        assert!(has_target_key(yaml));

        // Valid: quoted _target_ with list item
        let yaml = "- \"_target_\": some.module.Class";
        assert!(has_target_key(yaml));

        let yaml = "  - '_target_': another.Class";
        assert!(has_target_key(yaml));
    }

    #[test]
    fn test_invalid_target_with_invalid_prefix() {
        // Invalid: non-whitespace before _target_
        let yaml = "key_target_: some.module.Class";
        assert!(!has_target_key(yaml));

        let yaml = "my_target_: another.Class";
        assert!(!has_target_key(yaml));

        let yaml = "some_prefix_target_: test.Class";
        assert!(!has_target_key(yaml));
    }

    #[test]
    fn test_invalid_target_with_double_dash() {
        // Invalid: double dash (not valid YAML list marker)
        let yaml = "-- _target_: some.module.Class";
        assert!(!has_target_key(yaml));

        let yaml = "  -- _target_: another.Class";
        assert!(!has_target_key(yaml));
    }

    #[test]
    fn test_invalid_target_with_dash_no_space() {
        // Invalid: dash without space after it
        let yaml = "-_target_: some.module.Class";
        assert!(!has_target_key(yaml));

        let yaml = "  -_target_: another.Class";
        assert!(!has_target_key(yaml));
    }

    #[test]
    fn test_invalid_target_with_dash_multiple_spaces() {
        // Note: multiple spaces after dash should still be valid (just whitespace)
        let yaml = "-  _target_: some.module.Class";
        assert!(has_target_key(yaml));

        let yaml = "  -   _target_: another.Class";
        assert!(has_target_key(yaml));
    }

    #[test]
    fn test_valid_target_commented_out() {
        // Invalid: commented out _target_
        let yaml = "  # _target_: some.module.Class";
        assert!(!has_target_key(yaml));

        let yaml = "# - _target_: another.Class";
        assert!(!has_target_key(yaml));
    }

    #[test]
    fn test_multiline_yaml_with_invalid_targets() {
        let yaml = r#"
config:
  prefix_target_: some.module.Class
  param1: value1

items:
  key_target_: not.a.valid.Target
"#;
        assert!(!has_target_key(yaml));
    }
}
