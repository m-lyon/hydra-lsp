//! Go to definition, hover and completion for the keys of `${...}` interpolations.

use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Position, Range, TextEdit,
};

use crate::compose::{Composition, NamedKey};
use crate::config::{
    BUILT_IN_RESOLVERS, ComposedKind, ComposedNode, ConfigDocument, ConfigId, Source, select,
};
use crate::ide::composed_calls::{ConfigPlace, DocumentCompositions, without_repeats};
use crate::ide::launches::shown_path;
use crate::python::environment::PythonConfig;
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{
    ConfigScalar, ParsedContent, Scalar, contains, is_key_character, line_range,
    utf16_col_to_byte_offset, utf16_len,
};

/// A hover shows this many lines of a value.
const SHOWN_LINES: usize = 20;

/// The key of an interpolation under the cursor: `${db.port}` on `db` names `db`.
struct KeyAtCursor<'a> {
    /// The path in the file of the value with the interpolation.
    value: &'a [String],
    dots: usize,
    keys: Vec<String>,
    range: Range,
}

/// The launches whose keys an interpolation of a document can name, each with its label.
struct Scopes {
    launches: Vec<(String, Arc<Composition>)>,
    path: SystemPathBuf,
}

fn key_at(content: &ParsedContent, position: Position) -> Option<KeyAtCursor<'_>> {
    content.interpolations.iter().find_map(|found| {
        let path = found.interpolation.key_path()?;
        let index = path
            .keys
            .iter()
            .position(|(_, range)| contains(*range, position))?;
        let (_, range) = path.keys[index];
        Some(KeyAtCursor {
            value: &found.path,
            dots: path.dots,
            keys: path.key_names()[..=index].to_vec(),
            range,
        })
    })
}

impl Scopes {
    /// With no launch, the document is the only config.
    fn new(
        db: &dyn ty_python_semantic::Db,
        doc: Document,
        launches: Option<&DocumentCompositions>,
    ) -> Option<Self> {
        let path = doc.path(db)?.to_path_buf();
        let launches = match launches {
            Some(launches) => launches.compositions(),
            None => {
                let parsed = parsed_yaml(db, doc);
                let tree = parsed.result().ok()?.tree.as_ref()?;
                let alone = Composition::of_document(ConfigDocument::Open(doc), path.clone(), tree);
                vec![(String::new(), Arc::new(alone))]
            }
        };
        Some(Self { launches, path })
    }

    /// The path in each launch of the value at `value` in the document. A launch can load the
    /// document at two packages.
    fn values(&self, value: &[String]) -> Vec<(&str, &Composition, Vec<String>)> {
        let mut found = Vec::new();
        for (label, composition) in &self.launches {
            for id in composition.configs_at(&self.path) {
                let package = package_of(composition, id);
                let path = package.map(str::to_string).chain(value.iter().cloned());
                found.push((label.as_str(), &**composition, path.collect()));
            }
        }
        found
    }

    /// The path of the key that `key` names in each launch.
    fn named(&self, key: &KeyAtCursor<'_>) -> Vec<(&str, &Composition, Vec<String>)> {
        let values = self.values(key.value).into_iter();
        values
            .filter_map(|(label, composition, value)| {
                match composition.view().named_key(&value, key.dots, &key.keys) {
                    NamedKey::Found(path) => Some((label, composition, path)),
                    _ => None,
                }
            })
            .collect()
    }
}

pub(super) fn package_of(composition: &Composition, id: ConfigId) -> impl Iterator<Item = &str> {
    let package = composition.config(id).package.as_str();
    package.split('.').filter(move |_| !package.is_empty())
}

/// Where the key under the cursor is written, in each launch.
pub(crate) fn definition_places(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Vec<ConfigPlace> {
    let Some(key) = key_at(content, position) else {
        return Vec::new();
    };
    let Some(scopes) = Scopes::new(db, doc, launches) else {
        return Vec::new();
    };
    let named = scopes.named(&key).into_iter();
    without_repeats(
        named
            .filter_map(|(_, composition, path)| place_of(db, composition, &path))
            .collect(),
    )
}

/// Where the last config that has the key at `path` writes it.
fn place_of(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    path: &[String],
) -> Option<ConfigPlace> {
    let (key, parent) = path.split_last()?;
    let parent = select(&composition.root, parent)?;
    let Some(mapping) = parent.mapping() else {
        return place(composition, select(parent, &[key])?.source);
    };
    // An override has no place, but a config below it can have the key too.
    place(composition, mapping.entry(key)?.key_source).or_else(|| {
        mapping.sources.iter().rev().find_map(|source| {
            let parsed = composition.document_of(*source)?.parsed(db);
            let tree = parsed.result().ok()?.tree.as_ref()?;
            let written = tree.mapping_at(source.range()?)?.entry(key)?;
            let (file, _) = composition.location(*source)?;
            Some((file.to_path_buf(), written.key.range))
        })
    })
}

fn place(composition: &Composition, source: Source) -> Option<ConfigPlace> {
    let (path, range) = composition.location(source)?;
    Some((path.to_path_buf(), range))
}

/// The value of the key under the cursor as Markdown, with the label of each launch, and the
/// range of the key.
pub(crate) fn interpolation_values(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    doc: Document,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Option<(Vec<(String, String)>, Range)> {
    let key = key_at(content, position)?;
    let scopes = Scopes::new(db, doc, launches)?;
    let mut texts = Vec::new();
    for (label, composition, path) in scopes.named(&key) {
        let written = select(&composition.root, &path)?;
        let value = composition.view().value(&path).unwrap_or(written);
        let mut text = entry_block(&path.join("."), value);
        let set_by = match composition.location(written.source) {
            // The configs that merge into a mapping are not listed.
            _ if written.mapping().is_some() => None,
            Some((file, _)) => Some(format!("Set in `{}`", shown_path(db, python, file))),
            None => Some("Set by an override".to_string()),
        };
        if let Some(set_by) = set_by {
            text.push_str(&format!("\n\n{set_by}"));
        }
        texts.push((format!("`{label}`"), text));
    }
    (!texts.is_empty()).then_some((texts, key.range))
}

/// The entry `key` with its value as a Markdown code block.
pub(super) fn entry_block(key: &str, value: &ComposedNode) -> String {
    let mut lines = Vec::new();
    write_entry(key, value, 0, &mut lines);
    if lines.len() > SHOWN_LINES {
        lines.truncate(SHOWN_LINES);
        lines.push("# ...".to_string());
    }
    format!("```yaml\n{}\n```", lines.join("\n"))
}

fn write_entry(key: &str, value: &ComposedNode, indent: usize, lines: &mut Vec<String>) {
    let blank = "  ".repeat(indent);
    if lines.len() > SHOWN_LINES {
        return;
    }
    if value.entries().is_empty() {
        lines.push(format!("{blank}{key}: {}", inline(value)));
        return;
    }
    lines.push(format!("{blank}{key}:"));
    for entry in value.entries() {
        write_entry(&entry.key, &entry.value, indent + 1, lines);
    }
}

/// `value` on one line, as YAML writes it.
pub(super) fn inline(value: &ComposedNode) -> String {
    match &value.kind {
        ComposedKind::Scalar(scalar) => scalar_text(scalar),
        ComposedKind::Sequence(items) => {
            let items: Vec<String> = items.iter().map(inline).collect();
            format!("[{}]", items.join(", "))
        }
        ComposedKind::Mapping(mapping) => {
            let entries = mapping.entries.iter();
            let entries: Vec<String> = entries
                .map(|entry| format!("{}: {}", entry.key, inline(&entry.value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        ComposedKind::Other => "...".to_string(),
    }
}

fn scalar_text(scalar: &Scalar) -> String {
    let text = scalar.text.as_str();
    let plain = Scalar::plain(text);
    match scalar.config_value() {
        ConfigScalar::Null => "null".to_string(),
        ConfigScalar::Str(_) if text.contains('\n') => format!("{text:?}"),
        ConfigScalar::Str(_) if !matches!(plain.config_value(), ConfigScalar::Str(_)) => {
            format!("'{text}'")
        }
        _ => text.to_string(),
    }
}

/// An interpolation that is being written: what is before the cursor.
pub(crate) struct UnfinishedInterpolation {
    dots: usize,
    /// The keys before the one that is being written.
    keys: Vec<String>,
    /// The key that is being written, also what is after the cursor.
    range: Range,
    /// The whole path, which can also be the name of a resolver. `None` for a path such as `.a` or
    /// `a[0]`, which no resolver has.
    resolver: Option<ResolverName>,
}

struct ResolverName {
    range: Range,
    has_colon: bool,
}

/// The interpolation that the cursor at `position` of `line` is in, if it is on a key.
pub(crate) fn unfinished_interpolation(
    line: &str,
    position: Position,
) -> Option<UnfinishedInterpolation> {
    let cursor = utf16_col_to_byte_offset(line, position.character as usize);
    let before = &line[..cursor];
    let open = before.rfind("${")?;
    let backslashes = before[..open].len() - before[..open].trim_end_matches('\\').len();
    if backslashes % 2 == 1 {
        return None;
    }
    let written = before[open + 2..].trim_start_matches([' ', '\t']);
    let path = written.trim_start_matches('.');
    let mut parts: Vec<&str> = path.split(['.', '[']).collect();
    let last = parts.pop()?;
    let is_key = |key: &str| key.chars().all(is_key_character);
    let keys: Vec<String> = parts
        .iter()
        .enumerate()
        // `${[a]` and `a[0].b` have nothing before the bracket or after it.
        .filter(|(index, part)| *index > 0 || !part.is_empty())
        .map(|(_, part)| part.strip_suffix(']').unwrap_or(part).to_string())
        .collect();
    if !is_key(last) || keys.iter().any(|key| key.is_empty() || !is_key(key)) {
        return None;
    }
    let after = &line[cursor..];
    let rest = &after[..after.find(|c| !is_key_character(c)).unwrap_or(after.len())];
    let end = position.character + utf16_len(rest);
    let dots = written.len() - path.len();
    let resolver = (dots == 0 && !path.contains('[')).then(|| {
        let is_name = |ch: char| is_key_character(ch) || ch == '.';
        let length = after.find(|ch| !is_name(ch)).unwrap_or(after.len());
        ResolverName {
            range: line_range(
                position.line,
                position.character - utf16_len(path),
                position.character + utf16_len(&after[..length]),
            ),
            has_colon: after[length..].starts_with(':'),
        }
    });
    Some(UnfinishedInterpolation {
        dots,
        keys,
        resolver,
        range: line_range(position.line, position.character - utf16_len(last), end),
    })
}

/// The keys that can continue `unfinished`, from every launch.
pub(crate) fn key_completions(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
    unfinished: &UnfinishedInterpolation,
    launches: Option<&DocumentCompositions>,
) -> Option<Vec<CompletionItem>> {
    let parsed = parsed_yaml(db, doc);
    let tree = parsed.result().ok().and_then(|parsed| parsed.tree.as_ref());
    let value = tree.and_then(|tree| tree.scalar_path_at(unfinished.range.start));
    // The path of the value only matters for a relative interpolation.
    let value = match value {
        Some(value) => value,
        None if unfinished.dots == 0 => Vec::new(),
        None => return None,
    };
    let scopes = Scopes::new(db, doc, launches)?;
    let mut items: Vec<CompletionItem> = Vec::new();
    for (_, composition, value) in scopes.values(&value) {
        let container = composition
            .view()
            .container(&value, unfinished.dots, &unfinished.keys);
        for entry in container.map_or(&[][..], ComposedNode::entries) {
            let is_writable = !entry.key.is_empty() && entry.key.chars().all(is_key_character);
            if !is_writable || items.iter().any(|item| item.label == entry.key) {
                continue;
            }
            let is_mapping = entry.value.mapping().is_some();
            items.push(CompletionItem {
                label: entry.key.clone(),
                kind: Some(match is_mapping {
                    true => CompletionItemKind::MODULE,
                    false => CompletionItemKind::VARIABLE,
                }),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    unfinished.range,
                    entry.key.clone(),
                ))),
                ..Default::default()
            });
        }
    }
    Some(items)
}

/// The resolvers of OmegaConf and Hydra that can continue `unfinished`.
pub(crate) fn resolver_completions(unfinished: &UnfinishedInterpolation) -> Vec<CompletionItem> {
    let Some(resolver) = &unfinished.resolver else {
        return Vec::new();
    };
    let written: String = unfinished
        .keys
        .iter()
        .map(|key| format!("{key}."))
        .collect();
    let colon = if resolver.has_colon { "" } else { ":" };
    BUILT_IN_RESOLVERS
        .iter()
        .filter(|name| name.starts_with(&written))
        .map(|name| CompletionItem {
            label: name.to_string(),
            kind: Some(CompletionItemKind::FUNCTION),
            // After the keys.
            sort_text: Some(format!("~{name}")),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                resolver.range,
                format!("{name}{colon}"),
            ))),
            ..Default::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dots, the keys and the columns of the key at the cursor `|` of `line`.
    fn unfinished(line: &str) -> Option<(usize, Vec<String>, u32, u32)> {
        let cursor = utf16_len(line.split('|').next().unwrap());
        let found = unfinished_interpolation(&line.replace('|', ""), Position::new(0, cursor))?;
        let (start, end) = (found.range.start.character, found.range.end.character);
        Some((found.dots, found.keys, start, end))
    }

    #[test]
    fn an_unfinished_interpolation_gives_the_keys_before_the_cursor() {
        for (line, dots, keys, start, end) in [
            ("a: ${|", 0, &[][..], 5, 5),
            ("a: ${|}", 0, &[], 5, 5),
            ("a: ${d|b.port}", 0, &[], 5, 7),
            ("a: ${db.po|rt}", 0, &["db"], 8, 12),
            ("a: ${ db[0].|", 0, &["db", "0"], 12, 12),
            ("a: ${[db][po|]}", 0, &["db"], 10, 12),
            ("a: ${..x.|", 2, &["x"], 9, 9),
            ("a: 😀${a} ${b|", 0, &[], 12, 13),
            ("a: ${oc.env:X,${b|}}", 0, &[], 16, 17),
        ] {
            let keys = keys.iter().map(|key| key.to_string()).collect();
            assert_eq!(unfinished(line), Some((dots, keys, start, end)), "{line}");
        }
    }

    #[test]
    fn no_key_is_written_outside_an_interpolation() {
        for line in [
            "a: |",
            "a: $|",
            "a: ${b}|",
            r"a: \${|",
            "a: ${oc.env:|",
            "a: ${b |",
            "a: ${b..|",
            "a: ${b.${c}.|",
        ] {
            assert_eq!(unfinished(line), None, "{line}");
        }
    }
}
