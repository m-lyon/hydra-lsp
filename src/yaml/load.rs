//! Loading YAML documents with the span of every collection, which saphyr does not
//! record by itself.

use hashlink::LinkedHashMap;
use saphyr::{MarkedYamlOwned, YamlDataOwned, YamlLoader};
use saphyr_parser::{Event, Marker, Parser, Span, SpannedEventReceiver};
use std::collections::HashMap;

use super::interpolation::is_interpolation;
use super::scalar::{ConfigScalar, Scalar};

/// Load the documents in `content`, as `MarkedYamlOwned::load_from_str` does, along with
/// each untagged scalar as it is written, by the codepoint index it starts at.
///
/// Unlike `load_from_str`, each collection node gets a span: `MarkedYamlOwned` drops the
/// positions saphyr's events give collections.
pub(super) fn load_documents(
    content: &str,
) -> Result<(Vec<MarkedYamlOwned>, HashMap<usize, Scalar>), saphyr::ScanError> {
    let mut loader = SpannedLoader::default();
    loader.loader.early_parse(false);
    Parser::new_from_iter(content.chars()).load(&mut loader, true)?;
    let mut docs: Vec<MarkedYamlOwned> = loader.loader.into_documents();
    // A duplicate key drops the earlier value, and its collections with it, which would pair
    // every later collection with the wrong span.
    let loaded: usize = docs.iter().map(count_collections).sum();
    let spans: &[CollectionSpan] = if loaded == loader.collections.len() {
        &loader.collections
    } else {
        &[]
    };
    let mut collections = spans.iter();
    let mut scalars = HashMap::new();
    for doc in &mut docs {
        resolve_nodes(doc, &mut scalars, &mut collections);
    }
    Ok((docs, scalars))
}

/// Where a collection starts, and where it ends if it is a flow collection. A block
/// collection's end event is wherever the next token is, so its end is taken from its last
/// entry instead.
struct CollectionSpan {
    start: Marker,
    flow_end: Option<Marker>,
}

/// A `YamlLoader` that also records each collection's span from its events, in the order the
/// collections start.
#[derive(Default)]
struct SpannedLoader<'input> {
    loader: YamlLoader<'input, MarkedYamlOwned>,
    collections: Vec<CollectionSpan>,
    /// The collections that have started and not ended: their index, and whether they are flow
    /// collections.
    open: Vec<(usize, bool)>,
}

impl<'input> SpannedEventReceiver<'input> for SpannedLoader<'input> {
    fn on_event(&mut self, event: Event<'input>, span: Span) {
        match event {
            Event::SequenceStart(..) | Event::MappingStart(..) => {
                // A block collection's start event is empty, at its first `-` or key; a flow
                // collection's covers its opening bracket.
                let flow = span.end.index() > span.start.index();
                self.open.push((self.collections.len(), flow));
                self.collections.push(CollectionSpan {
                    start: span.start,
                    flow_end: None,
                });
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some((index, true)) = self.open.pop() {
                    self.collections[index].flow_end = Some(span.end);
                }
            }
            _ => {}
        }
        self.loader.on_event(event, span);
    }
}

/// Resolve each scalar below `node` into its YAML 1.2 value, recording its text and style in
/// `scalars` first, and give each collection its span from `collections`.
///
/// saphyr's own `parse_representation_recursive` drops a tagged node, so this walks the
/// tree itself. The walk visits collections in the order they start in the source, as their
/// events did.
fn resolve_nodes<'a>(
    node: &mut MarkedYamlOwned,
    scalars: &mut HashMap<usize, Scalar>,
    collections: &mut std::slice::Iter<'a, CollectionSpan>,
) {
    let collection = matches!(
        node.data,
        YamlDataOwned::Sequence(_) | YamlDataOwned::Mapping(_) | YamlDataOwned::Tagged(..)
    );
    if collection && node.span.start.line() != 0 {
        // An alias's copy of its anchor's collection, which only the alias itself positions.
        // Its collections had no events of their own.
        resolve_children(node, scalars, &mut [].iter());
        return;
    }
    let span = match node.data {
        YamlDataOwned::Sequence(_) | YamlDataOwned::Mapping(_) => collections.next(),
        _ => None,
    };
    resolve_children(node, scalars, collections);
    if let Some(span) = span {
        let end = span.flow_end.unwrap_or_else(|| {
            last_child_end(&node.data).map_or(span.start, |end| max_marker(span.start, end))
        });
        node.span = Span::new(span.start, end);
    } else if let YamlDataOwned::Tagged(_, inner) = &node.data {
        node.span = inner.span;
    }
}

fn resolve_children<'a>(
    node: &mut MarkedYamlOwned,
    scalars: &mut HashMap<usize, Scalar>,
    collections: &mut std::slice::Iter<'a, CollectionSpan>,
) {
    match &mut node.data {
        YamlDataOwned::Representation(text, style, tag) => {
            if tag.is_none() {
                scalars
                    .entry(node.span.start.index())
                    .or_insert_with(|| Scalar {
                        text: text.clone(),
                        style: *style,
                    });
            }
            node.data.parse_representation();
        }
        YamlDataOwned::Sequence(items) => {
            for item in items {
                resolve_nodes(item, scalars, collections);
            }
        }
        YamlDataOwned::Mapping(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(mut key, mut value)| {
                    resolve_nodes(&mut key, scalars, collections);
                    resolve_nodes(&mut value, scalars, collections);
                    (key, value)
                })
                .collect();
        }
        YamlDataOwned::Tagged(_, inner) => resolve_nodes(inner, scalars, collections),
        YamlDataOwned::Value(_) | YamlDataOwned::Alias(_) | YamlDataOwned::BadValue => {}
    }
}

/// The collections at or below `node` that had events of their own: not an alias's copy.
fn count_collections(node: &MarkedYamlOwned) -> usize {
    if node.span.start.line() != 0 {
        return 0;
    }
    match &node.data {
        YamlDataOwned::Sequence(items) => 1 + items.iter().map(count_collections).sum::<usize>(),
        YamlDataOwned::Mapping(map) => {
            1 + map
                .iter()
                .map(|(key, value)| count_collections(key) + count_collections(value))
                .sum::<usize>()
        }
        YamlDataOwned::Tagged(_, inner) => count_collections(inner),
        _ => 0,
    }
}

/// Where the last entry of a block collection ends.
fn last_child_end(data: &YamlDataOwned<MarkedYamlOwned>) -> Option<Marker> {
    match data {
        YamlDataOwned::Sequence(items) => items.last().map(|item| item.span.end),
        // An empty value, as in `key:`, can end before its key does.
        YamlDataOwned::Mapping(map) => map
            .back()
            .map(|(key, value)| max_marker(key.span.end, value.span.end)),
        _ => None,
    }
}

fn max_marker(a: Marker, b: Marker) -> Marker {
    if b.index() > a.index() { b } else { a }
}

/// The entry of `map` whose key is the string `key`.
pub(super) fn find_entry<'a>(
    map: &'a LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
    key: &str,
) -> Option<(&'a MarkedYamlOwned, &'a MarkedYamlOwned)> {
    map.iter().find(|(k, _)| k.data.as_str() == Some(key))
}

/// The scalar `node` as it is written, or `None` for a collection or a tagged scalar.
pub(super) fn scalar_of(
    node: &MarkedYamlOwned,
    scalars: &HashMap<usize, Scalar>,
) -> Option<Scalar> {
    // A collection has no position of its own, so its index would name another node.
    let YamlDataOwned::Value(_) = node.data else {
        return None;
    };
    scalars.get(&node.span.start.index()).cloned()
}

/// The bool OmegaConf loads for `node`, which follows YAML 1.1: plain `yes` and `off` are bools.
pub(super) fn bool_of(node: &MarkedYamlOwned, scalars: &HashMap<usize, Scalar>) -> Option<bool> {
    match scalar_of(node, scalars)?.config_value() {
        ConfigScalar::Bool(value) => Some(value),
        _ => None,
    }
}

pub(super) fn is_interpolated(node: &MarkedYamlOwned) -> bool {
    node.data.as_str().is_some_and(is_interpolation)
}
