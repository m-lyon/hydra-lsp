//! The text of an override, with the place of its key and its options.

use crate::config::{
    Override, has_wildcard, option_list, split_top_level, sweep_function, unquote,
};

pub(super) struct OverrideText<'t> {
    pub(super) item: Override,
    /// `group@package`, or the dotted key.
    pub(super) key: &'t str,
    pub(super) value: &'t str,
}

/// An option of a group override.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OptionText<'t> {
    Name(&'t str),
    /// hydrust cannot list the configs that it selects.
    Open,
}

impl<'t> OverrideText<'t> {
    /// `None` if Hydra cannot read `text`.
    pub(super) fn parse(text: &'t str) -> Option<Self> {
        let item = Override::parse(text).ok()?;
        let key = text.trim_start_matches(['+', '~']);
        let (key, value) = key.split_once('=').unwrap_or((key, ""));
        Some(Self { item, key, value })
    }

    /// Whether the value is a dictionary, which selects no config.
    pub(super) fn is_dict(&self) -> bool {
        self.value.trim_start().starts_with('{')
    }

    pub(super) fn options(&self) -> impl Iterator<Item = OptionText<'t>> {
        let options = options(self.value).into_iter();
        let options = options.filter(|it| !it.is_empty() && !it.eq_ignore_ascii_case("null"));
        options.map(
            |option| match has_wildcard(option) || option.contains(['$', '(', '{']) {
                true => OptionText::Open,
                false => OptionText::Name(option),
            },
        )
    }
}

/// The values that `value` lists or sweeps over.
pub(super) fn options(value: &str) -> Vec<&str> {
    let trimmed = value.trim();
    let list = match option_list(trimmed) {
        Some(_) => &trimmed[1..trimmed.len() - 1],
        None if sweep_function(trimmed).is_some() => trimmed
            .split_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_default(),
        None => trimmed,
    };
    split_top_level(list, ',')
        .into_iter()
        .map(|option| unquote(option.trim()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_of_an_override_are_its_names() {
        use OptionText::{Name, Open};
        for (text, key, options) in [
            ("db=mysql", "db", vec![Name("mysql")]),
            (
                "+db@a.b=mysql, 'sqlite'",
                "db@a.b",
                vec![Name("mysql"), Name("sqlite")],
            ),
            ("db=[a/b,null]", "db", vec![Name("a/b")]),
            ("db=choice(mysql,x*)", "db", vec![Name("mysql"), Open]),
            ("++db=${other}", "db", vec![Open]),
            ("~db", "db", vec![]),
        ] {
            let item = OverrideText::parse(text).unwrap();
            assert_eq!(item.key, key, "{text}");
            assert_eq!(item.options().collect::<Vec<_>>(), options, "{text}");
        }
        assert!(OverrideText::parse("db").is_none());
    }
}
