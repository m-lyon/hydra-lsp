//! `# hydrust:` comment directives.
//!
//! A directive comment holds a comma-separated list of `name[value]` directives, such as
//! `# hydrust: convert[all], recursive[false], ignore[missing-argument, unknown-argument]`.
//! The header comments may hold any directive. A comment after YAML content on a
//! `_target_` or parameter line may only hold `ignore`.

use std::collections::HashSet;

use tower_lsp::lsp_types::{Position, Range};

use super::keywords::ConvertMode;
use super::model::{HydraParameter, InstantiateDirectives, RunDirective};
use super::position::{EntrySpan, utf16_len};
use crate::rules::DiagnosticRule;

const IGNORE: &str = "ignore";
const RUN: &str = "run";

/// The directives in the header comments.
#[derive(Debug, Default)]
pub(super) struct HeaderDirectives {
    pub(super) suppressions: HashSet<DiagnosticRule>,
    pub(super) instantiate: InstantiateDirectives,
    pub(super) runs: Vec<RunDirective>,
}

pub(super) fn header_directives(content: &str) -> HeaderDirectives {
    let mut header = HeaderDirectives::default();
    for (line_number, line) in header_comments(content) {
        for directive in directives(line) {
            match directive.name {
                IGNORE => header.suppressions.extend(ignored_rules(directive.value)),
                InstantiateDirectives::CONVERT => {
                    header.instantiate.convert = Some(directive.parameter(
                        line_number,
                        |value| value.parse().ok(),
                        ConvertMode::None,
                    ));
                }
                InstantiateDirectives::RECURSIVE => {
                    header.instantiate.recursive =
                        Some(directive.parameter(line_number, parse_bool, true));
                }
                RUN => header.runs.push(RunDirective {
                    text: directive.value.to_string(),
                    range: Range::new(
                        Position::new(line_number, directive.name_start),
                        Position::new(
                            line_number,
                            directive.value_start + utf16_len(directive.value) + 1,
                        ),
                    ),
                }),
                _ => {}
            }
        }
    }
    header
}

/// The rules an `ignore` directive in the comment on `line` suppresses.
pub(crate) fn inline_suppressions(line: &str) -> HashSet<DiagnosticRule> {
    directives(line)
        .into_iter()
        .filter(|directive| directive.name == IGNORE)
        .flat_map(|directive| ignored_rules(directive.value))
        .collect()
}

/// The comment lines of the header, with their 0-based line numbers.
fn header_comments(content: &str) -> impl Iterator<Item = (u32, &str)> {
    // Header = leading blanks + comment lines. Stop once we see real YAML content.
    content
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map_while(|(index, line)| {
            line.trim_start()
                .starts_with('#')
                .then_some((index as u32, line))
        })
}

/// One `name[value]` directive. The columns are UTF-16 offsets into its line.
#[derive(Debug, PartialEq, Eq)]
struct Directive<'a> {
    name: &'a str,
    value: &'a str,
    name_start: u32,
    value_start: u32,
}

impl Directive<'_> {
    /// This directive as a Hydra parameter. `parse` reads the trimmed value; when it returns
    /// `None` the parameter is marked invalid and carries `fallback` instead.
    fn parameter<T>(
        &self,
        line_number: u32,
        parse: impl FnOnce(&str) -> Option<T>,
        fallback: T,
    ) -> HydraParameter<T> {
        let span = EntrySpan {
            line: line_number,
            key_start: self.name_start,
            value_start: self.value_start,
            value_end: self.value_start + utf16_len(self.value),
        };
        match parse(self.value.trim()) {
            Some(value) => HydraParameter::new(value, false, span),
            None => HydraParameter::new(fallback, true, span),
        }
    }
}

/// The directives of the first `# hydrust:` comment on `line`. An entry that is not
/// `name[value]` is skipped.
fn directives(line: &str) -> Vec<Directive<'_>> {
    let Some(list_start) = directive_list_start(line) else {
        return Vec::new();
    };
    split_top_level(&line[list_start..])
        .filter_map(|(offset, entry)| directive(line, list_start + offset, entry))
        .collect()
}

/// The byte offset of the directive list after `# hydrust:` on `line`.
fn directive_list_start(line: &str) -> Option<usize> {
    line.match_indices('#').find_map(|(hash, _)| {
        let list = line[hash + 1..].trim_start().strip_prefix("hydrust:")?;
        Some(line.len() - list.len())
    })
}

/// `list` split on the commas outside brackets, with each entry's byte offset in `list`.
fn split_top_level(list: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut depth = 0usize;
    let mut entry_start = 0;
    let mut cuts = Vec::new();
    for (index, char) in list.char_indices() {
        match char {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                cuts.push((entry_start, &list[entry_start..index]));
                entry_start = index + 1;
            }
            _ => {}
        }
    }
    cuts.push((entry_start, &list[entry_start..]));
    cuts.into_iter()
}

/// The directive in `entry`, which starts at byte `entry_start` of `line`.
fn directive<'a>(line: &'a str, entry_start: usize, entry: &'a str) -> Option<Directive<'a>> {
    let trimmed = entry.trim();
    let name_start = entry_start + (entry.len() - entry.trim_start().len());
    let (name, rest) = trimmed.split_once('[')?;
    let value = rest.strip_suffix(']')?;
    let name = name.trim_end();
    if name.is_empty() {
        return None;
    }
    let value_start = name_start + trimmed.len() - rest.len();
    Some(Directive {
        name,
        value,
        name_start: utf16_len(&line[..name_start]),
        value_start: utf16_len(&line[..value_start]),
    })
}

fn ignored_rules(value: &str) -> impl Iterator<Item = DiagnosticRule> + '_ {
    value
        .split(',')
        .filter_map(|code| DiagnosticRule::from_code(code.trim()))
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names_and_values(line: &str) -> Vec<(&str, &str)> {
        directives(line)
            .into_iter()
            .map(|directive| (directive.name, directive.value))
            .collect()
    }

    #[test]
    fn test_directives_are_comma_separated() {
        let expected = [
            ("convert", "all"),
            ("recursive", "false"),
            ("ignore", "fake-rule, missing-argument"),
        ];
        for line in [
            "# hydrust: convert[all], recursive[false], ignore[fake-rule, missing-argument]",
            "# hydrust: convert[all],recursive[false],ignore[fake-rule, missing-argument]",
            "#hydrust:convert[all]  ,   recursive[false] ,ignore[fake-rule, missing-argument]  ",
        ] {
            assert_eq!(names_and_values(line), expected, "{line}");
        }
    }

    #[test]
    fn test_malformed_entries_are_skipped() {
        assert_eq!(
            names_and_values("# hydrust: convert, [all], recursive[false"),
            []
        );
        assert_eq!(
            names_and_values("# hydrust: bogus, ignore[unknown-argument]"),
            [("ignore", "unknown-argument")]
        );
        assert_eq!(names_and_values("# just a comment"), []);
    }

    #[test]
    fn test_missing_comma_folds_into_the_first_value() {
        assert_eq!(
            names_and_values("# hydrust: convert[all] recursive[false]"),
            [("convert", "all] recursive[false")]
        );
    }

    #[test]
    fn test_directive_columns() {
        let line = "  # hydrust: ignore[a, b],  convert[ all ]";
        let directives = directives(line);
        let convert = &directives[1];
        assert_eq!(&line[convert.name_start as usize..][..7], "convert");
        assert_eq!(&line[convert.value_start as usize..][..5], " all ");
    }

    #[test]
    fn test_directive_columns_count_utf16() {
        let directives = directives("key: \"😀\"  # hydrust: ignore[x]");
        // The emoji is one char but two UTF-16 code units.
        assert_eq!(directives[0].name_start, 22);
    }

    #[test]
    fn test_header_directives_on_one_line() {
        let header = header_directives(
            "# hydrust: convert[all], recursive[false], ignore[fake-rule, missing-argument]\n\
             a:\n  _target_: pkg.A\n",
        );
        assert_eq!(
            header.suppressions,
            HashSet::from([DiagnosticRule::MissingArgument])
        );
        let convert = header.instantiate.convert.unwrap();
        assert_eq!((convert.value, convert.invalid), (ConvertMode::All, false));
        assert_eq!((convert.key_start, convert.value_start), (11, 19));
        let recursive = header.instantiate.recursive.unwrap();
        assert_eq!((recursive.value, recursive.invalid), (false, false));
        assert_eq!((recursive.key_start, recursive.value_start), (25, 35));
    }

    #[test]
    fn test_run_directives_keep_their_text_and_range() {
        let header = header_directives(
            "# hydrust: run[-cp ../conf -cn config]\n\
             # hydrust: ignore[missing-argument], run[db=mysql,postgres dims=[1,2]]\n\
             # hydrust: run[]\n\
             a: 1\n",
        );
        let texts: Vec<&str> = header.runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(
            texts,
            ["-cp ../conf -cn config", "db=mysql,postgres dims=[1,2]", ""]
        );
        assert_eq!(
            header.runs[0].range,
            Range::new(Position::new(0, 11), Position::new(0, 38))
        );
        assert_eq!(
            header.runs[2].range,
            Range::new(Position::new(2, 11), Position::new(2, 16))
        );
        assert_eq!(
            header.suppressions,
            HashSet::from([DiagnosticRule::MissingArgument])
        );
    }

    #[test]
    fn test_header_stops_at_yaml_content() {
        let header = header_directives("a: 1\n# hydrust: convert[all], ignore[missing-argument]\n");
        assert!(header.suppressions.is_empty());
        assert!(header.instantiate.convert.is_none());
    }

    #[test]
    fn test_inline_suppressions_ignore_instantiate_directives() {
        assert_eq!(
            inline_suppressions("  x: 1  # hydrust: convert[all], ignore[unknown-argument]"),
            HashSet::from([DiagnosticRule::UnknownArgument])
        );
        assert!(inline_suppressions("  x: 1  # hydrust: convert[all]").is_empty());
    }
}
