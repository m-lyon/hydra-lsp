//! Where the project file writes the config names and the overrides of its blocks.

use std::ops::Range;

use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// A string of a TOML file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TomlText {
    pub(crate) text: String,
    /// The first byte of the string, a quote.
    pub(crate) start: usize,
    /// The bytes of the text between the quotes. `None` if the string has escapes.
    pub(crate) span: Option<Range<usize>>,
}

/// The strings of one `[[context]]` block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BlockText {
    pub(crate) config_names: Vec<TomlText>,
    /// The overrides of each launch, as in [`super::project::ContextBlock::overrides`].
    pub(crate) overrides: Vec<Vec<TomlText>>,
    /// The values of `main` and `compose`.
    pub(crate) entries: Vec<TomlText>,
    /// The values of `config-path` and `config-dir`.
    pub(crate) directories: Vec<TomlText>,
}

/// The strings of each block of the project file `source`, in order.
pub(crate) fn block_texts(source: &str) -> Vec<BlockText> {
    let Ok(document) = DeTable::parse(source) else {
        return Vec::new();
    };
    let document = document.get_ref();
    let table = |table: &DeTable<'_>| table.get("context").and_then(|it| blocks(source, it));
    let in_pyproject = || {
        let tool = document.get("tool")?.get_ref().get("hydrust")?;
        table(tool.get_ref().as_table()?)
    };
    table(document).or_else(in_pyproject).unwrap_or_default()
}

fn blocks(source: &str, contexts: &Spanned<DeValue<'_>>) -> Option<Vec<BlockText>> {
    let contexts = contexts.get_ref().as_array()?.iter();
    let texts = |value: Option<&Spanned<DeValue<'_>>>| {
        value.map_or(Vec::new(), |value| strings(source, value))
    };
    let block = |context: &Spanned<DeValue<'_>>| {
        let context = context.get_ref();
        let overrides = context.get("overrides");
        let launches = overrides.and_then(|overrides| overrides.get_ref().as_array());
        let is_nested = launches.is_some_and(|launches| {
            let mut launches = launches.iter();
            launches.any(|launch| launch.get_ref().is_array())
        });
        BlockText {
            config_names: texts(context.get("config-name")),
            overrides: match launches {
                Some(launches) if is_nested => {
                    launches.iter().map(|launch| texts(Some(launch))).collect()
                }
                _ => vec![texts(overrides)],
            },
            entries: [texts(context.get("main")), texts(context.get("compose"))].concat(),
            directories: [
                texts(context.get("config-path")),
                texts(context.get("config-dir")),
            ]
            .concat(),
        }
    };
    Some(contexts.map(block).collect())
}

/// The string `value`, or the strings of the array `value`.
fn strings(source: &str, value: &Spanned<DeValue<'_>>) -> Vec<TomlText> {
    let items = value.get_ref().as_array();
    let items = items.map_or(vec![value], |items| items.iter().collect());
    let text = |value: &Spanned<DeValue<'_>>| {
        let text = value.get_ref().as_str()?;
        let span = value.span();
        let inner = span.start + 1..span.end.saturating_sub(1);
        let is_literal = source.get(inner.clone()) == Some(text);
        Some(TomlText {
            text: text.to_string(),
            start: span.start,
            span: is_literal.then_some(inner),
        })
    };
    items.into_iter().filter_map(text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_gives_the_place_of_each_string() {
        let block =
            "config-name = 'config'\noverrides = [[\"db=mysql\"], [\"a=\\u0062\", 'x=1']]\n";
        for source in [
            format!("[[context]]\n{block}"),
            format!("[project]\nname = 'x'\n[[tool.hydrust.context]]\n{block}"),
        ] {
            let blocks = block_texts(&source);
            let [found] = blocks.as_slice() else {
                panic!("{blocks:?}");
            };
            let written = |text: &TomlText| {
                let span = text.span.clone();
                (text.text.clone(), span.map(|span| source[span].to_string()))
            };
            let same = |text: &str| (text.to_string(), Some(text.to_string()));
            let names: Vec<_> = found.config_names.iter().map(written).collect();
            assert_eq!(names, [same("config")]);
            let launches: Vec<Vec<_>> = found
                .overrides
                .iter()
                .map(|launch| launch.iter().map(written).collect())
                .collect();
            let expected = [
                vec![same("db=mysql")],
                vec![("a=b".to_string(), None), same("x=1")],
            ];
            assert_eq!(launches, expected);
        }
    }

    #[test]
    fn a_block_with_no_overrides_has_one_launch() {
        let blocks = block_texts("[[context]]\nmain = 'a:b'\n");
        assert_eq!(blocks[0].overrides, [Vec::new()]);
        assert_eq!(block_texts("[[context]"), []);
    }
}
