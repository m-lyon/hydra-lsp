//! Finds values in a composed config, as OmegaConf does: through interpolations.

use std::collections::HashSet;

use super::interpolation::Interpolation;
use super::merge::HYDRA_KEY;
use super::tree::{ComposedKind, ComposedNode};
use super::unknown::Unknown;
use crate::yaml::{InterpolationPath, TARGET_KEY, interpolations};

/// A lookup that follows more interpolations than this is read as a cycle.
const MAX_INTERPOLATIONS: usize = 50;

/// What is at a path, after each interpolation on the way is followed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The path of the value itself.
    Found(Vec<String>),
    Absent,
    Unresolved,
    /// The path goes into a part of the config that is not known.
    Hidden,
}

/// The key that an interpolation names. The value of the key can be an interpolation too.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NamedKey {
    Found(Vec<String>),
    /// The config does not have this key.
    Absent(Vec<String>),
    /// The interpolation has more dots than there are containers above it.
    AboveRoot,
    /// The value at this path is `???`, so nothing below it is known.
    BelowMissing(Vec<String>),
    /// Hydra cannot resolve the interpolation at this path, or hydrust does not follow it.
    Behind(Vec<String>),
    Unknown,
}

/// A `???` that an interpolation leads to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NamedMissing {
    /// The interpolation as it is written.
    pub(crate) interpolation: String,
    /// Where the `???` is in the value that the interpolation gives, such as `.x` or `[1]`.
    pub(crate) below: String,
    /// The path of the `???` in the config.
    pub(crate) key: Vec<String>,
}

/// A config, and what is not known about it.
#[derive(Clone, Copy)]
pub(crate) struct ConfigView<'a> {
    pub(super) root: &'a ComposedNode,
    pub(super) unknown: &'a [Unknown],
}

impl<'a> ConfigView<'a> {
    pub(super) fn is_hidden<T: AsRef<str>>(self, path: &[T]) -> bool {
        let is_unread = (0..=path.len())
            .any(|end| select(self.root, &path[..end]).is_some_and(ComposedNode::is_unread));
        is_unread || self.has_hidden_path(path)
    }

    /// Whether something in `unknown` is about `path` or a parent of it.
    fn has_hidden_path<T: AsRef<str>>(self, path: &[T]) -> bool {
        self.unknown
            .iter()
            .filter_map(Unknown::path)
            .any(|unknown| {
                unknown.len() <= path.len()
                    && unknown.iter().zip(path).all(|(a, b)| a == b.as_ref())
            })
    }

    /// What `interpolation`, the value at `path`, names.
    pub(super) fn follow(self, path: &[String], interpolation: &Interpolation) -> Lookup {
        self.follow_within(path, interpolation, &mut { MAX_INTERPOLATIONS })
    }

    /// Find `keys` from the container at `base`.
    pub(super) fn lookup<T: AsRef<str>>(self, base: &[String], keys: &[T]) -> Lookup {
        self.lookup_within(base, keys, &mut { MAX_INTERPOLATIONS })
    }

    fn follow_within(
        self,
        path: &[String],
        interpolation: &Interpolation,
        left: &mut usize,
    ) -> Lookup {
        let Some(rest) = left.checked_sub(1) else {
            return Lookup::Unresolved;
        };
        *left = rest;
        match interpolation {
            Interpolation::Text => Lookup::Found(path.to_vec()),
            Interpolation::Unsupported => Lookup::Unresolved,
            Interpolation::Path { dots: 0, keys } => self.lookup_within(&[], keys, left),
            Interpolation::Path { dots, keys } => match path.len().checked_sub(*dots) {
                Some(end) => self.lookup_within(&path[..end], keys, left),
                None => Lookup::Absent,
            },
        }
    }

    fn lookup_within<T: AsRef<str>>(self, base: &[String], keys: &[T], left: &mut usize) -> Lookup {
        let mut path = base.to_vec();
        for key in keys {
            let child = match self.child(&path, key.as_ref()) {
                Ok(child) => child,
                Err(unknown) => return unknown,
            };
            path.push(key.as_ref().to_string());
            if self.has_hidden_path(&path) {
                return Lookup::Hidden;
            }
            let Some(child) = child else {
                return Lookup::Absent;
            };
            if let Some(interpolation) = child.interpolation() {
                match self.follow_within(&path, &interpolation, left) {
                    Lookup::Found(target) => path = target,
                    other => return other,
                }
            }
        }
        Lookup::Found(path)
    }

    /// The value under `key` in the node at `path`.
    fn child(self, path: &[String], key: &str) -> Result<Option<&'a ComposedNode>, Lookup> {
        if path.is_empty() && key == HYDRA_KEY {
            return Err(Lookup::Unresolved);
        }
        let Some(node) = select(self.root, path) else {
            return Ok(None);
        };
        match &node.kind {
            _ if node.is_unread() => Err(Lookup::Hidden),
            ComposedKind::Mapping(mapping) => Ok(mapping.entry(key).map(|entry| &entry.value)),
            ComposedKind::Sequence(items) => match key.parse::<usize>() {
                Ok(index) => Ok(items.get(index)),
                Err(_) => Err(Lookup::Unresolved),
            },
            ComposedKind::Scalar(_) => Ok(None),
            ComposedKind::Other => Err(Lookup::Unresolved),
        }
    }

    /// The key that an interpolation with `dots` and `keys`, in the value at `path`, names.
    pub(crate) fn named_key<T: AsRef<str>>(
        self,
        path: &[String],
        dots: usize,
        keys: &[T],
    ) -> NamedKey {
        let base = match dots {
            0 => &[],
            _ => match path.len().checked_sub(dots) {
                Some(end) => &path[..end],
                None => return NamedKey::AboveRoot,
            },
        };
        if select(self.root, base).is_none() {
            return NamedKey::Unknown;
        }
        let Some((last, parents)) = keys.split_last() else {
            return NamedKey::Unknown;
        };
        let mut container = base.to_vec();
        let mut left = MAX_INTERPOLATIONS;
        for key in parents {
            let mut child = container.clone();
            child.push(key.as_ref().to_string());
            container = match self.lookup_within(&container, &[key], &mut left) {
                Lookup::Found(target) => target,
                Lookup::Absent if select(self.root, &child).is_none() => {
                    return self.absent(&container, child);
                }
                _ => return NamedKey::Behind(child),
            };
        }
        let child = self.child(&container, last.as_ref());
        let mut path = container.clone();
        path.push(last.as_ref().to_string());
        match child {
            Ok(Some(_)) => NamedKey::Found(path),
            Ok(None) if !self.has_hidden_path(&path) => self.absent(&container, path),
            _ => NamedKey::Unknown,
        }
    }

    fn absent(self, container: &[String], path: Vec<String>) -> NamedKey {
        // An override can supply a container that is `???`.
        match select(self.root, container) {
            Some(node) if node.is_missing() => NamedKey::BelowMissing(container.to_vec()),
            _ => NamedKey::Absent(path),
        }
    }

    /// The `???` values that OmegaConf reads to resolve `text`, the value at `path`.
    pub(crate) fn missing_values(self, path: &[String], text: &str) -> Vec<NamedMissing> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for interpolation in interpolations(text) {
            let Some(names) = interpolation.key_path() else {
                continue;
            };
            let is_whole = interpolation.span == (0..text.len());
            let mut missing = Vec::new();
            self.missing_from(path, names, "", is_whole, &mut seen, &mut missing);
            let written = &text[interpolation.span.clone()];
            found.extend(missing.into_iter().map(|(below, key)| NamedMissing {
                interpolation: written.to_string(),
                below,
                key,
            }));
        }
        found
    }

    /// Add the `???` values that the interpolation `names`, in the value at `path`, leads to. With
    /// `is_whole`, it gives the whole value, so a mapping or a list is read too.
    fn missing_from<S>(
        self,
        path: &[String],
        names: &InterpolationPath<S>,
        below: &str,
        is_whole: bool,
        seen: &mut HashSet<Vec<String>>,
        found: &mut Vec<(String, Vec<String>)>,
    ) {
        match self.named_key(path, names.dots, &names.key_names()) {
            NamedKey::Found(key) => {
                self.missing_at(key, below, is_whole && !names.is_dynamic, seen, found);
            }
            NamedKey::Behind(key) => self.missing_at(key, below, false, seen, found),
            NamedKey::BelowMissing(key) => found.push((below.to_string(), key)),
            NamedKey::Absent(_) | NamedKey::AboveRoot | NamedKey::Unknown => {}
        }
    }

    fn missing_at(
        self,
        key: Vec<String>,
        below: &str,
        is_whole: bool,
        seen: &mut HashSet<Vec<String>>,
        found: &mut Vec<(String, Vec<String>)>,
    ) {
        if self.is_hidden(&key) || !seen.insert(key.clone()) {
            return;
        }
        let Some(node) = select(self.root, &key) else {
            return;
        };
        let child = |name: String| [key.as_slice(), &[name]].concat();
        match &node.kind {
            _ if node.is_missing() => found.push((below.to_string(), key)),
            ComposedKind::Scalar(scalar) => {
                for interpolation in interpolations(&scalar.text) {
                    if let Some(names) = interpolation.key_path() {
                        let is_whole = is_whole && interpolation.span == (0..scalar.text.len());
                        self.missing_from(&key, names, below, is_whole, seen, found);
                    }
                }
            }
            // The rules check a `_target_` node on its own.
            ComposedKind::Mapping(mapping) if is_whole && mapping.entry(TARGET_KEY).is_none() => {
                for entry in &mapping.entries {
                    let below = format!("{below}.{}", entry.key);
                    self.missing_at(child(entry.key.clone()), &below, true, seen, found);
                }
            }
            ComposedKind::Sequence(items) if is_whole => {
                for index in 0..items.len() {
                    let below = format!("{below}[{index}]");
                    self.missing_at(child(index.to_string()), &below, true, seen, found);
                }
            }
            _ => {}
        }
    }

    /// The value of the key that `keys` name, or with no keys, the container they start in.
    pub(crate) fn container(
        self,
        path: &[String],
        dots: usize,
        keys: &[String],
    ) -> Option<&'a ComposedNode> {
        let base = match dots {
            0 => &[],
            _ => &path[..path.len().checked_sub(dots)?],
        };
        match self.lookup(base, keys) {
            Lookup::Found(target) => select(self.root, &target),
            _ => None,
        }
    }

    /// The value at `path`, or what its interpolation names. `None` if that is not known.
    pub(crate) fn value(self, path: &[String]) -> Option<&'a ComposedNode> {
        match self.lookup(&[], path) {
            Lookup::Found(target) => select(self.root, &target),
            _ => None,
        }
    }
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
