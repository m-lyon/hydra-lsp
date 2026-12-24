//! `# hydrust:` comment directives.
//!
//! A directive comment holds a comma-separated list of `name[value]` and `name` directives,
//! such as `# hydrust: fragment, convert[all], ignore[missing-argument, unknown-argument]`.
//! The header comments may hold any directive. A comment after YAML content on a
//! `_target_` or parameter line may only hold `ignore`.

use std::collections::HashSet;

use tower_lsp::lsp_types::{Position, Range};

use super::keywords::ConvertMode;
use super::model::{ContextDirectives, HydraParameter, InstantiateDirectives, RunDirective};
use super::position::{EntrySpan, utf16_len};
use crate::rules::DiagnosticRule;

const IGNORE: &str = "ignore";
const RUN: &str = "run";
const FRAGMENT: &str = "fragment";

/// The directives in the header comments.
#[derive(Debug, Default)]
pub(super) struct HeaderDirectives {
    pub(super) suppressions: HashSet<DiagnosticRule>,
    pub(super) instantiate: InstantiateDirectives,
    pub(super) context: ContextDirectives,
}

pub(super) fn header_directives(content: &str) -> HeaderDirectives {
    let mut header = HeaderDirectives::default();
    for (line_number, line) in header_comments(content) {
        for directive in directives(line) {
            let Some(value) = &directive.value else {
                if directive.name == FRAGMENT {
                    let range = directive.range(line_number, FRAGMENT.len() as u32);
                    header.context.fragment.get_or_insert(range);
                }
                continue;
            };
            match directive.name {
                IGNORE => header.suppressions.extend(ignored_rules(value.text)),
                InstantiateDirectives::CONVERT => {
                    header.instantiate.convert = Some(directive.parameter(
                        value,
                        line_number,
                        |value| value.parse().ok(),
                        ConvertMode::None,
                    ));
                }
                InstantiateDirectives::RECURSIVE => {
                    header.instantiate.recursive =
                        Some(directive.parameter(value, line_number, parse_bool, true));
                }
                RUN => header.context.runs.push(RunDirective {
                    text: value.text.to_string(),
                    range: directive.range(
                        line_number,
                        value.start + utf16_len(value.text) + 1 - directive.name_start,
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
        .filter_map(|directive| directive.value)
        .flat_map(|value| ignored_rules(value.text))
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

/// One `name[value]` or `name` directive. The columns are UTF-16 offsets into its line.
#[derive(Debug, PartialEq, Eq)]
struct Directive<'a> {
    name: &'a str,
    name_start: u32,
    value: Option<DirectiveValue<'a>>,
}

/// The text between the brackets of a directive.
#[derive(Debug, PartialEq, Eq)]
struct DirectiveValue<'a> {
    text: &'a str,
    start: u32,
}

impl Directive<'_> {
    fn range(&self, line_number: u32, length: u32) -> Range {
        Range::new(
            Position::new(line_number, self.name_start),
            Position::new(line_number, self.name_start + length),
        )
    }

    /// This directive as a Hydra parameter. `parse` reads the trimmed value; when it returns
    /// `None` the parameter is marked invalid and carries `fallback` instead.
    fn parameter<T>(
        &self,
        value: &DirectiveValue<'_>,
        line_number: u32,
        parse: impl FnOnce(&str) -> Option<T>,
        fallback: T,
    ) -> HydraParameter<T> {
        let span = EntrySpan {
            line: line_number,
            key_start: self.name_start,
            value_start: value.start,
            value_end: value.start + utf16_len(value.text),
        };
        match parse(value.text.trim()) {
            Some(value) => HydraParameter::new(value, false, span),
            None => HydraParameter::new(fallback, true, span),
        }
    }
}

/// The directives of the first `# hydrust:` comment on `line`. A malformed entry is skipped.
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
    let (name, value) = match trimmed.split_once('[') {
        Some((name, rest)) => {
            let value_start = name_start + trimmed.len() - rest.len();
            let value = DirectiveValue {
                text: rest.strip_suffix(']')?,
                start: utf16_len(&line[..value_start]),
            };
            (name.trim_end(), Some(value))
        }
        None => (trimmed, None),
    };
    if name.is_empty() {
        return None;
    }
    Some(Directive {
        name,
        name_start: utf16_len(&line[..name_start]),
        value,
    })
}

/// The rules named in `value`. `missing-argument` also names `fragment-missing-argument`: the
/// same problem in a fragment.
fn ignored_rules(value: &str) -> impl Iterator<Item = DiagnosticRule> + '_ {
    value
        .split(',')
        .filter_map(|code| DiagnosticRule::from_code(code.trim()))
        .flat_map(|rule| {
            let in_fragment = (rule == DiagnosticRule::MissingArgument)
                .then_some(DiagnosticRule::FragmentMissingArgument);
            std::iter::once(rule).chain(in_fragment)
        })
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

    fn names_and_values(line: &str) -> Vec<(&str, Option<&str>)> {
        directives(line)
            .into_iter()
            .map(|directive| (directive.name, directive.value.map(|value| value.text)))
            .collect()
    }

    fn missing_argument_rules() -> HashSet<DiagnosticRule> {
        HashSet::from([
            DiagnosticRule::MissingArgument,
            DiagnosticRule::FragmentMissingArgument,
        ])
    }

    #[test]
    fn test_directives_are_comma_separated() {
        let expected = [
            ("convert", Some("all")),
            ("recursive", Some("false")),
            ("ignore", Some("fake-rule, missing-argument")),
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
        assert_eq!(names_and_values("# hydrust: , [all], recursive[false"), []);
        assert_eq!(
            names_and_values("# hydrust: [bogus], ignore[unknown-argument]"),
            [("ignore", Some("unknown-argument"))]
        );
        assert_eq!(names_and_values("# just a comment"), []);
    }

    #[test]
    fn test_missing_comma_folds_into_the_first_value() {
        assert_eq!(
            names_and_values("# hydrust: convert[all] recursive[false]"),
            [("convert", Some("all] recursive[false"))]
        );
    }

    #[test]
    fn test_bare_words_are_directives_with_no_value() {
        assert_eq!(
            names_and_values("# hydrust: fragment ,ignore[unknown-argument], bogus"),
            [
                ("fragment", None),
                ("ignore", Some("unknown-argument")),
                ("bogus", None),
            ]
        );
    }

    #[test]
    fn test_fragment_directive_takes_no_value() {
        let fragment = |content: &str| header_directives(content).context.fragment;
        let range = |line, start, end| {
            Some(Range::new(
                Position::new(line, start),
                Position::new(line, end),
            ))
        };
        assert_eq!(fragment("# hydrust: fragment\na: 1\n"), range(0, 11, 19));
        assert_eq!(
            fragment("# @package db\n# hydrust: convert[all], fragment\n# hydrust: fragment\n"),
            range(1, 25, 33)
        );
        for content in [
            "# hydrust: fragment[]\n",
            "# hydrust: fragments\n",
            "a: 1\n# hydrust: fragment\n",
        ] {
            assert_eq!(fragment(content), None, "{content:?}");
        }
    }

    #[test]
    fn test_directives_that_need_a_value_are_skipped_without_one() {
        let header = header_directives("# hydrust: run, convert, recursive, ignore\na: 1\n");
        assert!(header.context.runs.is_empty());
        assert!(header.instantiate.convert.is_none());
        assert!(header.instantiate.recursive.is_none());
        assert!(header.suppressions.is_empty());
    }

    #[test]
    fn test_directive_columns() {
        let line = "  # hydrust: ignore[a, b],  convert[ all ]";
        let directives = directives(line);
        let convert = &directives[1];
        assert_eq!(&line[convert.name_start as usize..][..7], "convert");
        let value = convert.value.as_ref().unwrap();
        assert_eq!(&line[value.start as usize..][..5], " all ");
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
        assert_eq!(header.suppressions, missing_argument_rules());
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
        let runs = &header.context.runs;
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(
            texts,
            ["-cp ../conf -cn config", "db=mysql,postgres dims=[1,2]", ""]
        );
        assert_eq!(
            runs[0].range,
            Range::new(Position::new(0, 11), Position::new(0, 38))
        );
        assert_eq!(
            runs[2].range,
            Range::new(Position::new(2, 11), Position::new(2, 16))
        );
        assert_eq!(header.suppressions, missing_argument_rules());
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
