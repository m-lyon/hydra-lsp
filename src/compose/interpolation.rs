//! The interpolations that hydrust follows: `${a.b}`, `${a[0].b}`, `${.x}` and `${..x}`.

use crate::yaml::{InterpolationKind, interpolations};

/// A scalar with a `${...}` in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Interpolation {
    /// It gives a string, such as `run-${name}` or `${a}${b}`.
    Text,
    Path {
        /// The number of leading dots. `0` for a path from the root.
        dots: usize,
        keys: Vec<String>,
    },
    /// A resolver, a nested interpolation, or a form that is not read.
    Unsupported,
}

impl Interpolation {
    /// `None` if `text` has no interpolation.
    pub(super) fn parse(text: &str) -> Option<Self> {
        if !text.contains("${") {
            return None;
        }
        let found = interpolations(text).into_iter().next();
        let Some(whole) = found.filter(|found| found.span == (0..text.len())) else {
            return Some(Self::Text);
        };
        Some(match whole.kind {
            InterpolationKind::Key(path) if !path.is_dynamic => Self::Path {
                dots: path.dots,
                keys: path.key_names(),
            },
            _ => Self::Unsupported,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_supported_forms() {
        for (text, dots, keys) in [
            ("${a}", 0, &["a"][..]),
            ("${ a.b }", 0, &["a", "b"]),
            ("${a[0].b}", 0, &["a", "0", "b"]),
            ("${[a][b]}", 0, &["a", "b"]),
            ("${.x}", 1, &["x"]),
            ("${..x.y}", 2, &["x", "y"]),
        ] {
            let keys = keys.iter().map(|key| key.to_string()).collect();
            assert_eq!(
                Interpolation::parse(text),
                Some(Interpolation::Path { dots, keys }),
                "{text}"
            );
        }
    }

    #[test]
    fn a_text_with_more_than_one_interpolation_is_a_string() {
        for text in [
            "run-${a}",
            "${a}-x",
            "${a}${b}",
            "${a.${b}}/${c}",
            "${r:'}'}${a}",
        ] {
            assert_eq!(
                Interpolation::parse(text),
                Some(Interpolation::Text),
                "{text}"
            );
        }
        assert_eq!(Interpolation::parse("a}"), None);
    }

    #[test]
    fn the_other_forms_are_not_supported() {
        for text in [
            "${oc.env:X}",
            "${a.${b}}",
            "${}",
            "${.}",
            "${a..b}",
            "${a[}",
            "${a[0]b}",
            "${a",
        ] {
            assert_eq!(
                Interpolation::parse(text),
                Some(Interpolation::Unsupported),
                "{text}"
            );
        }
    }
}
