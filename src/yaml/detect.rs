//! Whether a text is a Hydra config, from a `# @hydra` comment, a `_target_` key or a
//! top-level `defaults` list.

use super::defaults::DEFAULTS_KEY;
use super::keywords::TARGET_KEY;

/// Check if a YAML file is a Hydra configuration file
pub fn is_hydra_text(content: &str) -> bool {
    has_hydra_comment(content) || has_target_keyword(content) || has_defaults_list(content)
}

/// Whether `content` has a top-level `defaults` key that holds a list.
///
/// Other tools use a top-level `defaults` mapping, as GitHub Actions workflows do, so the
/// key alone is not enough.
fn has_defaults_list(content: &str) -> bool {
    let mut lines = content.lines();
    while let Some(line) = lines.next() {
        let Some(value) = defaults_key_value(line) else {
            continue;
        };
        let value = value.trim();
        if value.starts_with('[') {
            return true;
        }
        if !value.is_empty() && !value.starts_with('#') {
            return false;
        }
        return lines
            .by_ref()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .is_some_and(|line| line == "-" || line.starts_with("- "));
    }
    false
}

/// The text after the colon of an unindented `defaults:` key on `line`.
fn defaults_key_value(line: &str) -> Option<&str> {
    let after_key = ["", "\"", "'"].into_iter().find_map(|quote| {
        line.strip_prefix(quote)?
            .strip_prefix(DEFAULTS_KEY)?
            .strip_prefix(quote)
    })?;
    let value = after_key.trim_start().strip_prefix(':')?;
    (value.is_empty() || value.starts_with(char::is_whitespace)).then_some(value)
}

/// Check for Hydra comment markers (# @hydra, # @package, # hydra:) and for a
/// `# hydrust: run[...]` directive, which states a launch
fn has_hydra_comment(content: &str) -> bool {
    content
        .lines()
        .take(10) // Check first 10 lines
        .any(|line| {
            let trimmed = line.trim();
            trimmed.starts_with("# @hydra")
                || trimmed.starts_with("# @package")
                || trimmed.starts_with("# hydra:")
                || (trimmed.starts_with("# hydrust:") && trimmed.contains("run["))
        })
}

/// Check if content contains `_target_` keyword
fn has_target_keyword(content: &str) -> bool {
    content
        .lines()
        .any(|line| find_valid_target_key(line).is_some())
}

/// Find `_target_` (optionally surrounded by quotes) followed by optional whitespace and ":"
/// in a single line. Returns the position of the opening quote or `_target_` if found,
/// and the offset to `_target_`. Valid only if preceded by whitespace or "- " (single dash
/// with space for YAML lists)
pub(super) fn find_valid_target_key(line: &str) -> Option<(usize, usize)> {
    // Find _target_ in the line
    let target_pos = line.find(TARGET_KEY)?;

    // Check if there's a quote immediately before _target_
    let (key_start, quote_offset) = if target_pos > 0 {
        let prev_char = line[..target_pos].chars().next_back()?;
        if prev_char == '"' || prev_char == '\'' {
            (target_pos - 1, 1)
        } else {
            (target_pos, 0)
        }
    } else {
        (target_pos, 0)
    };

    // Validate prefix (everything before the quote or _target_)
    let prefix = &line[..key_start];

    // Check if prefix matches: optional whitespace, optionally "- " followed by whitespace
    let is_valid_prefix = if let Some(dash_pos) = prefix.rfind('-') {
        // Has a dash - validate: whitespace + "-" + " " + whitespace
        let before_dash = &prefix[..dash_pos];
        let after_dash = &prefix[dash_pos + 1..];

        before_dash.chars().all(|c| c.is_whitespace())
            && after_dash.starts_with(' ')
            && after_dash[1..].chars().all(|c| c.is_whitespace())
    } else {
        // No dash - just whitespace
        prefix.chars().all(|c| c.is_whitespace())
    };

    if !is_valid_prefix {
        return None;
    }

    // Check what comes after _target_
    let after_target = &line[target_pos + TARGET_KEY.len()..];

    // If we have a quote, we need the matching closing quote
    if quote_offset > 0 {
        let quote_char = line[..target_pos].chars().next_back()?;
        let mut chars = after_target.chars();

        // First char must be the closing quote
        if chars.next() != Some(quote_char) {
            return None;
        }

        // Then optional whitespace followed by colon
        for ch in chars {
            if ch == ':' {
                return Some((key_start, quote_offset));
            } else if !ch.is_whitespace() {
                return None;
            }
        }
        None
    } else {
        // No quotes - just optional whitespace then colon
        for ch in after_target.chars() {
            if ch == ':' {
                return Some((key_start, quote_offset));
            } else if !ch.is_whitespace() {
                return None;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_run_directive_marks_a_hydra_file() {
        assert!(is_hydra_text("# hydrust: run[-cn config]\nname: a\n"));
        assert!(is_hydra_text(
            "# hydrust: ignore[missing-argument], run[]\nname: a\n"
        ));
        assert!(!is_hydra_text(
            "# hydrust: ignore[missing-argument]\nname: a\n"
        ));
    }

    #[test]
    fn test_is_hydra_file_with_comment() {
        let content = "# @hydra\nmodel:\n  value: my.Model";
        assert!(is_hydra_text(content));
    }

    #[test]
    fn test_is_hydra_file_with_target() {
        let content = "model:\n  _target_: my.Model\n  param: 123";
        assert!(is_hydra_text(content));
    }

    #[test]
    fn test_is_hydra_file_with_quoted_target() {
        let content = "model:\n  \"_target_\": my.Model\n  param: 123";
        assert!(is_hydra_text(content));

        let content2 = "model:\n  '_target_': my.Model\n  param: 123";
        assert!(is_hydra_text(content2));
    }

    #[test]
    fn test_find_valid_target_key_after_multibyte_whitespace() {
        // U+00A0 is two bytes long.
        assert_eq!(find_valid_target_key("\u{a0}'_target_': x"), Some((2, 1)));
    }

    #[test]
    fn test_is_hydra_file_with_whitespace_in_target() {
        let content = "model:\n  _target_  : my.Model\n  param: 123";
        assert!(is_hydra_text(content));
    }

    #[test]
    fn test_is_hydra_file_with_invalid_quotes() {
        // Opening quote only - this is invalid YAML but we should still not detect it as valid _target_
        let content1 = "model:\n  \"_target_: my.Model\n  param: 123";
        assert!(
            !is_hydra_text(content1),
            "Should not detect opening quote only"
        );

        // Closing quote only - this should not match our pattern
        let content2 = "model:\n  _target_\": my.Model\n  param: 123";
        assert!(
            !is_hydra_text(content2),
            "Should not detect closing quote only"
        );
    }

    #[test]
    fn test_find_valid_target_with_whitespace_prefix() {
        // Valid: whitespace before _target_
        let yaml = "  _target_: some.module.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "    _target_: another.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "\t_target_: tab.Class";
        assert!(is_hydra_text(yaml));
    }

    #[test]
    fn test_find_valid_target_with_list_item() {
        // Valid: dash with space before _target_
        let yaml = "- _target_: some.module.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "  - _target_: another.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "    - _target_: nested.Class";
        assert!(is_hydra_text(yaml));
    }

    #[test]
    fn test_find_valid_target_with_quotes() {
        // Valid: quoted _target_ with whitespace prefix
        let yaml = "  \"_target_\": some.module.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "  '_target_': another.Class";
        assert!(is_hydra_text(yaml));

        // Valid: quoted _target_ with list item
        let yaml = "- \"_target_\": some.module.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "  - '_target_': another.Class";
        assert!(is_hydra_text(yaml));
    }

    #[test]
    fn test_invalid_target_with_invalid_prefix() {
        // Invalid: non-whitespace before _target_
        let yaml = "key_target_: some.module.Class";
        assert!(!is_hydra_text(yaml));

        let yaml = "my_target_: another.Class";
        assert!(!is_hydra_text(yaml));

        let yaml = "some_prefix_target_: test.Class";
        assert!(!is_hydra_text(yaml));
    }

    #[test]
    fn test_invalid_target_with_double_dash() {
        // Invalid: double dash (not valid YAML list marker)
        let yaml = "-- _target_: some.module.Class";
        assert!(!is_hydra_text(yaml));

        let yaml = "  -- _target_: another.Class";
        assert!(!is_hydra_text(yaml));
    }

    #[test]
    fn test_invalid_target_with_dash_no_space() {
        // Invalid: dash without space after it
        let yaml = "-_target_: some.module.Class";
        assert!(!is_hydra_text(yaml));

        let yaml = "  -_target_: another.Class";
        assert!(!is_hydra_text(yaml));
    }

    #[test]
    fn test_invalid_target_with_dash_multiple_spaces() {
        // Note: multiple spaces after dash should still be valid (just whitespace)
        let yaml = "-  _target_: some.module.Class";
        assert!(is_hydra_text(yaml));

        let yaml = "  -   _target_: another.Class";
        assert!(is_hydra_text(yaml));
    }

    #[test]
    fn test_valid_target_commented_out() {
        // Invalid: commented out _target_
        let yaml = "  # _target_: some.module.Class";
        assert!(!is_hydra_text(yaml));

        let yaml = "# - _target_: another.Class";
        assert!(!is_hydra_text(yaml));
    }

    #[test]
    fn test_is_hydra_file_with_defaults_list() {
        for content in [
            "defaults:\n  - base\n  - db: mysql\n",
            "defaults:\n- base\n",
            "defaults: [base, {db: mysql}]\n",
            "defaults: []\n",
            "defaults:  # composed from\n\n  # the base\n  - base\n",
            "name: app\n\"defaults\":\n  - base\n",
            "'defaults' :\n  -\n    db: mysql\n",
        ] {
            assert!(is_hydra_text(content), "{content:?}");
        }
    }

    #[test]
    fn test_defaults_key_that_is_not_a_top_level_list() {
        for content in [
            // A GitHub Actions workflow.
            "name: CI\ndefaults:\n  run:\n    shell: bash\n",
            "defaults: none\n",
            "defaults:\n",
            "job:\n  defaults:\n    - base\n",
            "my_defaults:\n  - base\n",
            "defaults_extra:\n  - base\n",
            "# defaults:\n#   - base\nkey: 1\n",
            "defaults:x\n  - base\n",
        ] {
            assert!(!is_hydra_text(content), "{content:?}");
        }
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
        assert!(!is_hydra_text(yaml));
    }
}
