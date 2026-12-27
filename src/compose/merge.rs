//! The merge of configs and overrides into one config. It follows OmegaConf.

use std::sync::Arc;

use super::composition::{Cause, ComposeError, ComposeErrorKind, ComposedConfig};
use super::interpolation::Interpolation;
use super::order::is_hydra_key;
use super::schema::{Assignment, ClassRef, Mismatch, TypeHint, ValueType, described, string};
use super::tree::{ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, Source};
use super::unknown::{Unknown, UnknownKind};
use super::value::{as_override_value, equal_in_python, parse_value, split_top_level};
use crate::context::{Override, OverrideKind};
use crate::python::environment::PythonConfig;
use crate::python::structured_config::{is_subclass, structured_class};
use crate::yaml::{ConfigScalar, MISSING};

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

/// Reads the dataclasses that a merge needs.
#[derive(Clone, Copy)]
pub(super) struct Classes<'a> {
    pub(super) db: &'a dyn ty_python_semantic::Db,
    pub(super) python: PythonConfig,
}

impl Classes<'_> {
    fn is_subclass(self, class: &ClassRef, other: &ClassRef) -> bool {
        is_subclass(self.db, self.python, class, other)
    }

    /// The config of `class` with its defaults.
    fn defaults(self, class: &ClassRef) -> Option<ComposedNode> {
        structured_class(self.db, self.python, class).map(|class| class.node.clone())
    }

    fn is_frozen(&self, class: &ClassRef) -> bool {
        structured_class(self.db, self.python, class).is_some_and(|class| class.is_frozen)
    }
}

/// A value that a dataclass does not accept, at a path of the config.
struct Rejected {
    path: Vec<String>,
    error: ComposeError,
}

/// A config while Hydra builds it.
pub(super) struct Merged<'a> {
    pub(super) root: ComposedNode,
    pub(super) unknown: Vec<Unknown>,
    rejected: Vec<Rejected>,
    configs: &'a [ComposedConfig],
    classes: Classes<'a>,
    /// What loads the config that is merged.
    loaded_by: Cause,
    /// A mapping that accepts changes although its dataclass, or one above it, is frozen.
    opened: Option<Vec<String>>,
}

impl<'a> Merged<'a> {
    pub(super) fn new(
        root: ComposedNode,
        unknown: Vec<Unknown>,
        configs: &'a [ComposedConfig],
        classes: Classes<'a>,
    ) -> Self {
        Self {
            root,
            unknown,
            rejected: Vec::new(),
            configs,
            classes,
            loaded_by: Cause::Primary,
            opened: None,
        }
    }

    /// Merge `config`, which `loaded_by` loads, into the root, as `OmegaConf.merge` does:
    /// mappings merge key by key, and any other value replaces what is there. A `???` replaces
    /// nothing.
    pub(super) fn merge(&mut self, config: ComposedNode, loaded_by: Cause) {
        self.loaded_by = loaded_by;
        self.merge_at(&mut Vec::new(), config);
    }

    /// Merge `config` onto `schema`, the stored config with the same path. Hydra does this
    /// before it puts the config at `package`.
    pub(super) fn onto_schema(
        &mut self,
        schema: ComposedNode,
        config: ComposedNode,
        package: &[&str],
        loaded_by: Cause,
    ) -> ComposedNode {
        let mut merged = Self::new(schema, Vec::new(), self.configs, self.classes);
        merged.opened = Some(Vec::new());
        merged.merge(config, loaded_by);
        let at_package = |path: &mut Vec<String>| {
            path.splice(0..0, package.iter().map(ToString::to_string));
        };
        for rejected in &mut merged.rejected {
            at_package(&mut rejected.path);
        }
        for unknown in &mut merged.unknown {
            if let UnknownKind::MergeOntoInterpolation { path, .. } = &mut unknown.kind {
                at_package(path);
            }
        }
        self.rejected.extend(merged.rejected);
        self.unknown.extend(merged.unknown);
        merged.root
    }

    /// What the dataclasses of the launch do not accept, where the config is known.
    pub(super) fn take_errors(&mut self) -> Vec<ComposeError> {
        let rejected = std::mem::take(&mut self.rejected);
        if self.unknown.iter().any(|unknown| unknown.path().is_none()) {
            return Vec::new();
        }
        rejected
            .into_iter()
            .filter(|rejected| !self.is_hidden(&rejected.path))
            .map(|rejected| rejected.error)
            .collect()
    }

    fn reject(&mut self, path: Vec<String>, source: Source, kind: ComposeErrorKind) {
        let error = ComposeError {
            cause: self.cause(source),
            kind,
        };
        self.rejected.push(Rejected { path, error });
    }

    fn reject_value(&mut self, path: &[String], mismatch: Mismatch) {
        let path = [path, mismatch.path.as_slice()].concat();
        let kind = ComposeErrorKind::ValueNotConverted {
            key: path.join("."),
            value: mismatch.value,
            expected: mismatch.expected,
        };
        self.reject(path, mismatch.source, kind);
    }

    /// The frozen dataclass that has the container at `path` in it.
    fn frozen_class(&self, path: &[String]) -> Option<Arc<ClassRef>> {
        let first = match &self.opened {
            Some(opened) if path.starts_with(opened) => opened.len() + 1,
            _ => 0,
        };
        (first..=path.len()).rev().find_map(|end| {
            let class = select(&self.root, &path[..end])?.mapping()?.class.clone()?;
            self.classes.is_frozen(&class).then_some(class)
        })
    }

    /// The error of a change to `path`, if it is in a frozen dataclass.
    fn frozen_error(&self, path: &[String]) -> Option<ComposeErrorKind> {
        let (_, container) = path.split_last()?;
        let class = self.frozen_class(container)?;
        Some(ComposeErrorKind::FrozenClass {
            key: path.join("."),
            class: class.name.clone(),
        })
    }

    /// Whether the merge of `value` into the node at `path` sets this node, and not only what
    /// is in it.
    fn sets_node(&self, path: &[String], value: &ComposedNode) -> bool {
        let Some(node) = select(&self.root, path) else {
            return true;
        };
        let is_container = node.hint.as_ref().is_some_and(TypeHint::is_container)
            || node.mapping().is_some()
            || node.items().is_some();
        match &value.kind {
            _ if value.is_unread() => false,
            _ if value.is_missing() => {
                !is_container && node.hint.as_ref().is_none_or(TypeHint::is_open)
            }
            _ if value.is_null() && is_container => {
                !value.hint.as_ref().is_some_and(TypeHint::is_container)
            }
            ComposedKind::Mapping(_) => !is_container,
            ComposedKind::Sequence(items) => !is_container || !items.is_empty(),
            _ => true,
        }
    }

    /// Reject `value` for the node at `path` if a frozen dataclass has this node. Its value is
    /// set all the same.
    fn reject_frozen(&mut self, path: &[String], value: &ComposedNode) -> bool {
        if !self.sets_node(path, value) {
            return false;
        }
        let Some(kind) = self.frozen_error(path) else {
            return false;
        };
        // Hydra reports the first field of a dataclass.
        let is_reported = matches!(value.source, Source::Python { .. })
            && self.rejected.iter().any(|rejected| {
                rejected.error.cause == self.loaded_by
                    && matches!(rejected.error.kind, ComposeErrorKind::FrozenClass { .. })
            });
        if !is_reported {
            self.reject(path.to_vec(), value.source, kind);
        }
        if let Some(node) = select_mut(&mut self.root, path)
            && !value.is_missing()
        {
            node.kind = value.kind.clone();
            node.source = value.source;
            self.forget_unknown(path);
        }
        true
    }

    /// `value`, for the node at `path`, as a value of the type `hint`.
    fn assigned(
        &mut self,
        path: &[String],
        hint: Option<&TypeHint>,
        value: ComposedNode,
    ) -> ComposedNode {
        let Some(hint) = hint else {
            return value;
        };
        let classes = self.classes;
        let is_subclass = |class: &ClassRef, other: &ClassRef| classes.is_subclass(class, other);
        let mut assignment = Assignment::new(&is_subclass);
        let value = assignment.assign(hint, value);
        for mismatch in assignment.mismatches {
            self.reject_value(path, mismatch);
        }
        value
    }

    /// The value of the type `hint` that a mapping or a list merges onto when there is none.
    fn empty(&self, hint: &TypeHint, source: Source) -> Option<ComposedNode> {
        let node = match &hint.value_type {
            ValueType::Dict(_) => ComposedNode::empty_mapping(source),
            ValueType::Class(class) => self
                .classes
                .defaults(class)
                .unwrap_or_else(|| ComposedNode::untyped(source, ComposedKind::Other)),
            _ => return None,
        };
        Some(ComposedNode {
            hint: Some(hint.clone()),
            ..node
        })
    }

    fn merge_at(&mut self, path: &mut Vec<String>, value: ComposedNode) {
        if self.reject_frozen(path, &value) {
            return;
        }
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        let hint = node.hint.clone();
        if value.is_missing() {
            self.merge_missing(path, value);
            return;
        }
        let is_mapping = matches!(value.kind, ComposedKind::Mapping(_));
        let is_unread = value.is_unread();
        if is_mapping && (node.is_null() || node.is_missing() || node.interpolation().is_some()) {
            let source = node.source;
            if let Some(empty) = hint.as_ref().and_then(|hint| self.empty(hint, source))
                && let Some(node) = select_mut(&mut self.root, path)
            {
                *node = empty;
            }
        }
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        let class = node.mapping().and_then(|mapping| mapping.class.clone());
        if let Some(class) = class
            && !is_mapping
            && !value.is_null()
            && !is_unread
        {
            let mismatch = Mismatch {
                path: Vec::new(),
                source: value.source,
                value: described(&value),
                expected: class.name.clone(),
            };
            self.reject_value(path, mismatch);
            return;
        }
        match (&node.kind, value.kind) {
            // Its keys are not known after this either.
            (ComposedKind::Other, ComposedKind::Mapping(_)) if node.is_unread() => {}
            (ComposedKind::Mapping(_), ComposedKind::Other) if is_unread => {
                node.kind = ComposedKind::Other;
                node.source = value.source;
            }
            (ComposedKind::Mapping(_), ComposedKind::Mapping(other)) => {
                self.merge_mapping(path, other, value.hint, value.source);
            }
            (_, ComposedKind::Sequence(items))
                if hint
                    .as_ref()
                    .and_then(TypeHint::element)
                    .is_some_and(|element| element.class().is_some()) =>
            {
                self.merge_objects(path, &hint.expect("a list type"), items, value.source);
            }
            (ComposedKind::Sequence(_), kind @ ComposedKind::Sequence(_)) => {
                // The list keeps its own type.
                let value = ComposedNode::untyped(value.source, kind);
                self.replace(path, hint.as_ref(), value);
            }
            (_, kind) => {
                self.replace(path, hint.as_ref(), ComposedNode { kind, ..value });
                // A mapping can be here because it merges onto a value that is not known.
                if !is_mapping {
                    self.forget_unknown(path);
                }
            }
        }
    }

    fn replace(&mut self, path: &[String], hint: Option<&TypeHint>, value: ComposedNode) {
        let value = self.assigned(path, hint, value);
        if let Some(node) = select_mut(&mut self.root, path) {
            *node = value;
        }
    }

    /// Merge `other` into the mapping at `path`. `hint` is the declared type of `other`.
    fn merge_mapping(
        &mut self,
        path: &mut Vec<String>,
        other: ComposedMapping,
        hint: Option<TypeHint>,
        source: Source,
    ) {
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        let element = node.hint.as_ref().and_then(TypeHint::element).cloned();
        let is_untyped = node.hint.is_none();
        let Some(mapping) = node.mapping_mut() else {
            return;
        };
        if let (Some(class), Some(expected)) = (&other.class, &mapping.class)
            && !self.classes.is_subclass(class, expected)
        {
            let mismatch = Mismatch {
                path: Vec::new(),
                source,
                value: format!("`{}`", class.name),
                expected: expected.name.clone(),
            };
            self.reject_value(path, mismatch);
            return;
        }
        mapping.sources.extend(other.sources);
        // A dataclass can add keys to one of its base classes.
        let closed = mapping.class.clone().filter(|_| other.class.is_none());
        for entry in other.entries {
            self.merge_entry(path, entry, element.as_ref(), closed.as_deref());
        }
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        if let Some(class) = other.class
            && let Some(mapping) = node.mapping_mut()
        {
            mapping.class = Some(class);
        }
        if is_untyped && let Some(hint) = hint {
            self.retype(path, hint);
        }
    }

    /// Merge `value`, a `???`, into the node at `path`. It keeps the value there, and can give
    /// it a type.
    fn merge_missing(&mut self, path: &mut Vec<String>, value: ComposedNode) {
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        let Some(hint) = value.hint.clone() else {
            return;
        };
        let is_container = matches!(
            node.kind,
            ComposedKind::Mapping(_) | ComposedKind::Sequence(_)
        );
        match hint.class().cloned() {
            Some(class) if node.mapping().is_some() => {
                // The dataclass adds its keys, and no value.
                if let Some(mut fields) = self.classes.defaults(&class) {
                    for entry in fields
                        .mapping_mut()
                        .into_iter()
                        .flat_map(|m| &mut m.entries)
                    {
                        entry.value.kind = string(MISSING);
                    }
                    if let ComposedKind::Mapping(mapping) = fields.kind {
                        self.merge_mapping(path, mapping, Some(hint), value.source);
                    }
                } else {
                    node.kind = ComposedKind::Other;
                    node.hint = Some(hint);
                }
            }
            _ if node.hint.is_some() || (is_container && !hint.is_container()) => {}
            _ if hint.is_container() && !is_container => *node = value,
            _ => self.retype(path, hint),
        }
    }

    /// Give the declared type `hint` to the node at `path`, which has none.
    fn retype(&mut self, path: &[String], hint: TypeHint) {
        let Some(node) = select_mut(&mut self.root, path) else {
            return;
        };
        let has_class = node
            .mapping()
            .is_some_and(|mapping| mapping.class.is_some());
        // OmegaConf does not check these.
        if node.items().is_some() || (has_class && hint.class().is_none()) {
            node.hint = Some(hint);
        } else {
            let node = node.clone();
            self.replace(path, Some(&hint), node);
        }
    }

    /// Replace the list at `path` with `items`, each merged onto the dataclass of the list.
    fn merge_objects(
        &mut self,
        path: &mut Vec<String>,
        hint: &TypeHint,
        items: Vec<ComposedNode>,
        source: Source,
    ) {
        let element = hint.element().expect("a list type");
        let bases = items
            .iter()
            .map(|item| match item.kind {
                ComposedKind::Mapping(_) => self.empty(element, item.source),
                _ => None,
            })
            .map(|base| base.unwrap_or_else(|| ComposedNode::untyped(source, string(MISSING))))
            .collect();
        if let Some(node) = select_mut(&mut self.root, path) {
            *node = ComposedNode {
                source,
                kind: ComposedKind::Sequence(bases),
                hint: Some(hint.clone()),
            };
        }
        self.forget_unknown(path);
        for (index, item) in items.into_iter().enumerate() {
            path.push(index.to_string());
            if item.mapping().is_some() {
                let opened = self.opened.replace(path.clone());
                self.merge_at(path, item);
                self.opened = opened;
            } else {
                self.replace(path, Some(element), item);
            }
            path.pop();
        }
    }

    /// Merge `entry` into the mapping at `path`, whose values have the type `element`. The
    /// dataclass `closed` accepts no new key.
    fn merge_entry(
        &mut self,
        path: &mut Vec<String>,
        mut entry: ComposedEntry,
        element: Option<&TypeHint>,
        closed: Option<&ClassRef>,
    ) {
        let Some(mapping) = select_mut(&mut self.root, path).and_then(ComposedNode::mapping_mut)
        else {
            return;
        };
        let is_missing = entry.value.is_missing();
        let is_mapping = entry.value.mapping().is_some();
        let is_scalar = entry.value.scalar().is_some();
        path.push(entry.key.clone());
        if let Some(existing) = mapping.entry(&entry.key) {
            let interpolation = existing.value.interpolation();
            if (is_mapping || is_missing)
                && let Some(interpolation) = interpolation
            {
                self.replace_with_target(path, &interpolation, &entry);
            }
            if !is_missing
                && let Some(existing) = self.entry_mut(path)
                && (existing.value.mapping().is_none() || !is_mapping)
            {
                existing.key_source = entry.key_source;
            }
            self.merge_at(path, entry.value);
            path.pop();
            return;
        }
        let is_frozen = if let Some(class) = closed {
            let kind = ComposeErrorKind::KeyNotInClass {
                key: path.join("."),
                class: class.name.clone(),
            };
            self.reject(path.clone(), entry.key_source, kind);
            false
        } else {
            self.reject_frozen(path, &entry.value)
        };
        let element = element.filter(|_| !is_frozen);
        let base = element
            .filter(|element| is_mapping && element.class().is_some())
            .and_then(|element| self.empty(element, entry.value.source));
        let merged = match base {
            Some(base) => Some(std::mem::replace(&mut entry.value, base)),
            None => {
                // OmegaConf does not check a mapping or a list that it adds here.
                let is_checked = is_scalar || !element.is_some_and(TypeHint::is_primitive);
                let element = element.filter(|_| is_checked);
                entry.value = self.assigned(path, element, entry.value);
                None
            }
        };
        let parent = &path[..path.len() - 1];
        if let Some(mapping) =
            select_mut(&mut self.root, parent).and_then(ComposedNode::mapping_mut)
        {
            mapping.entries.push(entry);
        }
        if let Some(value) = merged {
            self.merge_at(path, value);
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
            let hint = existing.value.hint.clone();
            self.replace(path, hint.as_ref(), target);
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
            Source::Python { .. } => self.loaded_by.clone(),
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
        let is_unread = (0..=path.len())
            .any(|end| select(&self.root, &path[..end]).is_some_and(ComposedNode::is_unread));
        is_unread || self.has_hidden_path(path)
    }

    /// Whether something in [`Self::unknown`] is about `path` or a parent of it.
    fn has_hidden_path<T: AsRef<str>>(&self, path: &[T]) -> bool {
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
                _ if node.is_unread() => return Lookup::Hidden,
                ComposedKind::Mapping(mapping) => mapping.entry(key).map(|entry| &entry.value),
                ComposedKind::Sequence(items) => match key.parse::<usize>() {
                    Ok(index) => items.get(index),
                    Err(_) => return Lookup::Unresolved,
                },
                ComposedKind::Scalar(_) => None,
                ComposedKind::Other => return Lookup::Unresolved,
            };
            path.push(key.to_string());
            if self.has_hidden_path(&path) {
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
    /// Hydra rejects the override, unless a frozen dataclass has it. The reason is returned.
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
            let mut deleted = parent.clone();
            deleted.push((*last).to_string());
            if let Some(error) = self.frozen_error(&deleted) {
                return Some(error);
            }
            match select_mut(&mut self.root, parent).map(|parent| &mut parent.kind) {
                Some(ComposedKind::Mapping(mapping)) => {
                    // Hydra opens the root of the config only.
                    if let Some(class) = mapping.class.as_ref().filter(|_| !parent.is_empty()) {
                        return Some(ComposeErrorKind::DeleteKeyOfClass {
                            key,
                            class: class.name.clone(),
                        });
                    }
                    mapping.remove(last);
                }
                Some(ComposedKind::Sequence(items)) => {
                    if let Some(position) = last.parse().ok().filter(|index| *index < items.len()) {
                        items.remove(position);
                    }
                }
                _ => {}
            }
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
        let rejected = rejected.or_else(|| self.frozen_override(&path, &value));
        if let Some(ComposeErrorKind::FrozenClass { .. }) = rejected {
            return rejected;
        }
        self.set(&path, value, source);
        rejected
    }

    /// The error of an override that sets `path` to `value`, if a frozen dataclass has it.
    fn frozen_override(&self, path: &[&str], value: &ComposedNode) -> Option<ComposeErrorKind> {
        let path: Vec<String> = path.iter().map(ToString::to_string).collect();
        let is_known = !self.is_hidden(&path);
        let is_changed = value.scalar().is_some() || self.sets_node(&path, value);
        self.frozen_error(&path).filter(|_| is_known && is_changed)
    }

    /// What OmegaConf's `select` gives for `key` in the container at `parent`: a `null` or a
    /// `???` counts as absent. An interpolation that is not resolved is given as it is.
    fn existing(&self, parent: &[String], key: &str) -> Option<&ComposedNode> {
        let written = select(select(&self.root, parent)?, &[key])?;
        let found = match self.lookup(parent, &[key], &mut { MAX_INTERPOLATIONS }) {
            Lookup::Found(target) => select(&self.root, &target)?,
            _ => written,
        };
        (!found.is_null() && !found.is_missing() && !found.is_unread()).then_some(found)
    }

    /// Set the node at `path` to `value`, as `OmegaConf.update(merge=True)` does: a mapping
    /// merges into a mapping, any other value replaces what is there, and a parent that is
    /// not a container becomes a mapping.
    fn set(&mut self, path: &[&str], value: ComposedNode, source: Source) {
        let mut parent: Vec<String> = Vec::new();
        for (index, key) in path.iter().enumerate() {
            let is_last = index + 1 == path.len();
            let Some(node) = select_mut(&mut self.root, &parent) else {
                return;
            };
            if node.is_unread() {
                return;
            }
            let hint = node.hint.clone();
            if !matches!(
                node.kind,
                ComposedKind::Sequence(_) | ComposedKind::Mapping(_)
            ) {
                self.replace(&parent, hint.as_ref(), ComposedNode::empty_mapping(source));
            }
            let Some(node) = select_mut(&mut self.root, &parent) else {
                return;
            };
            parent.push((*key).to_string());
            let Some(mapping) = node.mapping_mut() else {
                continue;
            };
            if let Some(entry) = mapping.entry_mut(key) {
                if is_last && (entry.value.mapping().is_none() || value.mapping().is_none()) {
                    entry.key_source = source;
                }
                continue;
            }
            mapping.sources.push(source);
            let added = match is_last {
                true => value.clone(),
                false => ComposedNode::empty_mapping(source),
            };
            let element = hint.as_ref().and_then(TypeHint::element);
            let added = self.assigned(&parent, element, added);
            let above = &parent[..index];
            if let Some(mapping) =
                select_mut(&mut self.root, above).and_then(ComposedNode::mapping_mut)
            {
                mapping.entries.push(ComposedEntry {
                    key: (*key).to_string(),
                    key_source: source,
                    value: added,
                });
            }
            if is_last {
                return;
            }
        }
        if value.scalar().is_some() {
            self.forget_unknown(&parent);
            let hint = select(&self.root, &parent).and_then(|node| node.hint.clone());
            self.replace(&parent, hint.as_ref(), value);
        } else {
            self.merge_at(&mut parent, value);
        }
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
