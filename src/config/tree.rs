//! The composed config as a tree. Every node records what supplied it: a range in a config
//! file, or an override. The merge follows OmegaConf.

use std::sync::Arc;

use ruff_db::files::File;
use saphyr::ScalarStyle;
use tower_lsp::lsp_types::Range;

use super::interpolation::Interpolation;
use super::schema::TypeHint;
use crate::python::location::ClassRef;
use crate::yaml::{ConfigEntry, ConfigNode, ConfigScalar, NodeKind, Scalar, TARGET_KEY};

/// One config that a composition loaded: an index into the `configs` of its `Composition`.
///
/// A file that the launch loads at two packages has two ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigId(pub(crate) u32);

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
    /// It is written at `range` in a Python file, for a config that `ConfigStore` holds.
    Python { file: File, range: Range },
    /// The override at this index of `Context::overrides` set it. It has no file position.
    Override(usize),
}

impl Source {
    pub fn config(self) -> Option<ConfigId> {
        match self {
            Self::File { config, .. } => Some(config),
            Self::Python { .. } | Self::Override(_) => None,
        }
    }

    pub fn range(self) -> Option<Range> {
        match self {
            Self::File { range, .. } | Self::Python { range, .. } => Some(range),
            Self::Override(_) => None,
        }
    }

    pub(crate) fn is_python(self) -> bool {
        matches!(self, Self::Python { .. })
    }

    pub(crate) fn is_in_file_of(self, other: Self) -> bool {
        match (self, other) {
            (Self::Python { file, .. }, Self::Python { file: other, .. }) => file == other,
            _ => !self.is_python() && !other.is_python() && self.config() == other.config(),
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
    /// The type that a dataclass field declares for the value.
    pub hint: Option<TypeHint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposedKind {
    /// A scalar as it is written. An interpolation stays as text.
    Scalar(Scalar),
    Sequence(Vec<ComposedNode>),
    Mapping(ComposedMapping),
    /// A value hydrust does not read: a tagged YAML value, or an override value that
    /// calls a function such as `int('3')`, or a Python value that is not a literal.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedMapping {
    /// In the order OmegaConf keeps: a key stays where it was first added.
    pub entries: Vec<ComposedEntry>,
    /// Everything that was merged into this mapping, in merge order. For a file, the
    /// range is that of the mapping in the file.
    pub sources: Vec<Source>,
    /// The dataclass that gives the keys and their types.
    pub class: Option<Arc<ClassRef>>,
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
    pub(crate) fn untyped(source: Source, kind: ComposedKind) -> Self {
        Self {
            source,
            kind,
            hint: None,
        }
    }

    pub(crate) fn empty_mapping(source: Source) -> Self {
        Self::untyped(source, ComposedKind::Mapping(ComposedMapping::new(source)))
    }

    /// The config tree `node` of the config `config`.
    pub(crate) fn from_config(node: &ConfigNode, config: ConfigId) -> Self {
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
                let mut mapping = ComposedMapping::new(source);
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
        Self::untyped(source, kind)
    }

    /// This node under the keys of `package`, each a mapping that `source` creates.
    pub(crate) fn at_package(self, package: &[&str], source: Source) -> Self {
        package.iter().rev().fold(self, |value, key| {
            let mut mapping = ComposedMapping::new(source);
            mapping.put(ComposedEntry {
                key: (*key).to_string(),
                key_source: source,
                value,
            });
            Self::untyped(source, ComposedKind::Mapping(mapping))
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

    pub(crate) fn mapping_mut(&mut self) -> Option<&mut ComposedMapping> {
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
    #[cfg(test)]
    pub(crate) fn get_path(&self, path: &[&str]) -> Option<&ComposedNode> {
        path.iter().try_fold(self, |node, key| node.get(key))
    }

    /// Whether this is a mapping or a list.
    pub(crate) fn is_container(&self) -> bool {
        matches!(
            self.kind,
            ComposedKind::Mapping(_) | ComposedKind::Sequence(_)
        )
    }

    /// Call `visit` with this node and each node below it, a parent first. `path` is the path of
    /// this node.
    pub(crate) fn walk<'a>(
        &'a self,
        path: &mut Vec<String>,
        visit: &mut impl FnMut(&[String], &'a ComposedNode),
    ) {
        visit(path, self);
        let mut child = |key: String, node: &'a ComposedNode| {
            path.push(key);
            node.walk(path, visit);
            path.pop();
        };
        match &self.kind {
            ComposedKind::Mapping(mapping) => {
                for entry in &mapping.entries {
                    child(entry.key.clone(), &entry.value);
                }
            }
            ComposedKind::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    child(index.to_string(), item);
                }
            }
            ComposedKind::Scalar(_) | ComposedKind::Other => {}
        }
    }

    /// Whether OmegaConf reads this node as `None`.
    pub(crate) fn is_null(&self) -> bool {
        self.scalar()
            .is_some_and(|scalar| matches!(scalar.config_value(), ConfigScalar::Null))
    }

    /// Whether this is a Python value that hydrust does not read, and that can be a mapping.
    pub(crate) fn is_unread(&self) -> bool {
        matches!(self.kind, ComposedKind::Other)
            && match &self.hint {
                Some(hint) => !hint.is_scalar(),
                None => self.source.is_python(),
            }
    }

    pub(crate) fn is_missing(&self) -> bool {
        self.scalar().is_some_and(Scalar::is_missing)
    }

    pub(crate) fn interpolation(&self) -> Option<Interpolation> {
        Interpolation::parse(&self.scalar()?.text)
    }
}

/// `node` as a YAML file writes it.
pub(crate) fn config_node(node: &ComposedNode) -> ConfigNode {
    let kind = match &node.kind {
        ComposedKind::Scalar(scalar) => NodeKind::Scalar(scalar.clone()),
        ComposedKind::Sequence(items) => {
            NodeKind::Sequence(items.iter().map(config_node).collect())
        }
        ComposedKind::Mapping(mapping) => NodeKind::Mapping(
            mapping
                .entries
                .iter()
                .map(|entry| ConfigEntry {
                    key: ConfigNode {
                        range: entry.key_source.range().unwrap_or_default(),
                        kind: NodeKind::Scalar(Scalar::string(&entry.key)),
                    },
                    value: config_node(&entry.value),
                })
                .collect(),
        ),
        ComposedKind::Other => NodeKind::Other,
    };
    ConfigNode {
        range: node.source.range().unwrap_or_default(),
        kind,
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
    /// A mapping with no key, which `source` creates.
    pub(crate) fn new(source: Source) -> Self {
        Self {
            entries: Vec::new(),
            sources: vec![source],
            class: None,
        }
    }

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
    pub(crate) fn put(&mut self, entry: ComposedEntry) {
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

    pub(crate) fn entry_mut(&mut self, key: &str) -> Option<&mut ComposedEntry> {
        self.entries.iter_mut().find(|entry| entry.key == key)
    }

    pub(crate) fn remove(&mut self, key: &str) -> Option<ComposedEntry> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        Some(self.entries.remove(index))
    }
}

/// The key of Hydra's own config. Its content comes from `pkg://hydra.conf`, plugins and
/// `ConfigStore`, which hydrust does not read, and Hydra takes it out of the job config.
pub(crate) const HYDRA_KEY: &str = "hydra";

pub(crate) fn select_mut<'a, T: AsRef<str>>(
    root: &'a mut ComposedNode,
    path: &[T],
) -> Option<&'a mut ComposedNode> {
    path.iter()
        .map(AsRef::as_ref)
        .try_fold(root, |node, key| match &mut node.kind {
            ComposedKind::Mapping(mapping) => mapping.entry_mut(key).map(|entry| &mut entry.value),
            ComposedKind::Sequence(items) => items.get_mut(key.parse::<usize>().ok()?),
            _ => None,
        })
}

/// The node at `path`, through mapping keys and list indexes.
pub(crate) fn select<'a, T: AsRef<str>>(
    root: &'a ComposedNode,
    path: &[T],
) -> Option<&'a ComposedNode> {
    path.iter()
        .map(AsRef::as_ref)
        .try_fold(root, |node, key| match &node.kind {
            ComposedKind::Mapping(mapping) => mapping.entry(key).map(|entry| &entry.value),
            ComposedKind::Sequence(items) => items.get(key.parse::<usize>().ok()?),
            _ => None,
        })
}
