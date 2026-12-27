//! The value of a `key=value` override, read with the main forms of Hydra's override
//! grammar: `null`, booleans, numbers, quoted and bare strings, lists and dicts.

use std::sync::LazyLock;

use regex::Regex;

use super::tree::{ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, Source};
use crate::yaml::{ConfigScalar, Scalar};

/// The functions of the override grammar that give several values for one key.
const SWEEP_FUNCTIONS: &[&str] = &["choice", "range", "interval", "glob"];
/// The functions that wrap a sweep.
const SWEEP_WRAPPERS: &[&str] = &["shuffle", "sort", "tag"];

static INT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[+-]?(?:0|[1-9](?:_?[0-9])*)$").unwrap());

static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?xi)^[+-]?(?:
            (?:[0-9](?:_?[0-9])*)?\.[0-9](?:_?[0-9])*(?:e[+-]?[0-9](?:_?[0-9])*)?
            |[0-9](?:_?[0-9])*\.(?:e[+-]?[0-9](?:_?[0-9])*)?
            |[0-9](?:_?[0-9])*e[+-]?[0-9](?:_?[0-9])*
            |inf|nan)$",
    )
    .unwrap()
});

/// The name of the function that `value` calls, such as `range` for `range(1,5)`.
fn function_name(value: &str) -> Option<&str> {
    let value = value.trim();
    let (name, rest) = value.split_once('(')?;
    let is_name = !name.is_empty()
        && name
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || char == '_')
        && !name.starts_with(|char: char| char.is_ascii_digit());
    (is_name && rest.ends_with(')')).then_some(name)
}

/// The sweep function that `value` calls, such as `range` for `range(1,5)` or for
/// `shuffle(range(1,5))`.
pub(crate) fn sweep_function(value: &str) -> Option<&str> {
    let name = function_name(value)?;
    if SWEEP_FUNCTIONS.contains(&name) {
        return Some(name);
    }
    if !SWEEP_WRAPPERS.contains(&name) {
        return None;
    }
    let arguments = &value.trim()[name.len() + 1..value.trim().len() - 1];
    split_top_level(arguments, ',')
        .into_iter()
        .find_map(sweep_function)
        // `sort(3,1,2)` is itself a sweep, and `sort([3,1,2])` is a list.
        .or_else(|| (split_top_level(arguments, ',').len() > 1).then_some(name))
}

/// The node for the override value `text`, with `source` on every node.
pub(crate) fn parse_value(text: &str, source: Source) -> ComposedNode {
    let text = text.trim();
    let kind = if let Some(inner) = enclosed(text, '[', ']') {
        ComposedKind::Sequence(
            split_top_level(inner, ',')
                .into_iter()
                .filter(|item| !item.trim().is_empty())
                .map(|item| parse_value(item, source))
                .collect(),
        )
    } else if let Some(inner) = enclosed(text, '{', '}') {
        let mut mapping = ComposedMapping::new(source);
        for item in split_top_level(inner, ',') {
            let parts = split_top_level(item, ':');
            let [key, ..] = parts.as_slice() else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() || parts.len() < 2 {
                continue;
            }
            let value = item[parts[0].len() + 1..].trim();
            mapping.put(ComposedEntry {
                key: unquoted(key).unwrap_or_else(|| key.to_string()),
                key_source: source,
                value: parse_value(value, source),
            });
        }
        ComposedKind::Mapping(mapping)
    } else if let Some(text) = unquoted(text) {
        ComposedKind::Scalar(Scalar::string(&text))
    } else if function_name(text).is_some() {
        ComposedKind::Other
    } else {
        ComposedKind::Scalar(primitive(text))
    };
    ComposedNode::untyped(source, kind)
}

/// A bare value, with the type Hydra gives it. The scalar is written so that
/// [`Scalar::config_value`] gives the same type.
fn primitive(text: &str) -> Scalar {
    if text.eq_ignore_ascii_case("null") {
        Scalar::plain("null")
    } else if text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false") {
        Scalar::plain(&text.to_ascii_lowercase())
    } else if INT.is_match(text) {
        Scalar::plain(text)
    } else if FLOAT.is_match(text) {
        let digits = text.trim_start_matches(['+', '-']);
        if digits.eq_ignore_ascii_case("inf") || digits.eq_ignore_ascii_case("nan") {
            let sign = &text[..text.len() - digits.len()];
            Scalar::plain(&format!("{sign}.{}", digits.to_ascii_lowercase()))
        } else {
            Scalar::plain(text)
        }
    } else {
        // A string, also when YAML reads the text as another type, as it does `yes`.
        Scalar::string(text)
    }
}

/// Whether the values of `left` and `right` are equal in Python, where `1`, `1.0` and
/// `True` are. `None` when a number is not read.
pub(crate) fn equal_in_python(left: &Scalar, right: &Scalar) -> Option<bool> {
    use ConfigScalar::*;
    match (left.config_value(), right.config_value()) {
        (Str(left), Str(right)) => Some(left == right),
        (Null, Null) => Some(true),
        (Str(_) | Null, _) | (_, Str(_) | Null) => Some(false),
        _ => Some(number(left)? == number(right)?),
    }
}

fn number(scalar: &Scalar) -> Option<f64> {
    match scalar.config_value() {
        ConfigScalar::Bool(value) => Some(f64::from(u8::from(value))),
        ConfigScalar::Int(value) => value.map(|value| value as f64),
        ConfigScalar::Float => scalar.text.replace('_', "").parse().ok(),
        ConfigScalar::Null | ConfigScalar::Str(_) => None,
    }
}

/// The value of `scalar` as an override writes it: a string that reads as another type
/// has quotes.
pub(crate) fn as_override_value(scalar: &Scalar) -> String {
    match scalar.config_value() {
        ConfigScalar::Null => "null".to_string(),
        ConfigScalar::Bool(value) => value.to_string(),
        ConfigScalar::Int(Some(value)) => value.to_string(),
        ConfigScalar::Int(None) | ConfigScalar::Float => scalar.text.clone(),
        ConfigScalar::Str(text) => {
            let is_bare = matches!(primitive(text).config_value(), ConfigScalar::Str(_));
            if is_bare && !text.is_empty() {
                text.replace('\n', "\\n")
            } else {
                format!("'{text}'")
            }
        }
    }
}

fn enclosed(text: &str, open: char, close: char) -> Option<&str> {
    text.strip_prefix(open)?.strip_suffix(close)
}

/// The text of a quoted string, with its escapes resolved.
fn unquoted(text: &str) -> Option<String> {
    let quote = text
        .chars()
        .next()
        .filter(|char| matches!(char, '\'' | '"'))?;
    let inner = text[1..].strip_suffix(quote)?;
    if text.len() < 2 {
        return None;
    }
    let mut result = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(char) = chars.next() {
        if char == '\\'
            && chars
                .peek()
                .is_some_and(|next| *next == quote || *next == '\\')
        {
            result.push(chars.next().unwrap());
        } else if char == quote {
            // An unescaped quote inside: the text is not one quoted string.
            return None;
        } else {
            result.push(char);
        }
    }
    Some(result)
}

/// How deep the brackets in `text` can nest: the number of open ones, also in quotes.
pub(super) fn nesting(text: &str) -> usize {
    let mut depth = 0usize;
    let mut deepest = 0;
    for character in text.chars() {
        match character {
            '[' | '{' | '(' => depth += 1,
            ']' | '}' | ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        deepest = deepest.max(depth);
    }
    deepest
}

/// Split `text` at each `separator` that is not escaped or inside brackets or quotes.
pub(crate) fn split_top_level(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    for (index, char) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, char) {
            (_, '\\') => escaped = true,
            (Some(open), _) if char == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(char),
            (None, '[' | '{' | '(') => depth += 1,
            (None, ']' | '}' | ')') => depth = depth.saturating_sub(1),
            (None, _) if char == separator && depth == 0 => {
                parts.push(&text[start..index]);
                start = index + char.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> ComposedNode {
        parse_value(text, Source::Override(0))
    }

    /// The type and text of the scalar that `text` gives.
    fn scalar(text: &str) -> (String, String) {
        let node = value(text);
        let scalar = node.scalar().unwrap_or_else(|| panic!("{text}: a scalar"));
        let kind = match scalar.config_value() {
            ConfigScalar::Null => "null",
            ConfigScalar::Bool(_) => "bool",
            ConfigScalar::Int(_) => "int",
            ConfigScalar::Float => "float",
            ConfigScalar::Str(_) => "str",
        };
        (kind.to_string(), scalar.text.clone())
    }

    /// Each row is checked against Hydra 1.3: `compose(overrides=["+x=<text>"])`.
    #[test]
    fn a_bare_value_has_the_type_hydra_gives_it() {
        let cases = [
            ("null", "null", "null"),
            ("Null", "null", "null"),
            ("true", "bool", "true"),
            ("TRUE", "bool", "true"),
            ("false", "bool", "false"),
            ("3", "int", "3"),
            ("-3", "int", "-3"),
            ("1_000", "int", "1_000"),
            ("1.5e-3", "float", "1.5e-3"),
            ("1e3", "float", "1e3"),
            (".5", "float", ".5"),
            ("inf", "float", ".inf"),
            ("-inf", "float", "-.inf"),
            ("nan", "float", ".nan"),
            // YAML reads these as a boolean or a number. Hydra reads a string.
            ("yes", "str", "yes"),
            ("on", "str", "on"),
            ("0x10", "str", "0x10"),
            ("a b", "str", "a b"),
            ("a/b:c", "str", "a/b:c"),
            ("${db.port}", "str", "${db.port}"),
            ("", "str", ""),
            ("'a b'", "str", "a b"),
            ("'3'", "str", "3"),
            (r#""dq\"x""#, "str", "dq\"x"),
            (r"'it\'s'", "str", "it's"),
        ];
        for (text, kind, expected) in cases {
            assert_eq!(
                scalar(text),
                (kind.to_string(), expected.to_string()),
                "{text}"
            );
        }
    }

    #[test]
    fn lists_and_dicts_nest() {
        let list = value("[a, 'b c', [1]]");
        let items = list.items().unwrap();
        assert_eq!(items[0].scalar().unwrap().text, "a");
        assert_eq!(items[1].scalar().unwrap().text, "b c");
        assert_eq!(items[2].items().unwrap()[0].scalar().unwrap().text, "1");
        assert!(value("[]").items().unwrap().is_empty());

        let dict = value("{a: 1, b: {c: x, d: [1, 2]}, 'e f': 'g, h'}");
        assert_eq!(dict.get("a").unwrap().scalar().unwrap().text, "1");
        assert_eq!(
            dict.get_path(&["b", "c"]).unwrap().scalar().unwrap().text,
            "x"
        );
        assert_eq!(
            dict.get_path(&["b", "d"]).unwrap().items().unwrap().len(),
            2
        );
        assert_eq!(dict.get("e f").unwrap().scalar().unwrap().text, "g, h");
        assert_eq!(dict.source, Source::Override(0));
        assert_eq!(dict.entry("a").unwrap().key_source, Source::Override(0));
    }

    #[test]
    fn a_function_call_is_not_read() {
        assert_eq!(value("int('3')").kind, ComposedKind::Other);
        assert_eq!(value("str(1)").kind, ComposedKind::Other);
    }

    #[test]
    fn finds_sweep_functions() {
        let cases = [
            ("range(1,5)", Some("range")),
            ("choice(a,b)", Some("choice")),
            ("glob(*)", Some("glob")),
            ("interval(0,1)", Some("interval")),
            ("shuffle(range(1,5))", Some("range")),
            ("tag(log, interval(0,1))", Some("interval")),
            ("sort(3,1,2)", Some("sort")),
            ("sort([3,1,2])", None),
            ("int('3')", None),
            ("ranger", None),
            ("'range(1,5)'", None),
            ("a(b", None),
        ];
        for (text, expected) in cases {
            assert_eq!(sweep_function(text), expected, "{text}");
        }
    }
}
