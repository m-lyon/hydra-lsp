//! The merge of configs and overrides into one config. It follows OmegaConf.

use super::composition::{Cause, ComposeErrorKind, ComposedConfig};
use super::interpolation::Interpolation;
use super::order::is_hydra_key;
use super::tree::{ComposedEntry, ComposedKind, ComposedNode, Source};
use super::unknown::{Unknown, UnknownKind};
use super::value::{as_override_value, equal_in_python, parse_value, split_top_level};
use crate::context::{Override, OverrideKind};
use crate::yaml::ConfigScalar;

/// The key of Hydra's own config. Its content comes from `pkg://hydra.conf`, plugins and
/// `ConfigStore`, which hydrust does not read, and Hydra takes it out of the job config.
pub(super) const HYDRA_KEY: &str = "hydra";

/// A lookup that follows more interpolations than this is read as a cycle.
const MAX_INTERPOLATIONS: usize = 50;

/// What is at a path, after each interpolation on the way is followed.
#[derive(Debug, PartialEq, Eq)]
enum Lookup {
    /// The path of the value itself.
    Found(Vec<String>),
    Absent,
    Unresolved,
    /// The path goes into a part of the config that is not known.
    Hidden,
}

/// A config while Hydra builds it.
pub(super) struct Merged<'a> {
    pub(super) root: ComposedNode,
    pub(super) unknown: Vec<Unknown>,
    configs: &'a [ComposedConfig],
}

impl<'a> Merged<'a> {
    pub(super) fn new(
        root: ComposedNode,
        unknown: Vec<Unknown>,
        configs: &'a [ComposedConfig],
    ) -> Self {
        Self {
            root,
            unknown,
            configs,
        }
    }

    /// Merge `config` into the root, as `OmegaConf.merge` does: mappings merge key by key,
    /// and any other value replaces what is there. A `???` replaces nothing.
    pub(super) fn merge(&mut self, config: ComposedNode) {
        self.merge_at(&mut Vec::new(), config);
    }

    fn merge_at(&mut self, path: &mut Vec<String>, value: ComposedNode) {
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        match (&mut node.kind, value.kind) {
            (ComposedKind::Mapping(mapping), ComposedKind::Mapping(other)) => {
                mapping.sources.extend(other.sources);
                for entry in other.entries {
                    self.merge_entry(path, entry);
                }
            }
            (_, kind) => {
                let is_mapping = matches!(kind, ComposedKind::Mapping(_));
                *node = ComposedNode {
                    source: value.source,
                    kind,
                };
                // A mapping can be here because it merges onto a value that is not known.
                if !is_mapping {
                    self.forget_unknown(path);
                }
            }
        }
    }

    /// Merge `entry` into the mapping at `path`.
    fn merge_entry(&mut self, path: &mut Vec<String>, entry: ComposedEntry) {
        let Some(mapping) = select_mut(&mut self.root, path).and_then(ComposedNode::mapping_mut)
        else {
            return;
        };
        let Some(existing) = mapping.entry(&entry.key) else {
            mapping.entries.push(entry);
            return;
        };
        let is_missing = entry.value.is_missing();
        let interpolation = existing.value.interpolation();
        path.push(entry.key.clone());
        if (entry.value.mapping().is_some() || is_missing)
            && let Some(interpolation) = interpolation
        {
            self.replace_with_target(path, &interpolation, &entry);
        }
        if !is_missing {
            if let Some(existing) = self.entry_mut(path)
                && (existing.value.mapping().is_none() || entry.value.mapping().is_none())
            {
                existing.key_source = entry.key_source;
            }
            self.merge_at(path, entry.value);
        }
        path.pop();
    }

    /// Before `merged` merges onto the interpolation at `path`, put a copy of what it names
    /// there. The keys that this merge already changed are in the copy, as in OmegaConf.
    fn replace_with_target(
        &mut self,
        path: &[String],
        interpolation: &Interpolation,
        merged: &ComposedEntry,
    ) {
        let target = match self.follow(path, interpolation, &mut { MAX_INTERPOLATIONS }) {
            Lookup::Absent => return,
            // OmegaConf rejects an interpolation to a parent of its own node.
            Lookup::Found(target)
                if (target == path || !path.starts_with(&target)) && !self.has_unknown(&target) =>
            {
                select(&self.root, &target).cloned()
            }
            _ => None,
        };
        let merges_mapping = merged.value.mapping().is_some();
        let is_copied = match target.as_ref().map(|target| &target.kind) {
            Some(ComposedKind::Scalar(_)) => return,
            Some(ComposedKind::Mapping(_)) => true,
            Some(ComposedKind::Sequence(_)) => !merges_mapping,
            Some(ComposedKind::Other) | None => false,
        };
        let cause = self.cause(merged.key_source);
        let Some(existing) = self.entry_mut(path) else {
            return;
        };
        if is_copied && let Some(target) = target {
            existing.value = target;
        } else if merges_mapping {
            let written = existing.value.scalar().map(|scalar| scalar.text.clone());
            self.unknown.push(Unknown {
                cause,
                kind: UnknownKind::MergeOntoInterpolation {
                    path: path.to_vec(),
                    interpolation: written.unwrap_or_default(),
                },
            });
        }
    }

    fn cause(&self, source: Source) -> Cause {
        match source {
            Source::File { config, range } => Cause::Entry {
                path: self.configs[config.index()].path.clone(),
                range,
            },
            Source::Override(index) => Cause::Override(index),
        }
    }

    fn entry_mut(&mut self, path: &[String]) -> Option<&mut ComposedEntry> {
        let (key, parent) = path.split_last()?;
        select_mut(&mut self.root, parent)?
            .mapping_mut()?
            .entry_mut(key)
    }

    /// Remove what is not known at `path` and below, after the value there is replaced or
    /// deleted.
    fn forget_unknown(&mut self, path: &[String]) {
        self.unknown.retain(|unknown| {
            !unknown
                .path()
                .is_some_and(|unknown| unknown.starts_with(path))
        });
    }

    /// Whether the value at `path` has a part that is not known.
    fn has_unknown(&self, path: &[String]) -> bool {
        self.unknown
            .iter()
            .filter_map(Unknown::path)
            .any(|unknown| unknown.starts_with(path))
    }

    /// Whether `path` is in a part that is not known.
    pub(super) fn is_hidden<T: AsRef<str>>(&self, path: &[T]) -> bool {
        self.unknown
            .iter()
            .filter_map(Unknown::path)
            .any(|unknown| {
                unknown.len() <= path.len()
                    && unknown.iter().zip(path).all(|(a, b)| a == b.as_ref())
            })
    }

    /// What `interpolation`, the value at `path`, names.
    fn follow(&self, path: &[String], interpolation: &Interpolation, left: &mut usize) -> Lookup {
        let Some(rest) = left.checked_sub(1) else {
            return Lookup::Unresolved;
        };
        *left = rest;
        match interpolation {
            Interpolation::Text => Lookup::Found(path.to_vec()),
            Interpolation::Unsupported => Lookup::Unresolved,
            Interpolation::Path { dots: 0, keys } => self.lookup(&[], keys, left),
            Interpolation::Path { dots, keys } => match path.len().checked_sub(*dots) {
                Some(end) => self.lookup(&path[..end], keys, left),
                None => Lookup::Absent,
            },
        }
    }

    /// Find `keys` from the container at `base`.
    fn lookup<T: AsRef<str>>(&self, base: &[String], keys: &[T], left: &mut usize) -> Lookup {
        let mut path = base.to_vec();
        for key in keys {
            let key = key.as_ref();
            if path.is_empty() && key == HYDRA_KEY {
                return Lookup::Unresolved;
            }
            let Some(node) = select(&self.root, &path) else {
                return Lookup::Absent;
            };
            let child = match &node.kind {
                ComposedKind::Mapping(mapping) => mapping.entry(key).map(|entry| &entry.value),
                ComposedKind::Sequence(items) => match key.parse::<usize>() {
                    Ok(index) => items.get(index),
                    Err(_) => return Lookup::Unresolved,
                },
                ComposedKind::Scalar(_) => None,
                ComposedKind::Other => return Lookup::Unresolved,
            };
            path.push(key.to_string());
            if self.is_hidden(&path) {
                return Lookup::Hidden;
            }
            let Some(child) = child else {
                return Lookup::Absent;
            };
            if let Some(interpolation) = child.interpolation() {
                match self.follow(&path, &interpolation, left) {
                    Lookup::Found(target) => path = target,
                    other => return other,
                }
            }
        }
        Lookup::Found(path)
    }

    /// Apply the `key=value` override `item`, as Hydra does. The value is set also when
    /// Hydra rejects the override; the reason is returned.
    pub(super) fn apply_override(
        &mut self,
        item: &Override,
        index: usize,
    ) -> Option<ComposeErrorKind> {
        let key = item.key.clone();
        if is_hydra_key(&key) || key.contains(['[', ']', '/']) {
            return None;
        }
        let path: Vec<&str> = item.key.split('.').collect();
        let (last, parents) = path.split_last()?;
        if path.iter().any(|segment| segment.is_empty()) {
            return None;
        }
        // Hydra looks for the key through interpolations, and sets it without them.
        let parent = self.lookup(&[], parents, &mut { MAX_INTERPOLATIONS });
        let existing = match &parent {
            Lookup::Found(parent) => self.existing(parent, last),
            _ => None,
        };

        if item.kind == OverrideKind::Delete {
            if parent == Lookup::Unresolved {
                self.unknown.push(Unknown {
                    cause: Cause::Override(index),
                    kind: UnknownKind::DeleteThroughInterpolation,
                });
                return None;
            }
            if parent == Lookup::Hidden {
                return None;
            }
            let (Some(existing), Lookup::Found(parent)) = (existing, &parent) else {
                return Some(ComposeErrorKind::DeleteKeyNotFound { key });
            };
            if let Some(text) = &item.value
                && let Some((written, value)) = different_values(text, existing)
            {
                return Some(ComposeErrorKind::DeleteOtherValue {
                    key,
                    written,
                    value,
                });
            }
            match select_mut(&mut self.root, parent).map(|parent| &mut parent.kind) {
                Some(ComposedKind::Mapping(mapping)) => {
                    mapping.remove(last);
                }
                Some(ComposedKind::Sequence(items)) => {
                    if let Some(position) = last.parse().ok().filter(|index| *index < items.len()) {
                        items.remove(position);
                    }
                }
                _ => {}
            }
            let mut deleted = parent.clone();
            deleted.push((*last).to_string());
            self.forget_unknown(&deleted);
            return None;
        }

        let source = Source::Override(index);
        let value = parse_value(item.value.as_deref().unwrap_or_default(), source);
        let is_container = matches!(
            value.kind,
            ComposedKind::Mapping(_) | ComposedKind::Sequence(_)
        );
        let rejected = match item.kind {
            OverrideKind::Change if select(&self.root, &path).is_none() => {
                Some(ComposeErrorKind::KeyNotFound { key })
            }
            OverrideKind::Add if existing.is_some() && !is_container => {
                Some(ComposeErrorKind::KeyExists { key })
            }
            _ => None,
        };
        self.set(&path, value, source);
        rejected
    }

    /// What OmegaConf's `select` gives for `key` in the container at `parent`: a `null` or a
    /// `???` counts as absent. An interpolation that is not resolved is given as it is.
    fn existing(&self, parent: &[String], key: &str) -> Option<&ComposedNode> {
        let written = select(select(&self.root, parent)?, &[key])?;
        let found = match self.lookup(parent, &[key], &mut { MAX_INTERPOLATIONS }) {
            Lookup::Found(target) => select(&self.root, &target)?,
            _ => written,
        };
        (!found.is_null() && !found.is_missing()).then_some(found)
    }

    /// Set the node at `path` to `value`, as `OmegaConf.update(merge=True)` does: a mapping
    /// merges into a mapping, any other value replaces what is there, and a parent that is
    /// not a container becomes a mapping.
    fn set(&mut self, path: &[&str], value: ComposedNode, source: Source) {
        let mut node = &mut self.root;
        for (index, key) in path.iter().enumerate() {
            let is_last = index + 1 == path.len();
            if let ComposedKind::Sequence(_) = node.kind {
                let Some(item) = select_mut(node, &[*key]) else {
                    return;
                };
                node = item;
                continue;
            }
            if node.mapping().is_none() {
                *node = ComposedNode::empty_mapping(source);
            }
            let mapping = node.mapping_mut().expect("a mapping");
            if mapping.entry(key).is_none() {
                mapping.sources.push(source);
                mapping.entries.push(ComposedEntry {
                    key: (*key).to_string(),
                    key_source: source,
                    value: ComposedNode::empty_mapping(source),
                });
                if is_last {
                    mapping.entries.last_mut().expect("the new entry").value = value;
                    return;
                }
            }
            let entry = mapping.entry_mut(key).expect("the entry");
            if is_last && (entry.value.mapping().is_none() || value.mapping().is_none()) {
                entry.key_source = source;
            }
            node = &mut entry.value;
        }
        let mut path = path.iter().map(ToString::to_string).collect();
        self.merge_at(&mut path, value);
    }
}

/// The value of a `~key=value` override and the value of the key, when Hydra finds that
/// they differ. `None` also when hydrust cannot compare them.
fn different_values(text: &str, existing: &ComposedNode) -> Option<(String, String)> {
    let is_sweep = split_top_level(text, ',').len() > 1;
    if is_sweep {
        return None;
    }
    let written = parse_value(text, existing.source);
    let (written, existing) = (written.scalar()?, existing.scalar()?);
    let is_null = written.config_value() == ConfigScalar::Null;
    // `parse_value` does not resolve every escape.
    let is_unresolved = [written, existing]
        .iter()
        .any(|scalar| scalar.text.contains("${") || scalar.text.contains('\\'));
    if is_null || is_unresolved || equal_in_python(written, existing)? {
        return None;
    }
    Some((as_override_value(written), as_override_value(existing)))
}

/// The node at `path`, through mapping keys and list indexes.
fn select<'a, T: AsRef<str>>(root: &'a ComposedNode, path: &[T]) -> Option<&'a ComposedNode> {
    path.iter()
        .map(AsRef::as_ref)
        .try_fold(root, |node, key| match &node.kind {
            ComposedKind::Mapping(mapping) => mapping.entry(key).map(|entry| &entry.value),
            ComposedKind::Sequence(items) => items.get(key.parse::<usize>().ok()?),
            _ => None,
        })
}

pub(super) fn select_mut<'a, T: AsRef<str>>(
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
