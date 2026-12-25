//! The calls that the mappings of a document describe in the launches that load it.

use std::collections::BTreeSet;
use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{Position, Range};

use crate::compose::{
    ComposedKind, ComposedNode, Composition, OpenSet, PythonLocation, Resolution, Source,
    resolve_default, same_path,
};
use crate::context::{Context, load_project_file, parent_group};
use crate::ide::diagnostics::{OpenLaunches, composed_object, launch_label};
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;
use crate::yaml::{DefaultsList, HydraObject};

/// How many launches a label names.
const NAMED_LAUNCHES: usize = 3;

/// The composed launches that load a document.
pub(crate) struct DocumentCompositions {
    path: SystemPathBuf,
    open: OpenSet,
    launches: Vec<Launch>,
}

struct Launch {
    label: String,
    context: Context,
    composition: Arc<Composition>,
}

/// The call that a mapping of a document describes in one launch.
pub(crate) struct ComposedCall {
    /// The launch, as a command line.
    pub(crate) label: String,
    /// The call with its merged arguments. Its positions are made up.
    pub(crate) object: HydraObject,
    /// Whether the `_target_` is written in the mapping itself.
    pub(crate) has_own_target: bool,
}

impl DocumentCompositions {
    /// `None` if no known launch loads `doc`.
    pub(crate) fn find(
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &OpenSet,
        doc: Document,
    ) -> Option<Self> {
        let path = doc.path(db)?.to_path_buf();
        let project = load_project_file(db, python.workspace_root(db)).unwrap_or(None);
        let known = OpenLaunches {
            open,
            project: project.as_ref(),
        };
        let launches: Vec<Launch> = known
            .compositions(db, python, doc)
            .into_iter()
            .map(|(context, composition)| Launch {
                label: launch_label(&context),
                context,
                composition,
            })
            .collect();
        (!launches.is_empty()).then_some(Self {
            path,
            open: open.clone(),
            launches,
        })
    }

    /// The call that the mapping at `mapping` describes in each launch. A launch in which it
    /// has no `_target_`, or one that hydrust cannot read, gives none.
    pub(crate) fn calls(
        &self,
        db: &dyn ty_python_semantic::Db,
        mapping: Range,
    ) -> Vec<ComposedCall> {
        let mut calls = Vec::new();
        for launch in &self.launches {
            let composition = &launch.composition;
            let mut nodes = Vec::new();
            walk(&composition.root, &mut Vec::new(), &mut |path, node| {
                if let Some(merged) = node.mapping()
                    && let Some((target, _)) = merged.target()
                    && merged
                        .sources
                        .iter()
                        .any(|source| self.range_here(composition, *source) == Some(mapping))
                {
                    nodes.push((path.join("."), node, target.key_source));
                }
            });
            // A launch can load the document at two packages.
            let is_repeated = nodes.len() > 1;
            for (path, node, target_source) in nodes {
                let Some(object) = composed_object(db, composition, node) else {
                    continue;
                };
                if object.has_missing_target() || object.target.value.contains("${") {
                    continue;
                }
                let label = if is_repeated && !path.is_empty() {
                    format!("`{}` at `{path}`", launch.label)
                } else {
                    format!("`{}`", launch.label)
                };
                let has_own_target = self
                    .range_here(composition, target_source)
                    .is_some_and(|key| mapping.start <= key.start && key.end <= mapping.end);
                calls.push(ComposedCall {
                    label,
                    object,
                    has_own_target,
                });
            }
        }
        calls
    }

    /// Where each stored config that the defaults-list entry at `position` selects is defined.
    pub(crate) fn stored_definitions(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        defaults: &DefaultsList,
        position: Position,
    ) -> Vec<PythonLocation> {
        let contains = |range: Range| range.start <= position && position <= range.end;
        let Some(entry) = defaults.entries.iter().find(|entry| contains(entry.range)) else {
            return Vec::new();
        };
        let mut found: Vec<PythonLocation> = Vec::new();
        for Launch {
            context,
            composition,
            ..
        } in &self.launches
        {
            let search_path = context.resolve(db, python, &self.open);
            for id in composition.configs_at(&self.path) {
                let group = parent_group(&composition.config(id).config_path);
                let selected = resolve_default(db, &search_path, &self.open, group, entry)
                    .into_iter()
                    .filter(|resolved| contains(resolved.range));
                for config in selected.flat_map(|resolved| match resolved.resolution {
                    Resolution::Stored(config) => vec![config],
                    Resolution::MaybeStored(configs) => configs,
                    _ => Vec::new(),
                }) {
                    let definition = config.definition();
                    if !found.contains(definition) {
                        found.push(definition.clone());
                    }
                }
            }
        }
        found
    }

    /// The start and end of the mappings of the document that have a `_target_` in a launch.
    pub(crate) fn call_mappings(&self) -> BTreeSet<(Position, Position)> {
        let mut found = BTreeSet::new();
        for Launch { composition, .. } in &self.launches {
            walk(&composition.root, &mut Vec::new(), &mut |_, node| {
                if let Some(merged) = node.mapping()
                    && merged.target().is_some()
                {
                    let ranges = merged
                        .sources
                        .iter()
                        .filter_map(|source| self.range_here(composition, *source));
                    found.extend(ranges.map(|range| (range.start, range.end)));
                }
            });
        }
        found
    }

    /// The range of `source`, if it is in the document.
    fn range_here(&self, composition: &Composition, source: Source) -> Option<Range> {
        let (path, range) = composition.location(source)?;
        same_path(path, &self.path).then_some(range)
    }
}

/// Call `visit` with each node below `node`, and with its path.
fn walk<'a>(
    node: &'a ComposedNode,
    path: &mut Vec<String>,
    visit: &mut impl FnMut(&[String], &'a ComposedNode),
) {
    visit(path, node);
    match &node.kind {
        ComposedKind::Mapping(mapping) => {
            for entry in &mapping.entries {
                path.push(entry.key.clone());
                walk(&entry.value, path, visit);
                path.pop();
            }
        }
        ComposedKind::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(index.to_string());
                walk(item, path, visit);
                path.pop();
            }
        }
        ComposedKind::Scalar(_) | ComposedKind::Other => {}
    }
}

/// `results` with the equal ones as one, each with the launches that give it. The label is
/// `None` if all launches give the same result.
pub(crate) fn by_result<T: PartialEq>(results: Vec<(String, T)>) -> Vec<(Option<String>, T)> {
    let mut groups: Vec<(Vec<String>, T)> = Vec::new();
    for (label, result) in results {
        match groups.iter_mut().find(|(_, known)| *known == result) {
            Some((labels, _)) if labels.contains(&label) => {}
            Some((labels, _)) => labels.push(label),
            None => groups.push((vec![label], result)),
        }
    }
    let disagree = groups.len() > 1;
    groups
        .into_iter()
        .map(|(labels, result)| (disagree.then(|| joined(&labels)), result))
        .collect()
}

fn joined(labels: &[String]) -> String {
    let named = &labels[..labels.len().min(NAMED_LAUNCHES)];
    let mut text = named.join(", ");
    if labels.len() > named.len() {
        text.push_str(&format!(" and {} more", labels.len() - named.len()));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(given: &[(&str, u32)]) -> Vec<(Option<String>, u32)> {
        by_result(
            given
                .iter()
                .map(|(label, result)| (label.to_string(), *result))
                .collect(),
        )
    }

    #[test]
    fn launches_that_agree_are_not_named() {
        assert_eq!(results(&[("a", 1), ("b", 1)]), [(None, 1)]);
    }

    #[test]
    fn launches_that_disagree_are_named_with_their_result() {
        assert_eq!(
            results(&[("a", 1), ("b", 2), ("c", 1), ("a", 1)]),
            [(Some("a, c".to_string()), 1), (Some("b".to_string()), 2)]
        );
        assert_eq!(
            results(&[("a", 1), ("b", 1), ("c", 1), ("d", 1), ("e", 1), ("f", 2)])[0],
            (Some("a, b, c and 2 more".to_string()), 1)
        );
    }
}
