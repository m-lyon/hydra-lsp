//! A YAML file as a tree: every mapping key, list item and scalar, with its source range.

use saphyr::{MarkedYamlOwned, ScalarStyle, YamlDataOwned};
use std::collections::HashMap;
use tower_lsp::lsp_types::{Position, Range};

use super::load::scalar_of;
use super::position::node_lsp_range;
use super::scalar::Scalar;

/// A node of the config tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigNode {
    /// Where the node is written, quotes and brackets included. A node that comes from an
    /// alias has the range of the nearest node that is written where it is used.
    pub range: Range,
    pub kind: NodeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    Scalar(Scalar),
    Sequence(Vec<ConfigNode>),
    Mapping(Vec<ConfigEntry>),
    /// A tagged value, or one saphyr could not read.
    Other,
}

/// One `key: value` entry of a mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    pub key: ConfigNode,
    pub value: ConfigNode,
}

impl ConfigEntry {
    /// The key as it is written, if it is an untagged scalar.
    pub fn key_text(&self) -> Option<&str> {
        self.key.scalar().map(|scalar| scalar.text.as_str())
    }

    /// Whether this is a YAML merge key, `<<: *anchor`. A quoted `"<<"` is an ordinary key.
    pub(crate) fn is_merge_key(&self) -> bool {
        self.key
            .scalar()
            .is_some_and(|key| key.style == ScalarStyle::Plain && key.text == "<<")
    }
}

impl ConfigNode {
    /// `enclosing` is the range given to a node saphyr gives no position.
    pub(super) fn of(
        node: &MarkedYamlOwned,
        lines: &[&str],
        scalars: &HashMap<usize, Scalar>,
        enclosing: Range,
    ) -> Self {
        let range = if node.span.start.line() == 0 {
            enclosing
        } else {
            node_lsp_range(node, lines, enclosing.start.line)
        };
        let kind = match &node.data {
            YamlDataOwned::Value(_) => {
                scalar_of(node, scalars).map_or(NodeKind::Other, NodeKind::Scalar)
            }
            YamlDataOwned::Sequence(items) => NodeKind::Sequence(
                items
                    .iter()
                    .map(|item| Self::of(item, lines, scalars, range))
                    .collect(),
            ),
            YamlDataOwned::Mapping(map) => NodeKind::Mapping(
                map.iter()
                    .map(|(key, value)| {
                        let key = Self::of(key, lines, scalars, range);
                        let value = Self::of(value, lines, scalars, key.range);
                        ConfigEntry { key, value }
                    })
                    .collect(),
            ),
            _ => NodeKind::Other,
        };
        Self { range, kind }
    }

    pub fn scalar(&self) -> Option<&Scalar> {
        match &self.kind {
            NodeKind::Scalar(scalar) => Some(scalar),
            _ => None,
        }
    }

    pub fn items(&self) -> Option<&[ConfigNode]> {
        match &self.kind {
            NodeKind::Sequence(items) => Some(items),
            _ => None,
        }
    }

    pub fn entries(&self) -> Option<&[ConfigEntry]> {
        match &self.kind {
            NodeKind::Mapping(entries) => Some(entries),
            _ => None,
        }
    }

    /// The entries of this mapping, without those of an alias: they are written at the anchor.
    pub(crate) fn entries_written_here(&self) -> impl Iterator<Item = &ConfigEntry> {
        self.entries()
            .unwrap_or_default()
            .iter()
            .filter(|entry| self.encloses(&entry.key))
    }

    /// The items of this sequence, without those of an alias: they are written at the anchor.
    pub(crate) fn items_written_here(&self) -> impl Iterator<Item = &ConfigNode> {
        self.items()
            .unwrap_or_default()
            .iter()
            .filter(|item| self.encloses(item))
    }

    pub(super) fn encloses(&self, node: &ConfigNode) -> bool {
        self.range.start <= node.range.start && node.range.end <= self.range.end
    }

    /// The mapping that is written at `range`.
    pub(crate) fn mapping_at(&self, range: Range) -> Option<&ConfigNode> {
        if self.range == range && self.entries().is_some() {
            return Some(self);
        }
        let values = self.entries_written_here().map(|entry| &entry.value);
        let mut children = values.chain(self.items_written_here());
        children.find_map(|child| child.mapping_at(range))
    }

    /// The keys from this node to the mapping that is written at `range`. `None` for a mapping in
    /// a list.
    pub(crate) fn mapping_path(&self, range: Range) -> Option<Vec<String>> {
        if self.range == range && self.entries().is_some() {
            return Some(Vec::new());
        }
        self.entries_written_here().find_map(|entry| {
            let mut path = entry.value.mapping_path(range)?;
            path.insert(0, entry.key_text()?.to_string());
            Some(path)
        })
    }

    /// The keys and list indexes from this node to the scalar at `position`.
    pub(crate) fn scalar_path_at(&self, position: Position) -> Option<Vec<String>> {
        if self.range.start > position || position > self.range.end {
            return None;
        }
        if self.scalar().is_some() {
            return Some(Vec::new());
        }
        let entries = self.entries_written_here();
        let entries =
            entries.filter_map(|entry| Some((entry.key_text()?.to_string(), &entry.value)));
        let items = self.items().unwrap_or_default().iter().enumerate();
        let mut children = entries.chain(items.map(|(index, item)| (index.to_string(), item)));
        children.find_map(|(key, child)| {
            let mut path = child.scalar_path_at(position)?;
            path.insert(0, key);
            Some(path)
        })
    }

    /// The entry of this mapping whose key is written as `key`.
    pub fn entry(&self, key: &str) -> Option<&ConfigEntry> {
        self.entries()?
            .iter()
            .find(|entry| entry.key_text() == Some(key))
    }

    /// The value under `key` in this mapping.
    pub fn get(&self, key: &str) -> Option<&ConfigNode> {
        self.entry(key).map(|entry| &entry.value)
    }

    /// The value at the end of `path`, a chain of mapping keys.
    pub fn get_path(&self, path: &[&str]) -> Option<&ConfigNode> {
        path.iter().try_fold(self, |node, key| node.get(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse;
    use crate::yaml::scalar::ConfigScalar;
    use crate::yaml::test_support::range;

    fn tree(content: &str) -> ConfigNode {
        parse(content).unwrap().tree.expect("a tree")
    }

    #[test]
    fn keys_and_scalars_carry_their_ranges() {
        let root = tree("db:\n  host: localhost\n  port: 3306\nname: 'app'\n");

        let db = root.entry("db").unwrap();
        assert_eq!(db.key.range, range(0, 0, 2));
        let host = db.value.entry("host").unwrap();
        assert_eq!(host.key.range, range(1, 2, 6));
        assert_eq!(host.value.range, range(1, 8, 17));
        assert_eq!(host.value.scalar().unwrap().text, "localhost");
        assert_eq!(db.value.range.start, Position::new(1, 2));
        assert_eq!(db.value.range.end, Position::new(2, 12));

        let name = root.get("name").unwrap();
        assert_eq!(name.range, range(3, 6, 11));
        assert_eq!(
            name.scalar(),
            Some(&Scalar {
                text: "app".to_string(),
                style: ScalarStyle::SingleQuoted,
            })
        );
    }

    #[test]
    fn list_items_carry_their_ranges() {
        let root = tree("items:\n  - one\n  - {k: v}\nflow: [a, bc]\n");

        let items = root.get("items").unwrap().items().unwrap();
        assert_eq!(items[0].range, range(1, 4, 7));
        assert_eq!(items[1].range, range(2, 4, 10));
        assert_eq!(items[1].entry("k").unwrap().value.range, range(2, 8, 9));

        let flow = root.get("flow").unwrap();
        assert_eq!(flow.range, range(3, 6, 13));
        assert_eq!(flow.items().unwrap()[1].range, range(3, 10, 12));
    }

    #[test]
    fn values_outside_target_mappings_are_kept() {
        let root = tree("a:\n  b:\n    c: 1\nmodel:\n  _target_: pkg.Model\n");

        let c = root.get_path(&["a", "b", "c"]).unwrap();
        assert_eq!(c.scalar().unwrap().text, "1");
        assert_eq!(c.range, range(2, 7, 8));
        assert!(root.get_path(&["model", "_target_"]).is_some());
        assert!(root.get_path(&["a", "missing"]).is_none());
    }

    #[test]
    fn non_string_keys_and_tagged_values_are_kept() {
        let root = tree("1: one\ntagged: !custom value\nempty:\n");

        let entries = root.entries().unwrap();
        assert_eq!(entries[0].key_text(), Some("1"));
        assert_eq!(entries[1].value.kind, NodeKind::Other);
        assert_eq!(
            entries[2].value.scalar().unwrap().config_value(),
            ConfigScalar::Null
        );
    }

    #[test]
    fn utf16_columns() {
        let root = tree("k😀: [é, b]\n");

        let entry = &root.entries().unwrap()[0];
        assert_eq!(entry.key.range, range(0, 0, 3));
        assert_eq!(entry.value.items().unwrap()[1].range, range(0, 9, 10));
    }

    #[test]
    fn an_alias_takes_the_range_of_where_it_is_used() {
        let root = tree("base: &base\n  k: v\nother: *base\n");

        let other = root.get("other").unwrap();
        assert_eq!(other.range.start.line, 2);
        assert_eq!(other.get("k").unwrap().scalar().unwrap().text, "v");
    }

    #[test]
    fn an_empty_document_has_no_tree() {
        assert!(parse("").unwrap().tree.is_none());
        assert!(parse("# only a comment\n").unwrap().tree.is_none());
    }
}
