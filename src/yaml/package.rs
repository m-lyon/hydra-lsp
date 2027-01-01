//! The `# @package` header.

use tower_lsp::lsp_types::Range;

use super::position::{line_range, utf16_len};

/// The `# @package` header of a config: the package its content is placed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageHeader {
    /// The package as it is written, such as `_global_` or `db.backup`.
    pub package: String,
    /// The range of the package text.
    pub range: Range,
}

pub(crate) const PACKAGE_DIRECTIVE: &str = "@package";

/// The text of `line` from its `@`, if it is a `# @key value` line.
pub(super) fn header_line(line: &str) -> Option<&str> {
    let comment = line.trim().strip_prefix('#')?;
    let directive = comment.trim_start_matches('#').trim_start();
    directive.starts_with('@').then_some(directive)
}

/// The `# @package` header of `content`.
///
/// As in Hydra, the header is the leading run of blank lines and `# @key value` lines; any
/// other line ends it, an ordinary comment included.
pub(super) fn package_header(content: &str) -> Option<PackageHeader> {
    let mut found = None;
    for (index, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some(directive) = header_line(line) else {
            break;
        };
        let mut parts = directive.split(' ').filter(|part| !part.is_empty());
        let (Some(PACKAGE_DIRECTIVE), Some(package), None) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        // `package` is a slice of `line`.
        let offset = package.as_ptr() as usize - line.as_ptr() as usize;
        let start = utf16_len(&line[..offset]);
        let line_number = index as u32;
        found = Some(PackageHeader {
            package: package.to_string(),
            range: line_range(line_number, start, start + utf16_len(package)),
        });
    }
    found
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::yaml::test_support::range;

    fn header(content: &str) -> Option<(String, Range)> {
        package_header(content).map(|header| (header.package, header.range))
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
        assert!(
            parsed
                .package
                .is_some_and(|header| header.package == "_global_")
        );
        assert!(parsed.tree.is_none());
    }

    #[test]
    fn a_header_without_exactly_one_value_is_not_read() {
        assert_eq!(header("# @package\n"), None);
        assert_eq!(header("# @package a b\n"), None);
        assert_eq!(header("# @packages a\n"), None);
    }
}
