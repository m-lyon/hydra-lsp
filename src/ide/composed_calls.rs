//! The calls that the mappings of a document describe in the launches that load it.

use std::collections::BTreeSet;
use std::sync::Arc;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Position, Range};

use crate::compose::{
    Composition, Inclusion, Resolution, ResolvedSearchPath, compose, compose_with, resolve_default,
};
use crate::config::{
    ConfigDocument, ConfigId, Context, EditedOpen, EditorOpen, OpenSet, Source, parent_group,
    same_path,
};
use crate::database::HydraDatabase;
use crate::ide::composed_objects::composed_object;
use crate::ide::launches::{OpenLaunches, launch_label, loading};
use crate::ide::occurrences::declared_contexts;
use crate::launch::StoredConfig;
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;
use crate::yaml::{DefaultsList, HydraObject, LineEdit, contains};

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
    pub(crate) target_place: TargetPlace,
}

/// Where the `_target_` of a call is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetPlace {
    /// In the mapping itself.
    Here,
    /// On this zero-based line of another mapping.
    Elsewhere(SystemPathBuf, u32),
    Override(String),
    Unknown,
}

impl DocumentCompositions {
    /// The launches of the contexts of `doc`, or if it has none, of every launch that the workspace
    /// declares. `None` if none of them loads `doc`.
    pub(crate) fn find(
        db: &HydraDatabase,
        python: PythonConfig,
        open: &OpenSet,
        doc: Document,
    ) -> Option<Self> {
        let own = OpenLaunches::new(db, python, open).own_contexts(db, python, doc);
        let contexts = own.unwrap_or_else(|| declared_contexts(db, python, open));
        Self::of(db, open, doc, loading(db, python, doc.path(db)?, contexts))
    }

    /// [`Self::find`] with `edit` made in `doc`.
    pub(crate) fn find_edited(
        db: &HydraDatabase,
        python: PythonConfig,
        open: &OpenSet,
        doc: Document,
        edit: LineEdit,
    ) -> Option<Self> {
        let path = doc.path(db)?;
        let own = OpenLaunches::new(db, python, open).edited_contexts(db, python, doc, edit);
        let contexts = own.unwrap_or_else(|| declared_contexts(db, python, open));
        let edited = EditedOpen { open, doc, edit };
        let launches = contexts
            .into_iter()
            .filter(|context| compose(db, python, context).reads(path))
            .map(|context| {
                let composition = compose_with(db, python, &context, &edited);
                (context, Arc::new(composition))
            })
            .filter(|(_, composition)| composition.loads(path));
        Self::of(db, open, doc, launches.collect())
    }

    /// [`Self::find`] with only the launches that the open documents and the project file give.
    pub(crate) fn find_open(
        db: &HydraDatabase,
        python: PythonConfig,
        open: &OpenSet,
        doc: Document,
    ) -> Option<Self> {
        let launches = OpenLaunches::new(db, python, open).compositions(db, python, doc);
        Self::of(db, open, doc, launches)
    }

    fn of(
        db: &dyn ty_python_semantic::Db,
        open: &OpenSet,
        doc: Document,
        launches: Vec<(Context, Arc<Composition>)>,
    ) -> Option<Self> {
        let path = doc.path(db)?.to_path_buf();
        let launches: Vec<Launch> = launches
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

    pub(crate) fn path(&self) -> &SystemPath {
        &self.path
    }

    /// Each composed launch with its label.
    pub(crate) fn compositions(&self) -> Vec<(String, Arc<Composition>)> {
        let launches = self.launches.iter();
        launches
            .map(|launch| (launch.label.clone(), launch.composition.clone()))
            .collect()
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
            composition.root.walk(&mut Vec::new(), &mut |path, node| {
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
                if object.has_missing_target() || object.has_interpolated_target() {
                    continue;
                }
                let label = if is_repeated && !path.is_empty() {
                    format!("`{}` at `{path}`", launch.label)
                } else {
                    format!("`{}`", launch.label)
                };
                calls.push(ComposedCall {
                    label,
                    object,
                    target_place: self.target_place(launch, target_source, mapping),
                });
            }
        }
        calls
    }

    fn target_place(&self, launch: &Launch, target: Source, mapping: Range) -> TargetPlace {
        if let Source::Override(index) = target {
            let overrides = &launch.context.overrides;
            return overrides.get(index).map_or(TargetPlace::Unknown, |found| {
                TargetPlace::Override(found.to_string())
            });
        }
        let Some((path, key)) = launch.composition.location(target) else {
            return TargetPlace::Unknown;
        };
        if same_path(path, &self.path) && mapping.start <= key.start && key.end <= mapping.end {
            TargetPlace::Here
        } else {
            TargetPlace::Elsewhere(path.to_path_buf(), key.start.line)
        }
    }

    /// Where each config that the defaults-list entry at `position` selects is: a file, or the
    /// Python code of a stored config. Each launch has its label.
    pub(crate) fn default_locations(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        defaults: &DefaultsList,
        position: Position,
    ) -> Vec<(String, Vec<ConfigPlace>)> {
        let Some(entry) = defaults.entry_at(position) else {
            return Vec::new();
        };
        let mut launches = Vec::new();
        for Launch {
            label,
            context,
            composition,
        } in &self.launches
        {
            let mut found = Vec::new();
            let search_path = context.resolve(db, python, &self.open);
            for id in composition.configs_at(&self.path) {
                let group = parent_group(&composition.config(id).config_path);
                for resolved in resolve_default(db, &search_path, &self.open, group, entry) {
                    if !contains(resolved.range, position) {
                        continue;
                    }
                    match resolved.resolution {
                        Resolution::Found(file) => found.push(start_of(file.path)),
                        Resolution::Stored(config) => found.push(stored_place(&config)),
                        Resolution::MaybeStored(configs) => {
                            found.extend(configs.iter().map(|config| stored_place(config)));
                        }
                        Resolution::Opaque => {
                            let file =
                                search_path.find_config(db, &self.open, &resolved.config_path);
                            found.extend(file.map(|file| start_of(file.path)));
                        }
                        Resolution::Dynamic => {
                            found.extend(chosen_places(composition, id, entry.range));
                        }
                        Resolution::MissingOption | Resolution::UnknownGroup => {}
                    }
                }
            }
            launches.push((format!("`{label}`"), without_repeats(found)));
        }
        launches
    }

    /// The search path of each launch, for the defaults list of the document.
    pub(crate) fn defaults_roots(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
    ) -> Vec<DefaultsRoot> {
        let mut roots: Vec<DefaultsRoot> = Vec::new();
        for launch in &self.launches {
            let search_path = launch.context.resolve(db, python, &self.open);
            for id in launch.composition.configs_at(&self.path) {
                let group = parent_group(&launch.composition.config(id).config_path).to_string();
                roots.push(DefaultsRoot {
                    search_path: search_path.clone(),
                    group,
                });
            }
        }
        roots
    }

    /// The start and end of the mappings of the document that have a `_target_` in a launch.
    pub(crate) fn call_mappings(&self) -> BTreeSet<(Position, Position)> {
        let mut found = BTreeSet::new();
        for Launch { composition, .. } in &self.launches {
            composition.root.walk(&mut Vec::new(), &mut |_, node| {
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

/// A file to open, and the range to show in it.
pub(crate) type ConfigPlace = (SystemPathBuf, Range);

fn start_of(path: SystemPathBuf) -> ConfigPlace {
    (path, Range::default())
}

fn stored_place(config: &StoredConfig) -> ConfigPlace {
    let definition = config.definition();
    (definition.path.clone(), definition.range)
}

/// The configs that the launch loads for the defaults-list entry at `entry` of the config `id`.
fn chosen_places(
    composition: &Composition,
    id: ConfigId,
    entry: Range,
) -> impl Iterator<Item = ConfigPlace> {
    composition
        .configs
        .iter()
        .filter(move |config| {
            matches!(&config.included_by, Inclusion::Entry { config, entry: range, .. }
                if *config == id && *range == entry)
        })
        .map(|config| match (&config.stored, config.document) {
            (Some(stored), ConfigDocument::Python(_)) => stored_place(stored),
            _ => start_of(config.path.clone()),
        })
}

/// A search path that a defaults list can use.
pub(crate) struct DefaultsRoot {
    pub(crate) search_path: ResolvedSearchPath,
    /// The group of the config that has the defaults list.
    pub(crate) group: String,
}

/// The search paths of the defaults list of `doc` when no launch gives one. The root is then the
/// directory of the config, or one above it in the workspace.
pub(crate) fn roots_without_launch(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    doc: Document,
) -> Vec<DefaultsRoot> {
    let Some(path) = doc.path(db) else {
        return Vec::new();
    };
    let Some(directory) = path.parent() else {
        return Vec::new();
    };
    let workspace = python.workspace_root(db);
    let above = directory.ancestors().skip(1);
    let roots = std::iter::once(directory).chain(above.take_while(|it| it.starts_with(workspace)));
    roots
        .filter_map(|root| {
            let search_path = ResolvedSearchPath::from_directories([root.to_path_buf()]);
            let group = search_path.group_of(path)?;
            Some(DefaultsRoot { search_path, group })
        })
        .collect()
}

/// The files that the defaults-list entry at `position` of `doc` can select, when no launch
/// gives the search path.
pub(crate) fn default_files_without_launch(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    doc: Document,
    defaults: &DefaultsList,
    position: Position,
) -> Vec<ConfigPlace> {
    let Some(entry) = defaults.entry_at(position) else {
        return Vec::new();
    };
    let open = EditorOpen::new(db);
    let mut found = Vec::new();
    for DefaultsRoot { search_path, group } in roots_without_launch(db, python, doc) {
        for resolved in resolve_default(db, &search_path, &open, &group, entry) {
            if contains(resolved.range, position) && resolved.resolution != Resolution::Dynamic {
                let file = search_path.find_config(db, &open, &resolved.config_path);
                found.extend(file.map(|file| start_of(file.path)));
            }
        }
    }
    without_repeats(found)
}

pub(crate) fn without_repeats(places: Vec<ConfigPlace>) -> Vec<ConfigPlace> {
    let mut unique = Vec::new();
    for place in places {
        if !unique.contains(&place) {
            unique.push(place);
        }
    }
    unique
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
