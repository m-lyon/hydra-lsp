//! Whether a text is a Hydra config, from a `# @hydra` comment, a `_target_` key or a
//! top-level `defaults` list.

use std::path::Path;

use super::defaults::DEFAULTS_KEY;
use super::keywords::TARGET_KEY;

/// Whether `path` has a YAML extension: `.yaml` or `.yml`, in any case.
///
/// This is wider than `CONFIG_EXTENSION`, the suffix that Hydra adds to a bare config
/// name. Hydra loads a `.yml` file only when the extension is written explicitly, and
/// only below `version_base="1.2"`. But any YAML file can hold Hydra config, so the
/// files to check and to watch are all YAML files.
pub fn is_yaml_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
}

/// Check if a YAML file is a Hydra configuration file
pub fn is_hydra_text(content: &str) -> bool {
    let mut lines = content.lines();
    while let Some(line) = lines.next() {
        if has_marker_comment(line)
            || has_target_key(line)
            || starts_defaults_list(line, lines.clone())
        {
            return true;
        }
    }
    false
}

/// Whether `line` is a top-level `defaults` key that holds a list. `rest` is the lines
/// after it.
fn starts_defaults_list<'a>(line: &str, rest: impl Iterator<Item = &'a str>) -> bool {
    let Some(value) = defaults_key_value(line) else {
        return false;
    };
    let value = value.trim();
    if !value.is_empty() && !value.starts_with('#') {
        return value.starts_with('[');
    }
    rest.map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .is_some_and(|line| line == "-" || line.starts_with("- "))
}

/// The text after the colon of an unindented `defaults:` key on `line`.
fn defaults_key_value(line: &str) -> Option<&str> {
    let value = value_after_key(line, DEFAULTS_KEY)?;
    (value.is_empty() || value.starts_with(char::is_whitespace)).then_some(value)
}

/// The text after the colon of the key `key` that starts `line`. The key can have quotes.
pub(super) fn value_after_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    ["", "\"", "'"].into_iter().find_map(|quote| {
        line.strip_prefix(quote)?
            .strip_prefix(key)?
            .strip_prefix(quote)?
            .trim_start()
            .strip_prefix(':')
    })
}

/// Whether `line` has `_target_` as a key, in block or flow style, before any comment.
fn has_target_key(line: &str) -> bool {
    line.match_indices(TARGET_KEY).any(|(start, _)| {
        let before = line[..start].trim_end_matches(['"', '\'']).trim_end();
        let after = line[start + TARGET_KEY.len()..].trim_start_matches(['"', '\'']);
        !before.contains('#')
            && (before.is_empty() || before.ends_with(['-', '{', ',']))
            && after.trim_start().starts_with(':')
    })
}

fn has_marker_comment(line: &str) -> bool {
    line.match_indices('#').any(|(hash, _)| {
        let comment = line[hash + 1..].trim_start();
        ["@hydra", "@package", "hydra:", "hydrust:"]
            .iter()
            .any(|marker| comment.starts_with(marker))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_hydra_file_with_target_in_a_flow_mapping() {
        assert!(is_hydra_text("model: {_target_: my.Model, lr: 1}\n"));
    }

    #[test]
    fn test_hydrust_directive_marks_a_hydra_file() {
        assert!(is_hydra_text("# hydrust: run[-cn config]\nname: a\n"));
        assert!(is_hydra_text(
            "# hydrust: ignore[missing-argument], run[]\nname: a\n"
        ));
        assert!(is_hydra_text(
            "# hydrust: ignore[missing-argument]\nname: a\n"
        ));
        assert!(is_hydra_text("#hydrust:run[]\nname: a\n"));
    }

    #[test]
    fn test_marker_comment_counts_on_any_line() {
        let filler = "key: 1\n".repeat(20);
        assert!(is_hydra_text(&format!("{filler}# hydrust: run[]\n")));
        assert!(is_hydra_text(&format!(
            "{filler}name: a  # hydrust: ignore[missing-argument]\n"
        )));
        assert!(is_hydra_text("name: a  # see #1 # @hydra\n"));
        assert!(!is_hydra_text("name: a  # about hydrust: and @hydra\n"));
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
    fn test_is_hydra_file_with_whitespace_in_target() {
        let content = "model:\n  _target_  : my.Model\n  param: 123";
        assert!(is_hydra_text(content));
    }

    #[test]
    fn test_target_that_is_not_a_key() {
        for content in [
            "key_target_: x\n",
            "my_target_: x\n",
            "  # _target_: x\n",
            "name: a  # _target_: x\n",
            "deploy_target_env: prod\n",
            "note: _target_ is a key\n",
        ] {
            assert!(!is_hydra_text(content), "{content:?}");
        }
        assert!(is_hydra_text("- _target_: my.Model\n"));
        assert!(is_hydra_text("model: {lr: 1, _target_: my.Model}\n"));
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
}
