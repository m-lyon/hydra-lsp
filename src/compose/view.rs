//! Finds values in a composed config, as OmegaConf does: through interpolations.

use super::interpolation::Interpolation;
use super::merge::HYDRA_KEY;
use super::tree::{ComposedKind, ComposedNode};
use super::unknown::Unknown;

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
    Unknown,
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
                // The interpolation at `child` has its own problem.
                _ => return NamedKey::Unknown,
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
            Some(node) if node.is_missing() => NamedKey::Unknown,
            _ => NamedKey::Absent(path),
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
