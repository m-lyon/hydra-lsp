//! The parameter descriptions in a Google-style docstring.

use std::collections::HashMap;

const SECTIONS: [&str; 6] = [
    "Args:",
    "Arguments:",
    "Parameters:",
    "Keyword Args:",
    "Keyword Arguments:",
    "Other Parameters:",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ParameterDoc {
    pub(crate) type_hint: Option<String>,
    pub(crate) description: String,
}

/// The entries of the parameter sections of `docstring`, by parameter name without stars. The
/// first entry of a name wins.
pub(crate) fn parameter_docs(docstring: &str) -> HashMap<String, ParameterDoc> {
    let mut docs = HashMap::new();
    let mut lines = docstring.lines().peekable();
    while let Some(line) = lines.next() {
        if !SECTIONS.contains(&line.trim()) {
            continue;
        }
        let header_indent = indent_of(line);
        let mut section = Vec::new();
        while let Some(line) =
            lines.next_if(|line| line.trim().is_empty() || indent_of(line) > header_indent)
        {
            section.push(line);
        }
        for (name, doc) in section_entries(&section) {
            docs.entry(name).or_insert(doc);
        }
    }
    docs
}

fn section_entries(section: &[&str]) -> Vec<(String, ParameterDoc)> {
    let written = |line: &&&str| !line.trim().is_empty();
    let Some(entry_indent) = section.iter().find(written).map(|line| indent_of(line)) else {
        return Vec::new();
    };
    let is_start = |line: &str| !line.trim().is_empty() && indent_of(line) <= entry_indent;
    let mut entries = Vec::new();
    let mut rest = section;
    while let Some(start) = rest.iter().position(|line| is_start(line)) {
        let (first, after) = (rest[start], &rest[start + 1..]);
        let end = after.iter().position(|line| is_start(line));
        let (continuation, next) = after.split_at(end.unwrap_or(after.len()));
        rest = next;
        if let Some((name, type_hint, text)) = entry_start(first.trim()) {
            let description = description(text, continuation);
            let doc = ParameterDoc {
                type_hint,
                description,
            };
            entries.push((name.to_string(), doc));
        }
    }
    entries
}

/// The name, type and first description line of the entry `line`: `name: text` or
/// `name (type): text`.
fn entry_start(line: &str) -> Option<(&str, Option<String>, &str)> {
    // Sphinx needs `\*args` for a literal star.
    let line = line.trim_start_matches(['*', '\\']);
    let name_end = line
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|&end| end > 0)?;
    let (name, rest) = line.split_at(name_end);
    let rest = rest.trim_start();
    let Some(in_parentheses) = rest.strip_prefix('(') else {
        return Some((name, None, rest.strip_prefix(':')?.trim()));
    };
    let mut depth = 1;
    let type_end = in_parentheses.find(|c| {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        depth == 0
    })?;
    let (type_hint, rest) = in_parentheses.split_at(type_end);
    let text = rest[1..].trim_start().strip_prefix(':')?.trim();
    let type_hint = type_hint.trim();
    let type_hint = type_hint
        .strip_suffix("optional")
        .map_or(type_hint, |rest| {
            rest.trim_end().strip_suffix(',').unwrap_or(rest)
        });
    let type_hint = Some(type_hint.trim().to_string()).filter(|hint| !hint.is_empty());
    Some((name, type_hint, text))
}

fn description(first: &str, continuation: &[&str]) -> String {
    let written = continuation.iter().filter(|line| !line.trim().is_empty());
    let indent = written.map(|line| indent_of(line)).min().unwrap_or(0);
    let mut lines = vec![first];
    lines.extend(continuation.iter().map(|line| {
        // An empty line can be shorter than the indentation.
        line.get(indent..).unwrap_or_default().trim_end()
    }));
    lines.join("\n").trim().to_string()
}

/// The length in bytes of the white space that `line` starts with.
fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `name|type|description` of each entry, sorted.
    fn docs(docstring: &str) -> Vec<String> {
        let mut found: Vec<_> = parameter_docs(docstring)
            .into_iter()
            .map(|(name, doc)| {
                let type_hint = doc.type_hint.unwrap_or_default();
                format!("{name}|{type_hint}|{}", doc.description)
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn every_section_header_is_read() {
        for header in SECTIONS {
            let docstring = format!("Summary.\n\n    {header}  \n        a: first\n    ");
            assert_eq!(docs(&docstring), ["a||first"], "{header}");
        }
        assert_eq!(
            docs("Args:\n    a: 1\n\nKeyword Args:\n    b: 2\n    a: 3"),
            ["a||1", "b||2"]
        );
    }

    #[test]
    fn entries_can_have_a_type_and_stars() {
        let docstring = "
        Args:
            a (int): with type
            b (dict(str, int), optional): nested
            c(optional): no type
            *args: rest
            \\*\\*kwargs: escaped
            d:
        ";
        assert_eq!(
            docs(docstring),
            [
                "args||rest",
                "a|int|with type",
                "b|dict(str, int)|nested",
                "c||no type",
                "d||",
                "kwargs||escaped",
            ]
        );
    }

    #[test]
    fn a_description_keeps_its_lines_without_the_indentation() {
        let docstring = "
        Args:
            a: first
                second

                  - item
            b:
                below
        ";
        assert_eq!(
            docs(docstring),
            ["a||first\nsecond\n\n  - item", "b||below"]
        );
    }

    #[test]
    fn a_section_ends_at_the_next_one_but_not_at_a_blank_line() {
        let docstring = "
        Args:
            a: first

            b: second
        Returns:
            c: not a parameter
        ";
        assert_eq!(docs(docstring), ["a||first", "b||second"]);
    }

    #[test]
    fn other_text_gives_no_entries() {
        for docstring in [
            "",
            "Args:",
            "Args: a: 1",
            "Summary.\n\na: 1",
            "Args:\na: 1",
            "Args:\n    no colon\n        a: 1",
            "Args:\n    a (int: 1\n    (int): 1\n    : 1\n    é\u{a0}(: 1",
            "Parameters\n----------\na : int\n    text",
        ] {
            assert_eq!(docs(docstring), Vec::<String>::new(), "{docstring:?}");
        }
        // The indentation of the lines cuts a wide space in two.
        assert_eq!(docs("Args:\n  a: é\n   \u{3000}b\n     c").len(), 1);
    }
}
