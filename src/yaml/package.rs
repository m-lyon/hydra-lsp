//! The `# @package` header and the package paths Hydra accepts.

use tower_lsp::lsp_types::{Position, Range};

use super::position::utf16_len;

/// The `# @package` header of a config: the package its content is placed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageHeader {
    /// The package as it is written, such as `_global_` or `db.backup`.
    pub package: String,
    /// The range of the package text.
    pub range: Range,
}

impl PackageHeader {
    pub fn is_global(&self) -> bool {
        self.package == GLOBAL
    }

    pub fn segments(&self) -> Vec<PackageSegment<'_>> {
        package_segments(&self.package)
    }
}

const GLOBAL: &str = "_global_";

/// One dotted segment of a package path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageSegment<'a> {
    /// `_global_`: the root of the config.
    Global,
    /// `_group_`: the group of the config, with `/` read as `.`.
    Group,
    /// `_name_`: the name of the config.
    Name,
    /// `_here_`: the package of the config that holds the defaults list.
    Here,
    Key(&'a str),
}

/// The segments of a package path, from a `# @package` header or after the `@` of a
/// defaults-list entry.
pub fn package_segments(package: &str) -> Vec<PackageSegment<'_>> {
    package
        .split('.')
        .filter(|segment| !segment.is_empty())
        .map(|segment| match segment {
            GLOBAL => PackageSegment::Global,
            "_group_" => PackageSegment::Group,
            "_name_" => PackageSegment::Name,
            "_here_" => PackageSegment::Here,
            key => PackageSegment::Key(key),
        })
        .collect()
}

/// The `# @package` header of `content`.
///
/// As in Hydra, the header is the leading run of blank lines and `# @key value` lines; any
/// other line ends it, an ordinary comment included.
pub(super) fn package_header(content: &str) -> Option<PackageHeader> {
    let mut found = None;
    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(directive) = trimmed
            .strip_prefix('#')
            .map(|rest| rest.trim_start_matches('#').trim_start())
            .filter(|rest| rest.starts_with('@'))
        else {
            break;
        };
        let mut parts = directive.split(' ').filter(|part| !part.is_empty());
        let (Some("@package"), Some(package), None) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        // `package` is a slice of `line`.
        let offset = package.as_ptr() as usize - line.as_ptr() as usize;
        let start = utf16_len(&line[..offset]);
        let line_number = index as u32;
        found = Some(PackageHeader {
            package: package.to_string(),
            range: Range::new(
                Position::new(line_number, start),
                Position::new(line_number, start + utf16_len(package)),
            ),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(content: &str) -> Option<(String, Range)> {
        package_header(content).map(|header| (header.package, header.range))
    }

    fn range(line: u32, start: u32, end: u32) -> Range {
        Range::new(Position::new(line, start), Position::new(line, end))
    }

    #[test]
    fn reads_the_package_and_its_range() {
        assert_eq!(
            header("# @package _global_\nkey: 1\n"),
            Some(("_global_".to_string(), range(0, 11, 19)))
        );
        assert_eq!(
            header("\n#@package   db.backup  \nkey: 1\n"),
            Some(("db.backup".to_string(), range(1, 12, 21)))
        );
    }

    #[test]
    fn keywords_and_dotted_paths_split_into_segments() {
        use PackageSegment::*;

        let global = package_header("# @package _global_\n").unwrap();
        assert!(global.is_global());
        assert_eq!(global.segments(), [Global]);

        let mixed = package_header("# @package _group_._name_.extra\n").unwrap();
        assert!(!mixed.is_global());
        assert_eq!(mixed.segments(), [Group, Name, Key("extra")]);

        assert_eq!(package_segments("_here_.a.b"), [Here, Key("a"), Key("b")]);
        assert_eq!(package_segments(""), []);
    }

    #[test]
    fn the_header_ends_at_the_first_other_line() {
        assert_eq!(header("key: 1\n# @package _global_\n"), None);
        assert_eq!(header("# a comment\n# @package _global_\n"), None);
        assert_eq!(
            header("# @other value\n\n# @package a.b\n").map(|(package, _)| package),
            Some("a.b".to_string())
        );
    }

    #[test]
    fn a_file_of_comments_only_keeps_its_header() {
        let parsed = crate::yaml::parse("# @package _global_\n").unwrap();
        assert!(parsed.package.is_some_and(|header| header.is_global()));
        assert!(parsed.tree.is_none());
    }

    #[test]
    fn a_header_without_exactly_one_value_is_not_read() {
        assert_eq!(header("# @package\n"), None);
        assert_eq!(header("# @package a b\n"), None);
        assert_eq!(header("# @packages a\n"), None);
    }
}
