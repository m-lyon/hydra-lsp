//! The composed config as a tree. Every node records what supplied it: a range in a config
//! file, or an override. The merge follows OmegaConf.

use tower_lsp::lsp_types::Range;

use crate::yaml::{ConfigNode, NodeKind, Scalar};

/// One config that a composition loaded: an index into [`Composition::configs`].
///
/// A file that the launch loads at two packages has two ids.
///
/// [`Composition::configs`]: super::Composition::configs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigId(pub(super) u32);

impl ConfigId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// What supplied a node of the composed config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// It is written at `range` in the file of the config `config`.
    File { config: ConfigId, range: Range },
    /// The override at this index of `Context::overrides` set it. It has no file position.
    Override(usize),
}

impl Source {
    pub fn config(self) -> Option<ConfigId> {
        match self {
            Self::File { config, .. } => Some(config),
            Self::Override(_) => None,
        }
    }

    pub fn range(self) -> Option<Range> {
        match self {
            Self::File { range, .. } => Some(range),
            Self::Override(_) => None,
        }
    }
}

/// A node of the composed config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedNode {
    /// What supplied the value. For a mapping, what created it: see
    /// [`ComposedMapping::sources`] for everything that added keys.
    pub source: Source,
    pub kind: ComposedKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposedKind {
    /// A scalar as it is written. An interpolation stays as text.
    Scalar(Scalar),
    Sequence(Vec<ComposedNode>),
    Mapping(ComposedMapping),
    /// A value hydrust does not read: a tagged YAML value, or an override value that
    /// calls a function such as `int('3')`.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedMapping {
    /// In the order OmegaConf keeps: a key stays where it was first added.
    pub entries: Vec<ComposedEntry>,
    /// Everything that was merged into this mapping, in merge order. For a file, the
    /// range is that of the mapping in the file.
    pub sources: Vec<Source>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedEntry {
    pub key: String,
    /// Where the key is written. When the value is a mapping that several configs
    /// merge into, this is the first of them. Otherwise it is the source of the value.
    pub key_source: Source,
    pub value: ComposedNode,
}

impl ComposedNode {
    pub(super) fn empty_mapping(source: Source) -> Self {
        Self {
            source,
            kind: ComposedKind::Mapping(ComposedMapping {
                entries: Vec::new(),
                sources: vec![source],
            }),
        }
    }

    /// The config tree `node` of the config `config`.
    pub(super) fn from_config(node: &ConfigNode, config: ConfigId) -> Self {
        let source = Source::File {
            config,
            range: node.range,
        };
        let kind = match &node.kind {
            NodeKind::Scalar(scalar) => ComposedKind::Scalar(scalar.clone()),
            NodeKind::Sequence(items) => ComposedKind::Sequence(
                items
                    .iter()
                    .map(|item| Self::from_config(item, config))
                    .collect(),
            ),
            NodeKind::Mapping(entries) => {
                let mut mapping = ComposedMapping {
                    entries: Vec::with_capacity(entries.len()),
                    sources: vec![source],
                };
                for entry in entries {
                    let Some(key) = entry.key_text() else {
                        continue;
                    };
                    let entry = ComposedEntry {
                        key: key.to_string(),
                        key_source: Source::File {
                            config,
                            range: entry.key.range,
                        },
                        value: Self::from_config(&entry.value, config),
                    };
                    // A key that is written twice keeps its last value, as in PyYAML.
                    match mapping.entry_mut(&entry.key) {
                        Some(existing) => *existing = entry,
                        None => mapping.entries.push(entry),
                    }
                }
                ComposedKind::Mapping(mapping)
            }
            NodeKind::Other => ComposedKind::Other,
        };
        Self { source, kind }
    }

    /// This node under the keys of `package`, each a mapping that `source` creates.
    pub(super) fn at_package(self, package: &[&str], source: Source) -> Self {
        package.iter().rev().fold(self, |value, key| Self {
            source,
            kind: ComposedKind::Mapping(ComposedMapping {
                entries: vec![ComposedEntry {
                    key: (*key).to_string(),
                    key_source: source,
                    value,
                }],
                sources: vec![source],
            }),
        })
    }

    pub fn scalar(&self) -> Option<&Scalar> {
        match &self.kind {
            ComposedKind::Scalar(scalar) => Some(scalar),
            _ => None,
        }
    }

    pub fn items(&self) -> Option<&[ComposedNode]> {
        match &self.kind {
            ComposedKind::Sequence(items) => Some(items),
            _ => None,
        }
    }

    pub fn mapping(&self) -> Option<&ComposedMapping> {
        match &self.kind {
            ComposedKind::Mapping(mapping) => Some(mapping),
            _ => None,
        }
    }

    pub(super) fn mapping_mut(&mut self) -> Option<&mut ComposedMapping> {
        match &mut self.kind {
            ComposedKind::Mapping(mapping) => Some(mapping),
            _ => None,
        }
    }

    pub fn entries(&self) -> &[ComposedEntry] {
        self.mapping().map_or(&[], |mapping| &mapping.entries)
    }

    /// The entry of this mapping with the key `key`.
    pub fn entry(&self, key: &str) -> Option<&ComposedEntry> {
        self.mapping()?.entry(key)
    }

    /// The value under `key` in this mapping.
    pub fn get(&self, key: &str) -> Option<&ComposedNode> {
        self.entry(key).map(|entry| &entry.value)
    }

    /// The value at the end of `path`, a chain of mapping keys.
    pub fn get_path(&self, path: &[&str]) -> Option<&ComposedNode> {
        path.iter().try_fold(self, |node, key| node.get(key))
    }

    /// Whether OmegaConf reads this node as `None`.
    pub(super) fn is_null(&self) -> bool {
        self.scalar()
            .is_some_and(|scalar| matches!(scalar.config_value(), crate::yaml::ConfigScalar::Null))
    }

    pub(super) fn is_missing(&self) -> bool {
        self.scalar().is_some_and(Scalar::is_missing)
    }

    /// Merge `other` into this node, as `OmegaConf.merge` does: mappings merge key by
    /// key, and any other value replaces what is there. A `???` replaces nothing.
    pub(super) fn merge(&mut self, other: ComposedNode) {
        match (&mut self.kind, other.kind) {
            (ComposedKind::Mapping(mapping), ComposedKind::Mapping(other)) => {
                mapping.sources.extend(other.sources);
                for entry in other.entries {
                    mapping.merge_entry(entry);
                }
            }
            (_, kind) => {
                *self = ComposedNode {
                    source: other.source,
                    kind,
                }
            }
        }
    }
}

impl ComposedMapping {
    pub fn entry(&self, key: &str) -> Option<&ComposedEntry> {
        self.entries.iter().find(|entry| entry.key == key)
    }

    pub(super) fn entry_mut(&mut self, key: &str) -> Option<&mut ComposedEntry> {
        self.entries.iter_mut().find(|entry| entry.key == key)
    }

    pub(super) fn remove(&mut self, key: &str) -> Option<ComposedEntry> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        Some(self.entries.remove(index))
    }

    pub(super) fn merge_entry(&mut self, entry: ComposedEntry) {
        let Some(existing) = self.entry_mut(&entry.key) else {
            self.entries.push(entry);
            return;
        };
        if entry.value.is_missing() {
            return;
        }
        let both_mappings = existing.value.mapping().is_some() && entry.value.mapping().is_some();
        if !both_mappings {
            existing.key_source = entry.key_source;
        }
        existing.value.merge(entry.value);
    }
}
