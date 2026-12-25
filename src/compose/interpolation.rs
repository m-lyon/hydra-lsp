//! The interpolations that hydrust follows: `${a.b}`, `${a[0].b}`, `${.x}` and `${..x}`.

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
        let Some(inner) = text.strip_prefix("${") else {
            return Some(Self::Text);
        };
        if inner.contains(['"', '\'', '\\']) {
            return Some(Self::Unsupported);
        }
        let Some(end) = closing_brace(inner) else {
            return Some(Self::Unsupported);
        };
        if end + 1 != inner.len() {
            return Some(Self::Text);
        }
        Some(Self::parse_path(inner[..end].trim()).unwrap_or(Self::Unsupported))
    }

    fn parse_path(text: &str) -> Option<Self> {
        let path = text.trim_start_matches('.');
        if path.contains(['$', '{', '}', '(', ')', ':', ',']) || path.contains(char::is_whitespace)
        {
            return None;
        }
        let mut keys = Vec::new();
        for (index, part) in path.split('.').enumerate() {
            let (name, brackets) = match part.split_once('[') {
                Some((name, brackets)) => (name, Some(brackets)),
                None => (part, None),
            };
            // Only the first key can be written as `[key]` with nothing before it.
            if !name.is_empty() {
                keys.push(name);
            } else if index > 0 || brackets.is_none() {
                return None;
            }
            if let Some(brackets) = brackets {
                keys.extend(brackets.strip_suffix(']')?.split("]["));
            }
        }
        let is_plain = |key: &&str| !key.is_empty() && !key.contains(['[', ']']);
        keys.iter().all(is_plain).then(|| Self::Path {
            dots: text.len() - path.len(),
            keys: keys.into_iter().map(str::to_string).collect(),
        })
    }
}

/// The index of the `}` that closes the brace before `text`.
fn closing_brace(text: &str) -> Option<usize> {
    let mut depth = 1;
    for (index, character) in text.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(index);
        }
    }
    None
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
        for text in ["run-${a}", "${a}-x", "${a}${b}", "${a.${b}}/${c}"] {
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
            "${r:'}'}${a}",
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
