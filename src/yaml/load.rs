//! Loading YAML documents with the span of every collection, which saphyr does not
//! record by itself.

use hashlink::LinkedHashMap;
use saphyr::{MarkedYamlOwned, YamlDataOwned, YamlLoader};
use saphyr_parser::{Event, Marker, Parser, ScanError, Span, SpannedEventReceiver};
use std::collections::HashMap;

use super::interpolation::is_interpolation;
use super::scalar::{ConfigScalar, Scalar};

/// The deepest nesting of collections that is read. Deeper ones could overflow the stack.
pub(crate) const MAX_DEPTH: usize = 128;

/// The number of nodes that the aliases of a file can copy. Nested aliases multiply it.
const MAX_COPIED_NODES: usize = 200_000;

/// Load the documents in `content`, as `MarkedYamlOwned::load_from_str` does, along with
/// each untagged scalar as it is written, by the codepoint index it starts at.
///
/// Unlike `load_from_str`, each collection node gets a span: `MarkedYamlOwned` drops the
/// positions saphyr's events give collections.
pub(super) fn load_documents(
    content: &str,
) -> Result<(Vec<MarkedYamlOwned>, HashMap<usize, Scalar>), ScanError> {
    let mut loader = SpannedLoader::default();
    loader.loader.early_parse(false);
    let mut limits = Limits::default();
    // `Parser::load` recurses into each collection, so a deep file would overflow the stack.
    for event in Parser::new_from_iter(content.chars()) {
        let (event, span) = event?;
        limits.check(&event, span.start)?;
        loader.on_event(event, span);
    }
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

/// The nodes at and below a node, with the copies that aliases make.
#[derive(Clone, Copy)]
struct Extent {
    nodes: usize,
    depth: usize,
}

/// The size of the tree that the events so far give.
#[derive(Default)]
struct Limits {
    /// The collections that have started and not ended: their anchor, and their extent so far.
    open: Vec<(usize, Extent)>,
    /// The extent of each anchored node of the document.
    anchors: HashMap<usize, Extent>,
    copied: usize,
}

impl Limits {
    const LEAF: Extent = Extent { nodes: 1, depth: 0 };

    /// Add `event`. An error when the tree becomes too deep, or its aliases copy too much.
    fn check(&mut self, event: &Event, at: Marker) -> Result<(), ScanError> {
        match event {
            Event::DocumentStart(_) => self.anchors.clear(),
            Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                // An alias in the collection that it names gives an empty node.
                self.anchors.insert(*anchor, Self::LEAF);
                self.open.push((*anchor, Extent { nodes: 1, depth: 1 }));
                self.check_depth(0, at)?;
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some((anchor, extent)) = self.open.pop() {
                    self.add(anchor, extent);
                }
            }
            Event::Scalar(_, _, anchor, _) => self.add(*anchor, Self::LEAF),
            Event::Alias(anchor) => {
                // The parser also knows the anchors of the documents before this one.
                let extent = *self.anchors.get(anchor).ok_or_else(|| {
                    ScanError::new_str(at, "while parsing node, found unknown anchor")
                })?;
                self.copied = self.copied.saturating_add(extent.nodes);
                if self.copied > MAX_COPIED_NODES {
                    let message = format!("the aliases copy more than {MAX_COPIED_NODES} nodes");
                    return Err(ScanError::new(at, message));
                }
                self.check_depth(extent.depth, at)?;
                self.add(0, extent);
            }
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => {}
        }
        Ok(())
    }

    /// Add a complete node to the collection that holds it. An `anchor` of 0 is none.
    fn add(&mut self, anchor: usize, extent: Extent) {
        if anchor > 0 {
            self.anchors.insert(anchor, extent);
        }
        if let Some((_, parent)) = self.open.last_mut() {
            parent.nodes = parent.nodes.saturating_add(extent.nodes);
            parent.depth = parent.depth.max(extent.depth + 1);
        }
    }

    fn check_depth(&self, below: usize, at: Marker) -> Result<(), ScanError> {
        if self.open.len() + below > MAX_DEPTH {
            let message = format!("collections are nested more than {MAX_DEPTH} levels deep");
            return Err(ScanError::new(at, message));
        }
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn error(content: &str) -> Option<String> {
        load_documents(content)
            .err()
            .map(|err| err.info().to_string())
    }

    /// `levels` lists, each with ten aliases of the one before it.
    fn nested_aliases(levels: usize) -> String {
        let lists = (1..levels).map(|level| {
            let aliases = vec![format!("*a{}", level - 1); 10].join(", ");
            format!("a{level}: &a{level} [{aliases}]\n")
        });
        std::iter::once("a0: &a0 [x]\n".to_string())
            .chain(lists)
            .collect()
    }

    #[test]
    fn nested_aliases_that_copy_too_many_nodes_are_an_error() {
        assert_eq!(error(&nested_aliases(5)), None);
        let expected = "the aliases copy more than 200000 nodes";
        assert_eq!(error(&nested_aliases(10)).as_deref(), Some(expected));
    }

    #[test]
    fn deep_nesting_is_an_error() {
        let expected = Some("collections are nested more than 128 levels deep");
        let block = |levels: usize| format!("{}x\n", "- ".repeat(levels));
        assert_eq!(error(&block(128)), None);
        assert_eq!(error(&block(129)).as_deref(), expected);
        assert_eq!(error(&block(50_000)).as_deref(), expected);

        let chain: String = (1..200)
            .map(|level| format!("a{level}: &a{level} [*a{}]\n", level - 1))
            .collect();
        assert_eq!(error(&format!("a0: &a0 []\n{chain}")).as_deref(), expected);
    }

    #[test]
    fn an_alias_to_an_anchor_of_the_document_before_is_an_error() {
        let expected = Some("while parsing node, found unknown anchor");
        assert_eq!(error("a: &a 1\n---\nb: *a\n").as_deref(), expected);
    }

    #[test]
    fn an_alias_in_its_own_anchor_is_read() {
        assert_eq!(error("a: &a [*a]\n"), None);
    }
}
