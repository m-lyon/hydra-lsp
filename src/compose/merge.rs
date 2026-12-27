//! The merge of configs and overrides into one config. It follows OmegaConf.

use std::sync::Arc;

use super::error::{Cause, ComposeError, ComposeErrorKind};
use super::loaded_config::ComposedConfig;
use super::unknown::{Unknown, UnknownKind};
use super::view::{ConfigView, Lookup};
use crate::config::{
    Assignment, ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, Interpolation,
    Mismatch, Override, OverrideKind, Source, TypeHint, ValueType, as_override_value, described,
    equal_in_python, is_hydra_key, parse_value, select, select_mut, split_top_level, string,
};
use crate::python::environment::PythonConfig;
use crate::python::structured_config::{is_subclass, structured_class};
use crate::python_location::ClassRef;
use crate::yaml::{ConfigScalar, MISSING};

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
        let target = match self.view().follow(path, interpolation) {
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

    fn view(&self) -> ConfigView<'_> {
        ConfigView {
            root: &self.root,
            unknown: &self.unknown,
        }
    }

    /// Whether `path` is in a part that is not known.
    pub(super) fn is_hidden<T: AsRef<str>>(&self, path: &[T]) -> bool {
        self.view().is_hidden(path)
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
        let parent = self.view().lookup(&[], parents);
        if item.kind == OverrideKind::Delete {
            return self.delete(item, index, parent, last);
        }

        let exists =
            matches!(&parent, Lookup::Found(parent) if self.existing(parent, last).is_some());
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
            OverrideKind::Add if exists && !is_container => {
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

    /// Apply `item`, the override at `index`, which deletes the key `last` of the container at
    /// `parent`. The reason is returned when Hydra rejects it.
    fn delete(
        &mut self,
        item: &Override,
        index: usize,
        parent: Lookup,
        last: &str,
    ) -> Option<ComposeErrorKind> {
        let key = item.key.clone();
        let parent = match parent {
            Lookup::Found(parent) => parent,
            Lookup::Unresolved => {
                self.unknown.push(Unknown {
                    cause: Cause::Override(index),
                    kind: UnknownKind::DeleteThroughInterpolation,
                });
                return None;
            }
            Lookup::Hidden => return None,
            Lookup::Absent => return Some(ComposeErrorKind::DeleteKeyNotFound { key }),
        };
        let Some(existing) = self.existing(&parent, last) else {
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
        deleted.push(last.to_string());
        if let Some(error) = self.frozen_error(&deleted) {
            return Some(error);
        }
        match select_mut(&mut self.root, &parent).map(|parent| &mut parent.kind) {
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
        None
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
        let found = match self.view().lookup(parent, &[key]) {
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

#[cfg(test)]
mod tests {
    //! The expected configs were checked against Hydra 1.3.2 (`hydra.compose`), with the key
    //! order that OmegaConf gives.

    use super::*;
    use crate::compose::composition::Composition;
    use crate::compose::test_support::{
        Fixture, app, composed, config, errors, json, range, supplier, unknown,
    };
    use tower_lsp::lsp_types::Range;

    /// The path from the fixture, range and text of the scalar at `path`.
    fn supplied_by(
        fixture: &Fixture,
        composition: &Composition,
        path: &[&str],
    ) -> (String, Option<Range>) {
        let node = composition.get_path(path).expect("a node");
        supplier(fixture, composition, node.source)
    }

    /// `primary` with `layer` merged onto it.
    fn layered(primary: &str, layer: &str) -> Fixture {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            &format!("defaults: [_self_, layer]\n{primary}"),
        );
        fixture.write("conf/layer.yaml", layer);
        fixture
    }

    #[test]
    fn merges_as_omegaconf_does() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - base\n  - _self_\nmapping:\n  b: 2\n  nested: {y: 2}\nlist: [3]\nscalar: new\nmissing: ???\nmissing_map: ???\nto_null: null\nto_scalar: 5\nto_map: {k: 1}\nadded: 1\n",
        );
        fixture.write(
            "conf/base.yaml",
            "mapping:\n  a: 1\n  nested: {x: 1}\nlist: [1, 2]\nscalar: old\nmissing: kept\nmissing_map: {k: 1}\nto_null: {k: 1}\nto_scalar: {k: 1}\nto_map: text\nonly_base: ${scalar}\nnested_defaults:\n  defaults: [1]\n",
        );

        assert_eq!(
            config(&fixture, "config", &[]),
            concat!(
                r#"{"mapping":{"a":1,"nested":{"x":1,"y":2},"b":2},"list":[3],"scalar":"new","#,
                r#""missing":"kept","missing_map":{"k":1},"to_null":null,"to_scalar":5,"#,
                r#""to_map":{"k":1},"only_base":"${scalar}","nested_defaults":{"defaults":[1]},"added":1}"#
            )
        );
    }

    #[test]
    fn applies_yaml_merge_keys() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            concat!(
                "common: &common {port: 1, host: a}\n",
                "other: &other {port: 5, user: root}\n",
                "nested: &nested {<<: *other, user: me}\n",
                "db: {host: x, <<: *common}\n",
                "list: {<<: [*common, *nested]}\n",
                "quoted: {\"<<\": *common}\n",
            ),
        );

        assert_eq!(
            config(&fixture, "config", &["db.port=2"]),
            concat!(
                r#"{"common":{"port":1,"host":"a"},"other":{"port":5,"user":"root"},"#,
                r#""nested":{"port":5,"user":"me"},"db":{"port":2,"host":"x"},"#,
                r#""list":{"port":1,"user":"me","host":"a"},"#,
                r#""quoted":{"<<":{"port":1,"host":"a"}}}"#
            )
        );
        assert_eq!(
            errors(&fixture, "config", &["db.prot=2"]),
            [
                "Hydra rejects the override `db.prot=2`: Could not override `db.prot`: the config has no such key. To add the key, use `+db.prot=2`"
            ]
        );
    }

    /// OmegaConf merges the mapping into a copy of what the interpolation names.
    #[test]
    fn a_mapping_merges_onto_a_copy_of_the_target_of_an_interpolation() {
        let train = r#""train":{"root":"/d","batch":8}"#;
        for (primary, layer, expected) in [
            // The copy has the keys that the layer changed before it, and no others.
            (
                "val: ${train}",
                "train: {root: /e}\nval: {n: 1}",
                r#"{"train":{"root":"/e","batch":8},"val":{"root":"/e","batch":8,"n":1}}"#
                    .to_string(),
            ),
            (
                "val: ${train}",
                "val: {n: 1}\ntrain: {root: /e}",
                r#"{"train":{"root":"/e","batch":8},"val":{"root":"/d","batch":8,"n":1}}"#
                    .to_string(),
            ),
            (
                "val: ${b}\nb: ${train}",
                "val: {n: 1}",
                format!(r#"{{{train},"val":{{"root":"/d","batch":8,"n":1}},"b":"${{train}}"}}"#),
            ),
            (
                "g: {val: '${..train}', w: '${.x}', x: {y: 1}}",
                "g: {val: {n: 1}, w: {n: 2}}",
                format!(
                    r#"{{{train},"g":{{"val":{{"root":"/d","batch":8,"n":1}},"w":{{"y":1,"n":2}},"x":{{"y":1}}}}}}"#
                ),
            ),
            (
                "l: [{b: {c: 1}}]\nval: '${l[0].b}'",
                "val: {n: 1}",
                format!(r#"{{{train},"l":[{{"b":{{"c":1}}}}],"val":{{"c":1,"n":1}}}}"#),
            ),
            (
                "val: ${train}",
                "val: ???",
                format!(r#"{{{train},"val":{{"root":"/d","batch":8}}}}"#),
            ),
            // A target that is not a container is replaced.
            (
                "val: ${train.root}\nw: ${nope}\nname: run-${train.batch}",
                "val: {n: 1}\nw: {n: 2}\nname: {n: 3}",
                format!(r#"{{{train},"val":{{"n":1}},"w":{{"n":2}},"name":{{"n":3}}}}"#),
            ),
        ] {
            let fixture = layered(
                &format!("train: {{root: /d, batch: 8}}\n{primary}\n"),
                layer,
            );
            let composition = composed(&fixture, "config", &[]);
            assert!(composition.is_complete(), "{primary}");
            assert_eq!(json(&composition.root), expected, "{primary}");
        }
    }

    #[test]
    fn a_copied_value_keeps_its_source() {
        let fixture = layered("train: {root: /d}\nval: ${train}\n", "val: {n: 1}\n");
        let composition = composed(&fixture, "config", &[]);
        assert_eq!(
            supplied_by(&fixture, &composition, &["val", "root"]),
            ("conf/config.yaml".to_string(), Some(range(1, 14, 16)))
        );
        assert_eq!(
            supplied_by(&fixture, &composition, &["val", "n"]),
            ("conf/layer.yaml".to_string(), Some(range(0, 9, 10)))
        );
    }

    #[test]
    fn a_merge_onto_an_interpolation_that_is_not_resolved_hides_one_path() {
        for value in [
            "${my_resolver:1}",
            "${a.${name}}",
            "${loop}",
            "${val}",
            "${list}",
            "${hydra.run}",
        ] {
            let fixture = layered(
                &format!("val: {value}\nloop: ${{loop}}\nlist: [1]\nother: ${{val.x}}\nk: 1\n"),
                "val: {n: 1}\nother: {n: 1}\n",
            );
            let overrides = ["val.root=/x", "~val.root", "other.root=/x", "nope=2"];
            let composition = composed(&fixture, "config", &overrides);

            assert_eq!(
                unknown(&composition, &overrides),
                [
                    format!("'val' is not checked in the composed config: it merges onto '{value}', which hydrust does not resolve"),
                    "'other' is not checked in the composed config: it merges onto '${val.x}', which hydrust does not resolve".to_string(),
                ],
            );
            assert_eq!(
                composition.unknown[0].cause,
                Cause::Entry {
                    path: fixture.path("conf/layer.yaml"),
                    range: range(0, 0, 3),
                }
            );
            assert!(composition.is_mostly_known());
            assert_eq!(composition.errors.len(), 1, "{value}");
            assert_eq!(composition.errors[0].cause, Cause::Override(3));
            assert_eq!(
                json(&composition.known_root()),
                r#"{"val":"<other>","loop":"${loop}","list":[1],"other":"<other>","k":1,"nope":2}"#
            );
        }
    }

    #[test]
    fn a_delete_through_an_alias_of_a_hidden_value_is_not_an_error() {
        let fixture = layered("val: ${my_resolver:1}\nother: ${val}\n", "val: {n: 1}\n");
        let composition = composed(&fixture, "config", &["~other.root"]);
        assert_eq!(composition.errors, []);
        assert_eq!(composition.unknown.len(), 1);
        assert!(composition.is_mostly_known());
    }

    #[test]
    fn a_hidden_value_is_known_again_when_an_override_replaces_or_deletes_it() {
        let fixture = layered(
            "train: {batch: '${my_resolver:1}'}\n",
            "train: {batch: {n: 1}}\n",
        );
        for (item, expected) in [
            ("train.batch=x", r#"{"train":{"batch":"x"}}"#),
            ("train.batch=[1,2]", r#"{"train":{"batch":[1,2]}}"#),
            ("train=x", r#"{"train":"x"}"#),
            ("~train.batch", r#"{"train":{}}"#),
            ("~train", "{}"),
        ] {
            let composition = composed(&fixture, "config", &[item]);
            assert_eq!(composition.errors, [], "{item}");
            assert_eq!(composition.unknown, [], "{item}");
            assert_eq!(json(&composition.known_root()), expected, "{item}");
        }
        for item in ["train.batch={n: 2}", "train.batch.n=2", "train={k: 1}"] {
            let composition = composed(&fixture, "config", &[item]);
            assert_eq!(composition.unknown.len(), 1, "{item}");
        }
    }

    #[test]
    fn a_hidden_value_is_known_again_when_a_later_config_replaces_it() {
        for (value, unknown) in [("x", 0), ("[1]", 0), ("???", 1), ("{k: 1}", 1)] {
            let fixture = layered("", "val: {n: 1}\n");
            fixture.write(
                "conf/config.yaml",
                "defaults: [_self_, layer, last]\nval: ${my_resolver:1}\n",
            );
            fixture.write("conf/last.yaml", &format!("val: {value}\n"));
            let composition = composed(&fixture, "config", &[]);
            assert_eq!(composition.unknown.len(), unknown, "{value}");
        }
    }

    /// OmegaConf merges an override into the target of the interpolation only when the
    /// mapping of the override is above the interpolation.
    #[test]
    fn an_override_merges_onto_a_nested_interpolation() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "x: {c: 0, d: 1}\na: {b: \"${x}\"}\n");

        for merge in ["++a={b: {c: 1}}", "+a={b: {c: 1}}", "a={b: {c: 1}}"] {
            assert_eq!(
                config(&fixture, "config", &[merge, "a.b.d=2"]),
                r#"{"x":{"c":0,"d":1},"a":{"b":{"c":1,"d":2}}}"#,
                "{merge}"
            );
        }

        let rejected: [&[&str]; 6] = [
            &["a.b.d=2"],
            &["+a.b.d=2"],
            &["++a.b.c=1", "a.b.d=2"],
            &["++a.b={c: 1}", "a.b.d=2"],
            &["++a={b: 5}", "a.b.d=2"],
            &["++a={n: {c: 1}}", "a.n.d=2"],
        ];
        for overrides in rejected {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors.len(), 1, "{overrides:?}");
            assert!(composition.is_complete(), "{overrides:?}");
        }
    }

    #[test]
    fn a_delete_through_an_interpolation_deletes_from_its_target() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "train: {root: /d, batch: 8}\nval: ${train}\nr: ${my_resolver:1}\n",
        );

        assert_eq!(
            config(&fixture, "config", &["~val.root"]),
            r#"{"train":{"batch":8},"val":"${train}","r":"${my_resolver:1}"}"#
        );
        for overrides in [
            &["~val.nope"][..],
            &["~val.root=/x"],
            &["~val.root", "~train.root"],
        ] {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors.len(), 1, "{overrides:?}");
            assert!(composition.is_complete(), "{overrides:?}");
        }

        let overrides = ["~r.root", "nope=1"];
        let composition = composed(&fixture, "config", &overrides);
        assert_eq!(composition.errors, []);
        assert!(!composition.is_mostly_known());
        assert_eq!(
            unknown(&composition, &overrides),
            [
                "The composed config is not fully checked: the override '~r.root' goes through an interpolation that hydrust does not resolve"
            ]
        );
    }

    #[test]
    fn each_value_keeps_the_file_and_range_that_supplied_it() {
        let fixture = app();
        let composition = composed(&fixture, "config", &[]);
        let source = |path: &[&str]| supplied_by(&fixture, &composition, path);

        assert_eq!(
            source(&["db", "port"]),
            ("conf/config.yaml".to_string(), Some(range(5, 8, 9)))
        );
        assert_eq!(
            source(&["db", "host"]),
            ("conf/db/mysql.yaml".to_string(), Some(range(3, 6, 15)))
        );
        assert_eq!(
            source(&["db", "engine", "kind"]),
            (
                "conf/db/engine/innodb.yaml".to_string(),
                Some(range(0, 6, 12))
            )
        );
        // A list is replaced as a whole, with its items.
        assert_eq!(
            source(&["tags"]),
            ("conf/config.yaml".to_string(), Some(range(7, 6, 12)))
        );
        let tags = composition.get_path(&["tags"]).unwrap().items().unwrap();
        assert_eq!(
            supplier(&fixture, &composition, tags[1].source),
            ("conf/config.yaml".to_string(), Some(range(7, 10, 11)))
        );

        // The key of a scalar is where the winning value is written.
        let port = composition
            .get_path(&["db"])
            .unwrap()
            .entry("port")
            .unwrap();
        assert_eq!(
            supplier(&fixture, &composition, port.key_source),
            ("conf/config.yaml".to_string(), Some(range(5, 2, 6)))
        );
    }

    #[test]
    fn a_mapping_keeps_the_files_that_added_keys_to_it() {
        let fixture = app();
        let composition = composed(&fixture, "config", &[]);
        let sources = |path: &[&str]| -> Vec<String> {
            let mapping = composition.get_path(path).unwrap().mapping().unwrap();
            mapping
                .sources
                .iter()
                .map(|source| supplier(&fixture, &composition, *source).0)
                .collect()
        };

        // `db` is the package of `engine/innodb` and of `mysql`, and a key of the primary.
        assert_eq!(
            sources(&["db"]),
            [
                "conf/db/engine/innodb.yaml",
                "conf/db/mysql.yaml",
                "conf/config.yaml"
            ]
        );
        assert_eq!(
            sources(&["db", "pool"]),
            ["conf/db/mysql.yaml", "conf/config.yaml"]
        );
        assert_eq!(sources(&["db", "engine"]), ["conf/db/engine/innodb.yaml"]);
        let pool = composition.get_path(&["db", "pool"]).unwrap();
        assert_eq!(
            supplier(&fixture, &composition, pool.mapping().unwrap().sources[1]),
            ("conf/config.yaml".to_string(), Some(range(6, 8, 16)))
        );
    }

    #[test]
    fn key_overrides_set_add_force_and_delete_a_value() {
        let fixture = app();
        let all = [
            "db.port=7",
            "+db.user=root",
            "++db.host=remote",
            "++db.pool.idle=2",
            "+limits={cpu: 2, tags: [x, y]}",
            "++db.pool={max: 5}",
            "tags.0=z",
            "~server.tags",
            "name=null",
            "+name=other",
        ];

        let composition = composed(&fixture, "config", &all);

        assert_eq!(composition.errors, []);
        assert_eq!(
            json(&composition.root),
            concat!(
                r#"{"db":{"engine":{"kind":"innodb"},"port":7,"host":"remote","pool":{"max":5,"min":1,"idle":2},"user":"root"},"#,
                r#""server":{"name":"apache"},"name":"other","tags":["z","b"],"limits":{"cpu":2,"tags":["x","y"]}}"#
            )
        );
    }

    #[test]
    fn a_value_from_an_override_has_the_override_as_its_source() {
        let fixture = app();

        let composition = composed(
            &fixture,
            "config",
            &["db.port=7", "+limits={cpu: 2}", "++db.pool={max: 5}"],
        );

        let source = |path: &[&str]| composition.get_path(path).unwrap().source;
        assert_eq!(source(&["db", "port"]), Source::Override(0));
        assert_eq!(source(&["limits"]), Source::Override(1));
        assert_eq!(source(&["limits", "cpu"]), Source::Override(1));
        assert_eq!(source(&["db", "pool", "max"]), Source::Override(2));
        let db = composition.get_path(&["db"]).unwrap();
        assert_eq!(db.entry("port").unwrap().key_source, Source::Override(0));
        assert_eq!(composition.location(source(&["db", "port"])), None);
        // The mapping keeps its files, and the override that added keys to it.
        let pool = composition.get_path(&["db", "pool"]).unwrap();
        assert_eq!(
            pool.mapping().unwrap().sources.last(),
            Some(&Source::Override(2))
        );
        assert!(matches!(pool.source, Source::File { .. }));
        assert!(matches!(
            source(&["db", "pool", "min"]),
            Source::File { .. }
        ));
    }

    #[test]
    fn reports_a_delete_that_names_another_value() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "name: app\nquoted: \"3\"\nint: 3\noctal: 010\nfloat: 1e3\nyes: yes\n\"on\": on\nempty: \"\"\n",
        );

        for (text, written, value) in [
            ("~name=other", "other", "app"),
            ("~name='null'", "'null'", "app"),
            ("~name=", "''", "app"),
            ("~int=4", "4", "3"),
            ("~int='3'", "'3'", "3"),
            ("~int=3.5", "3.5", "3"),
            ("~quoted=3", "3", "'3'"),
            ("~octal=10", "10", "8"),
            ("~float=1001", "1001", "1e3"),
            ("~on=yes", "yes", "true"),
            ("~on=false", "false", "true"),
            ("~empty=x", "x", "''"),
        ] {
            let key = text[1..].split('=').next().unwrap();
            assert_eq!(
                errors(&fixture, "config", &[text]),
                [format!(
                    "Hydra rejects the override `{text}`: Could not delete `{key}={written}`: the value of this key is `{value}`. To delete the key, use `~{key}`"
                )]
            );
        }
        assert_eq!(
            errors(&fixture, "config", &["~name=other", "name=x"]).len(),
            1
        );
    }

    #[test]
    fn a_delete_that_names_the_same_value_deletes_the_key() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "name: app\nquoted: \"3\"\nint: 3\none: 1\noctal: 010\nfloat: 1e3\n\"on\": on\nempty: \"\"\n",
        );

        for text in [
            "~name",
            "~name=app",
            "~name='app'",
            "~name=null",
            "~quoted='3'",
            "~int=3",
            "~int=3.0",
            "~one=true",
            "~octal=8",
            "~float=1000",
            "~on=true",
            "~on=1",
            "~empty=",
            "~empty=''",
        ] {
            let composition = composed(&fixture, "config", &[text]);
            let key = text[1..].split('=').next().unwrap();
            assert_eq!(composition.errors, [], "{text}");
            assert_eq!(composition.get_path(&[key]), None, "{text}");
        }
    }

    /// Hydra rejects some of these. hydrust does not compare the values.
    #[test]
    fn a_delete_with_a_value_that_is_not_compared_is_not_reported() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "name: app\ninterpolated: ${name}\npartial: pre-${name}\nlist: [1, 2]\nmapping: {c: 0}\ncomma: a,b\nbackslash: 'a\\b'\nnot_a_number: .nan\n",
        );

        for text in [
            "~interpolated=app",
            "~partial=pre-app",
            "~name=${interpolated}",
            "~name=str(app)",
            "~name=[app]",
            "~name=app,other",
            "~list=[1,2]",
            "~list=[1]",
            "~mapping={c: 0}",
            "~mapping=1",
            "~comma=a\\,b",
            "~backslash=a\\\\b",
            "~backslash='a\\b'",
            "~not_a_number=nan",
        ] {
            assert_eq!(errors(&fixture, "config", &[text]), [""; 0], "{text}");
        }
    }
}
