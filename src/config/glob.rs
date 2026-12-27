//! Glob patterns of the project file.

use ruff_db::system::{SystemPath, SystemPathBuf};

pub(crate) fn has_wildcard(text: &str) -> bool {
    text.contains(['*', '?'])
}

/// Whether the path component `text` matches `pattern`, where `*` is any run of
/// characters and `?` is one. Neither crosses a directory.
pub(crate) fn matches_component(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            backtrack = Some((p, t));
            p += 1;
        } else if let Some((star, matched)) = backtrack {
            p = star + 1;
            t = matched + 1;
            backtrack = Some((star, matched + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|char| *char == '*')
}

/// Whether the components `text` match the components `pattern`. `**` is any number of
/// components, also none. Every other component matches one, by [`matches_component`].
fn matches_components(pattern: &[&str], text: &[&str]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((&"**", rest)) => {
            (0..=text.len()).any(|skipped| matches_components(rest, &text[skipped..]))
        }
        Some((first, rest)) => text.split_first().is_some_and(|(text_first, text_rest)| {
            matches_component(first, text_first) && matches_components(rest, text_rest)
        }),
    }
}

/// Whether the `/`-separated `text` matches the `/`-separated `pattern`.
pub(crate) fn matches_path(pattern: &str, text: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let text: Vec<&str> = text.split('/').collect();
    matches_components(&pattern, &text)
}

/// `path` with `/` between its parts, also on Windows.
pub(crate) fn slashed(path: &SystemPath) -> String {
    path.as_str().replace('\\', "/")
}

/// `path` with `.` and `..` components removed without reading the disk. The components
/// can hold wildcards.
pub(crate) fn normalize(path: &SystemPath) -> SystemPathBuf {
    use std::path::Component;

    let mut normalized = std::path::PathBuf::new();
    for component in path.as_std_path().components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                // The parent of the root is the root.
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normalized.push(".."),
            },
            // A drive prefix and the root keep their own form, so `C:\` stays `C:\`.
            other => normalized.push(other.as_os_str()),
        }
    }
    SystemPathBuf::from_path_buf(normalized).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether the absolute `path` matches the absolute `pattern`.
pub(crate) fn matches_absolute(pattern: &SystemPath, path: &SystemPath) -> bool {
    let pattern: Vec<&str> = pattern.components().map(|part| part.as_str()).collect();
    let path: Vec<&str> = path.components().map(|part| part.as_str()).collect();
    matches_components(&pattern, &path)
}

/// The ancestors of `path` that match the absolute directory `pattern`, nearest first.
pub(crate) fn matching_ancestors<'a>(
    pattern: &'a SystemPath,
    path: &'a SystemPath,
) -> impl Iterator<Item = &'a SystemPath> {
    path.ancestors()
        .skip(1)
        .filter(move |ancestor| matches_absolute(pattern, ancestor))
}

/// The path of `path` from `base`, with `/` separators and `..` where `path` is not under
/// `base`. Both must be absolute and normalised.
pub(crate) fn relative_from(path: &SystemPath, base: &SystemPath) -> String {
    let path: Vec<_> = path.components().collect();
    let base: Vec<_> = base.components().collect();
    let shared = path
        .iter()
        .zip(&base)
        .take_while(|(path, base)| path == base)
        .count();
    let mut parts: Vec<&str> = vec![".."; base.len() - shared];
    parts.extend(path[shared..].iter().map(|component| component.as_str()));
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_star_stays_in_one_component() {
        assert!(matches_component("*", "anything"));
        assert!(matches_component("exp_*", "exp_1"));
        assert!(matches_component("*_v?", "model_v2"));
        assert!(matches_component("a*b*c", "aXbYbZc"));
        assert!(!matches_component("exp_*", "other"));
        assert!(!matches_component("a?", "a"));

        assert!(matches_path("experiment/*", "experiment/baseline"));
        assert!(!matches_path("experiment/*", "experiment/sub/baseline"));
        assert!(!matches_path("*", "experiment/baseline"));
    }

    #[test]
    fn a_double_star_is_any_number_of_directories() {
        let matches = |pattern: &str, path: &str| {
            matches_absolute(SystemPath::new(pattern), SystemPath::new(path))
        };
        // In the middle: none, one and several directories.
        assert!(matches("/ws/research/**/configs", "/ws/research/configs"));
        assert!(matches("/ws/research/**/configs", "/ws/research/a/configs"));
        assert!(matches(
            "/ws/research/**/configs",
            "/ws/research/x/y/a/configs"
        ));
        assert!(!matches("/ws/research/**/configs", "/ws/research/a/other"));
        assert!(!matches("/ws/research/**/configs", "/ws/other/a/configs"));
        // At the end.
        assert!(matches("/ws/research/**", "/ws/research"));
        assert!(matches("/ws/research/**", "/ws/research/a/b"));
        assert!(!matches("/ws/research/**", "/ws/other"));
        // With `*` beside it, and twice.
        assert!(matches("/ws/**/exp_*/configs", "/ws/a/b/exp_1/configs"));
        assert!(!matches("/ws/**/exp_*/configs", "/ws/a/b/other/configs"));
        assert!(matches("/ws/**/a/**/b", "/ws/a/b"));
        assert!(matches("/ws/**/a/**/b", "/ws/x/a/y/z/b"));
        // `**` is a whole component; inside one it is a `*`.
        assert!(!matches("/ws/a**/b", "/ws/a/x/b"));
        assert!(matches("/ws/a**/b", "/ws/axy/b"));

        assert!(matches_path("experiment/**", "experiment/deep/x"));
        assert!(matches_path("**/x", "x"));

        let pattern = SystemPath::new("/ws/research/**/configs");
        let file = SystemPath::new("/ws/research/x/configs/y/configs/experiment/e.yaml");
        let found: Vec<_> = matching_ancestors(pattern, file).collect();
        assert_eq!(
            found,
            [
                SystemPath::new("/ws/research/x/configs/y/configs"),
                SystemPath::new("/ws/research/x/configs"),
            ]
        );
    }

    #[test]
    fn normalises_without_the_disk() {
        // Compared as paths: Windows writes the separators as `\\`.
        for (path, expected) in [
            ("/a/b/../c/./d", "/a/c/d"),
            ("/a/*/../full/*", "/a/full/*"),
            ("a/../../b", "../b"),
            ("/..", "/"),
        ] {
            assert_eq!(
                normalize(SystemPath::new(path)).as_std_path(),
                std::path::Path::new(expected),
                "{path}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn normalising_keeps_the_drive_and_its_root() {
        assert_eq!(
            normalize(SystemPath::new(r"C:\a\b\..\c")).as_str(),
            r"C:\a\c"
        );
        assert_eq!(normalize(SystemPath::new("C:/a/./b")).as_str(), r"C:\a\b");
    }

    #[test]
    fn finds_the_ancestors_a_pattern_matches() {
        let pattern = SystemPath::new("/ws/experiments/*/configs");
        let file = SystemPath::new("/ws/experiments/a/configs/experiment/x.yaml");
        let found: Vec<_> = matching_ancestors(pattern, file).collect();
        assert_eq!(found, [SystemPath::new("/ws/experiments/a/configs")]);

        let outside = SystemPath::new("/ws/experiments/a/b/configs/x.yaml");
        assert_eq!(matching_ancestors(pattern, outside).count(), 0);
    }

    #[test]
    fn a_relative_path_can_leave_the_base() {
        let base = SystemPath::new("/ws/conf/benchmark");
        assert_eq!(
            relative_from(SystemPath::new("/ws/conf/benchmark/sbc"), base),
            "sbc"
        );
        assert_eq!(
            relative_from(SystemPath::new("/ws/conf/full/benchmark/sbc"), base),
            "../full/benchmark/sbc"
        );
    }
}
