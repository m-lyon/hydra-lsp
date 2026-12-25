//! The composed config as a tree. Every node records what supplied it: a range in a config
//! file, or an override. The merge follows OmegaConf.

use saphyr::ScalarStyle;
use tower_lsp::lsp_types::Range;

use crate::yaml::{ConfigEntry, ConfigNode, ConfigScalar, NodeKind, Scalar, TARGET_KEY};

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
                // As in PyYAML, merged entries come first, so a key written here replaces them.
                let (merges, own): (Vec<_>, Vec<_>) = entries.iter().partition(|e| is_merge_key(e));
                for merge in merges {
                    mapping.add_merged(&merge.value, config);
                }
                for entry in own {
                    let Some(key) = entry.key_text() else {
                        continue;
                    };
                    mapping.put(ComposedEntry {
                        key: key.to_string(),
                        key_source: Source::File {
                            config,
                            range: entry.key.range,
                        },
                        value: Self::from_config(&entry.value, config),
                    });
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
            .is_some_and(|scalar| matches!(scalar.config_value(), ConfigScalar::Null))
    }

    pub(super) fn is_missing(&self) -> bool {
        self.scalar().is_some_and(Scalar::is_missing)
    }

    /// Whether the whole value is `${...}`, which can name a mapping.
    pub(super) fn is_interpolation(&self) -> bool {
        self.scalar()
            .is_some_and(|scalar| scalar.text.starts_with("${") && scalar.text.ends_with('}'))
    }

    /// Merge `other` into this node, as `OmegaConf.merge` does: mappings merge key by
    /// key, and any other value replaces what is there. A `???` replaces nothing.
    ///
    /// Return `false` if the result is only partly known: OmegaConf merges a mapping into
    /// the target of an interpolation, and hydrust does not resolve interpolations.
    pub(super) fn merge(&mut self, other: ComposedNode) -> bool {
        match (&mut self.kind, other.kind) {
            (ComposedKind::Mapping(mapping), ComposedKind::Mapping(other)) => {
                mapping.sources.extend(other.sources);
                let mut known = true;
                for entry in other.entries {
                    known &= mapping.merge_entry(entry);
                }
                known
            }
            (_, kind) => {
                let known = !(self.is_interpolation() && matches!(kind, ComposedKind::Mapping(_)));
                *self = ComposedNode {
                    source: other.source,
                    kind,
                };
                known
            }
        }
    }
}

/// Whether `entry` is a YAML merge key, `<<: *anchor`. A quoted `"<<"` is an ordinary key.
fn is_merge_key(entry: &ConfigEntry) -> bool {
    entry
        .key
        .scalar()
        .is_some_and(|key| key.style == ScalarStyle::Plain && key.text == "<<")
}

impl ComposedMapping {
    /// Add the entries of `value`, the mapping or list of mappings under a merge key.
    fn add_merged(&mut self, value: &ConfigNode, config: ConfigId) {
        let mappings = match &value.kind {
            NodeKind::Sequence(items) => items.as_slice(),
            _ => std::slice::from_ref(value),
        };
        // The first mapping of a list wins, so it is added last.
        for mapping in mappings.iter().rev() {
            if let ComposedKind::Mapping(merged) = ComposedNode::from_config(mapping, config).kind {
                for entry in merged.entries {
                    self.put(entry);
                }
            }
        }
    }

    /// Add `entry`. A key that is there keeps its place and gets the new value, as in PyYAML.
    fn put(&mut self, entry: ComposedEntry) {
        match self.entry_mut(&entry.key) {
            Some(existing) => *existing = entry,
            None => self.entries.push(entry),
        }
    }

    pub fn entry(&self, key: &str) -> Option<&ComposedEntry> {
        self.entries.iter().find(|entry| entry.key == key)
    }

    /// The `_target_` entry and its value, if the value is a string.
    pub fn target(&self) -> Option<(&ComposedEntry, &Scalar)> {
        let entry = self.entry(TARGET_KEY)?;
        let scalar = entry.value.scalar()?;
        matches!(scalar.config_value(), ConfigScalar::Str(_)).then_some((entry, scalar))
    }

    pub(super) fn entry_mut(&mut self, key: &str) -> Option<&mut ComposedEntry> {
        self.entries.iter_mut().find(|entry| entry.key == key)
    }

    pub(super) fn remove(&mut self, key: &str) -> Option<ComposedEntry> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        Some(self.entries.remove(index))
    }

    pub(super) fn merge_entry(&mut self, entry: ComposedEntry) -> bool {
        let Some(existing) = self.entry_mut(&entry.key) else {
            self.entries.push(entry);
            return true;
        };
        if entry.value.is_missing() {
            return true;
        }
        let both_mappings = existing.value.mapping().is_some() && entry.value.mapping().is_some();
        if !both_mappings {
            existing.key_source = entry.key_source;
        }
        existing.value.merge(entry.value)
    }
}
