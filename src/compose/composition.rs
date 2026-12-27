//! The config that Hydra builds for a launch

use std::borrow::Cow;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::Range;

use super::error::{Cause, ComposeError};
use super::loaded_config::{ComposedConfig, Inclusion};
use super::merge::{Classes, Merged};
use super::order::{can_select_config, merge_order};
use super::search_path::ResolvedSearchPath;
use super::unknown::{Unknown, UnknownKind};
use super::view::ConfigView;
use crate::config::{
    ComposedEntry, ComposedKind, ComposedNode, ConfigDocument, ConfigId, Context, EditorOpen,
    HYDRA_KEY, OpenDocuments, Override, Source, is_group_key, path_key, same_path, select_mut,
    sweep_function,
};
use crate::launch_code::ConfigStore;
use crate::python::environment::PythonConfig;
use crate::yaml::document::{Document, ParsedYaml};
use crate::yaml::{ConfigNode, DEFAULTS_KEY, HYDRA_KEYWORDS, TARGET_KEY};

/// Why a launch is not composed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotComposed {
    NoPrimary,
    PrimaryNotFound,
    SweepFunction { index: usize, function: String },
}

/// The config that Hydra builds for one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composition {
    pub root: ComposedNode,
    pub configs: Vec<ComposedConfig>,
    pub merge_order: Vec<ConfigId>,
    pub errors: Vec<ComposeError>,
    /// What hydrust does not know about the launch. Empty if it knows the whole config.
    pub unknown: Vec<Unknown>,
    pub not_composed: Option<NotComposed>,
    /// The `_target_` keys of every loaded config, also those that a later config or an
    /// override replaces or deletes.
    pub loaded_targets: Vec<Source>,
    /// The paths it looked for an open document at.
    pub read: Vec<String>,
    /// The Python files that supply values.
    python_files: Vec<(File, SystemPathBuf)>,
    /// Whether the search of the installed packages still runs. It can find a schema for a config
    /// file, which adds keys and converts values.
    pub can_change: bool,
}

/// A mapping of the composed config that has a `_target_` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedTarget<'a> {
    /// The keys from the root of the config to the mapping.
    pub path: Vec<&'a str>,
    /// The mapping: its entries are the merged arguments, each with its source.
    pub node: &'a ComposedNode,
    /// The `_target_` entry.
    pub target: &'a ComposedEntry,
}

impl Composition {
    fn not_composed(reason: NotComposed) -> Self {
        Self {
            root: empty_root(),
            configs: Vec::new(),
            merge_order: Vec::new(),
            errors: Vec::new(),
            unknown: Vec::new(),
            not_composed: Some(reason),
            loaded_targets: Vec::new(),
            read: Vec::new(),
            python_files: Vec::new(),
            can_change: false,
        }
    }

    /// The config `tree` of `doc`, the file `path`, with no other config.
    pub(crate) fn of_document(doc: Document, path: SystemPathBuf, tree: &ConfigNode) -> Self {
        let mut root = ComposedNode::from_config(tree, ConfigId(0));
        if let Some(mapping) = root.mapping_mut() {
            mapping.remove(DEFAULTS_KEY);
        }
        Self {
            root,
            configs: vec![ComposedConfig {
                path,
                document: ConfigDocument::Open(doc),
                stored: None,
                config_path: String::new(),
                package: String::new(),
                included_by: Inclusion::Primary,
                choice: None,
            }],
            not_composed: None,
            ..Self::not_composed(NotComposed::NoPrimary)
        }
    }

    /// Whether the launch needs a config that only the search of the installed packages can find.
    pub fn waits_for_packages(&self) -> bool {
        self.unknown
            .iter()
            .any(|unknown| unknown.kind == UnknownKind::NotSearched)
    }

    pub fn is_composed(&self) -> bool {
        self.not_composed.is_none()
    }

    pub fn is_complete(&self) -> bool {
        self.unknown.is_empty()
    }

    /// Whether every unknown part is the value at one path.
    pub fn is_mostly_known(&self) -> bool {
        self.unknown.iter().all(|unknown| unknown.path().is_some())
    }

    /// Whether the composed config can be checked: Hydra composes it, and hydrust knows all of it
    /// except the values at some paths.
    pub(crate) fn is_checked(&self) -> bool {
        self.is_composed() && self.is_mostly_known() && self.errors.is_empty()
    }

    /// The composed config, with [`ComposedKind::Other`] for each value that is not known.
    pub fn known_root(&self) -> Cow<'_, ComposedNode> {
        let mut root = Cow::Borrowed(&self.root);
        for path in self.unknown.iter().filter_map(Unknown::path) {
            // With an unknown `_args_` or `_target_`, nothing about the call is known.
            let path = match path.split_last() {
                Some((key, parent)) if HYDRA_KEYWORDS.contains(&key.as_str()) => parent,
                _ => path,
            };
            if let Some(node) = select_mut(root.to_mut(), path) {
                node.kind = ComposedKind::Other;
            }
        }
        if has_unread_keyword(&root) {
            hide_unread_keywords(root.to_mut());
        }
        root
    }

    pub(crate) fn view(&self) -> ConfigView<'_> {
        ConfigView {
            root: &self.root,
            unknown: &self.unknown,
        }
    }

    pub fn config(&self, id: ConfigId) -> &ComposedConfig {
        &self.configs[id.index()]
    }

    /// The primary config. `None` when the launch is not composed.
    pub fn primary(&self) -> Option<&ComposedConfig> {
        self.configs.first()
    }

    /// The file and range that `source` names. `None` for an override.
    pub fn location(&self, source: Source) -> Option<(&SystemPath, Range)> {
        match source {
            Source::File { config, range } => Some((self.config(config).path.as_path(), range)),
            Source::Python { file, range } => self
                .python_files
                .iter()
                .find(|(known, _)| *known == file)
                .map(|(_, path)| (path.as_path(), range)),
            Source::Override(_) => None,
        }
    }

    /// The text of the file `path`, if it supplies a part of the config.
    pub(crate) fn document_at(&self, path: &SystemPath) -> Option<ConfigDocument> {
        let config = self.configs_at(path).next();
        config.map(|id| self.config(id).document).or_else(|| {
            let mut files = self.python_files.iter();
            let (file, _) = files.find(|(_, known)| same_path(known, path))?;
            Some(ConfigDocument::Python(*file))
        })
    }

    /// The text of the file that `source` names.
    pub(crate) fn document_of(&self, source: Source) -> Option<ConfigDocument> {
        match source {
            Source::File { config, .. } => Some(self.config(config).document),
            Source::Python { file, .. } => Some(ConfigDocument::Python(file)),
            Source::Override(_) => None,
        }
    }

    /// The ids of the configs that the launch loads from the file `path`. A file that is
    /// loaded at two packages has two.
    pub fn configs_at<'a>(&'a self, path: &'a SystemPath) -> impl Iterator<Item = ConfigId> + 'a {
        self.configs
            .iter()
            .enumerate()
            .filter(move |(_, config)| same_path(&config.path, path))
            .map(|(index, _)| ConfigId(index as u32))
    }

    /// Whether the launch reads the file `path`: it loads it, or looked for it.
    pub fn reads(&self, path: &SystemPath) -> bool {
        let key = path_key(path.as_str(), cfg!(windows));
        self.loads(path) || self.read.binary_search(&key).is_ok()
    }

    /// The [`path_key`] of each file that the launch [reads](Self::reads).
    pub(crate) fn read_keys(&self) -> impl Iterator<Item = String> + '_ {
        let loaded = self
            .configs
            .iter()
            .map(|config| path_key(config.path.as_str(), cfg!(windows)));
        loaded.chain(self.read.iter().cloned())
    }

    /// Whether the launch loads the file `path`.
    pub fn loads(&self, path: &SystemPath) -> bool {
        self.configs_at(path).next().is_some()
    }

    /// The chain of what makes the launch load the config `id`: first what loads `id`,
    /// then what loads that config, up to the primary config.
    pub fn inclusion_chain(&self, id: ConfigId) -> Vec<&Inclusion> {
        let mut chain = Vec::new();
        let mut current = id;
        loop {
            let inclusion = &self.config(current).included_by;
            chain.push(inclusion);
            match inclusion {
                // A parent is loaded before its children, so the chain ends.
                Inclusion::Entry { config, .. } if *config < current => current = *config,
                _ => return chain,
            }
        }
    }

    /// The value at the end of `path`, a chain of mapping keys from the root.
    pub fn get_path(&self, path: &[&str]) -> Option<&ComposedNode> {
        self.root.get_path(path)
    }

    /// Every mapping of the composed config that has a `_target_` key, outermost first.
    pub fn targets(&self) -> Vec<ComposedTarget<'_>> {
        targets_of(&self.root)
    }
}

fn targets_of(root: &ComposedNode) -> Vec<ComposedTarget<'_>> {
    fn walk<'a>(
        node: &'a ComposedNode,
        path: &mut Vec<&'a str>,
        found: &mut Vec<ComposedTarget<'a>>,
    ) {
        match &node.kind {
            ComposedKind::Mapping(mapping) => {
                if let Some(target) = mapping.entry(TARGET_KEY) {
                    found.push(ComposedTarget {
                        path: path.clone(),
                        node,
                        target,
                    });
                }
                for entry in &mapping.entries {
                    path.push(&entry.key);
                    walk(&entry.value, path, found);
                    path.pop();
                }
            }
            ComposedKind::Sequence(items) => {
                for item in items {
                    walk(item, path, found);
                }
            }
            ComposedKind::Scalar(_) | ComposedKind::Other => {}
        }
    }
    let mut found = Vec::new();
    walk(root, &mut Vec::new(), &mut found);
    found
}

/// The root of a config before anything is merged into it. Its source is the start of
/// the primary config.
fn empty_root() -> ComposedNode {
    let mut root = ComposedNode::empty_mapping(Source::File {
        config: ConfigId(0),
        range: Range::default(),
    });
    if let Some(mapping) = root.mapping_mut() {
        mapping.sources.clear();
    }
    root
}

/// The key of [`composition`]: a launch. The open documents it reads are read through the
/// database.
#[salsa::interned(debug)]
struct ComposeKey<'db> {
    #[returns(ref)]
    context: Context,
}

/// Compose the launch `context`, with the documents open in the editor in place of their
/// files.
pub fn compose(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    context: &Context,
) -> Arc<Composition> {
    composition(db, python, ComposeKey::new(db, context.clone()))
}

#[salsa::tracked(returns(clone), lru = 256)]
fn composition<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: ComposeKey<'db>,
) -> Arc<Composition> {
    tracing::debug!("composition: executing (cache miss)");
    let context = key.context(db);
    let open = EditorOpen::new(db);
    let search_path = context.resolve(db, python, &open);
    let mut composition = compose_on(db, python, &search_path, &open, context);
    composition.read = open.into_read();
    Arc::new(composition)
}

/// Compose the launch `context` on its resolved search path.
fn compose_on(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    search_path: &ResolvedSearchPath,
    open: &dyn OpenDocuments,
    context: &Context,
) -> Composition {
    if let Some(sweep) = swept(&context.overrides) {
        return Composition::not_composed(sweep);
    }
    let Some(primary) = &context.primary_config else {
        return Composition::not_composed(NotComposed::NoPrimary);
    };
    if search_path.find(db, open, primary).is_none() {
        return Composition::not_composed(NotComposed::PrimaryNotFound);
    }

    let order = merge_order(
        db,
        search_path,
        open,
        primary,
        &context.overrides,
        context.unexpanded_wildcards,
    );
    let classes = Classes { db, python };
    let mut merged = Merged::new(empty_root(), order.unknown, &order.configs, classes);
    let mut loaded_targets = Vec::new();
    let mut python_files = Vec::new();
    for id in &order.order {
        let parsed = &order.parsed[id.index()];
        let Some((node, cause)) = placed_config(*id, &order.configs, parsed, &mut merged) else {
            continue;
        };
        loaded_targets.extend(
            targets_of(&node)
                .iter()
                .map(|target| target.target.key_source),
        );
        add_python_files(db, &node, &mut python_files);
        merged.merge(node, cause);
    }

    let store = search_path.store();
    let can_change = store.can_change();
    let mut errors = order.errors;
    let known_errors = errors.len();
    errors.extend(merged.take_errors());
    let overrides = order.config_overrides.into_iter();
    let overrides = overrides.map(|index| (index, &context.overrides[index]));
    errors.extend(apply_overrides(&mut merged, overrides, store));
    let Merged {
        root, mut unknown, ..
    } = merged;
    // A schema can have the key of an override.
    if can_change && errors.len() > known_errors {
        errors.truncate(known_errors);
        unknown.push(Unknown {
            cause: Cause::Primary,
            kind: UnknownKind::NotSearched,
        });
    }
    add_python_files(db, &root, &mut python_files);
    Composition {
        root,
        configs: order.configs,
        merge_order: order.order,
        errors,
        unknown,
        not_composed: None,
        loaded_targets,
        read: Vec::new(),
        python_files,
        can_change,
    }
}

/// The first override that calls a sweep function.
fn swept(overrides: &[Override]) -> Option<NotComposed> {
    overrides.iter().enumerate().find_map(|(index, item)| {
        let function = sweep_function(item.value.as_deref()?)?;
        Some(NotComposed::SweepFunction {
            index,
            function: function.to_string(),
        })
    })
}

/// The content of the config `id` of `configs` at its package, and what loads the config. A
/// stored config is the schema of its file. `None` if the content is not a mapping.
fn placed_config(
    id: ConfigId,
    configs: &[ComposedConfig],
    parsed: &ParsedYaml,
    merged: &mut Merged<'_>,
) -> Option<(ComposedNode, Cause)> {
    let config = &configs[id.index()];
    let stored = config.stored.as_ref();
    let mut schema = stored.and_then(|stored| stored.node.clone());
    let (start, mut node) = match (stored, config.document) {
        (Some(stored), ConfigDocument::Python(file)) => {
            let range = stored.definition().range;
            let node = schema.take().expect("the content of a stored config");
            (Source::Python { file, range }, node)
        }
        _ => {
            let start = Source::File {
                config: id,
                range: Range::default(),
            };
            let tree = parsed.result().ok().and_then(|parsed| parsed.tree.as_ref());
            let node = match tree {
                Some(tree) => ComposedNode::from_config(tree, id),
                None => ComposedNode::empty_mapping(start),
            };
            (start, node)
        }
    };
    let cause = loaded_by(config, configs);
    let Some(mapping) = node.mapping_mut() else {
        // Hydra rejects a config that is not a mapping.
        merged.unknown.push(Unknown {
            cause,
            kind: UnknownKind::NotAMapping {
                config_path: config.config_path.clone(),
            },
        });
        return None;
    };
    mapping.remove(DEFAULTS_KEY);
    // An empty part is an empty key, as in OmegaConf. Only the empty package has none.
    let package: Vec<&str> = if config.package.is_empty() {
        Vec::new()
    } else {
        config.package.split('.').collect()
    };
    if let Some(schema) = schema {
        if package.is_empty() {
            mapping.remove(HYDRA_KEY);
        }
        node = merged.onto_schema(schema, node, &package, cause.clone());
    }
    let mut node = node.at_package(&package, start);
    if let Some(mapping) = node.mapping_mut() {
        mapping.remove(HYDRA_KEY);
    }
    Some((node, cause))
}

/// Apply `overrides`, each with its index in the launch, and return what Hydra rejects.
fn apply_overrides<'a>(
    merged: &mut Merged<'_>,
    overrides: impl Iterator<Item = (usize, &'a Override)>,
    store: &ConfigStore,
) -> Vec<ComposeError> {
    let mut errors = Vec::new();
    for (index, item) in overrides {
        let kind = merged.apply_override(item, index);
        let rejected = merged.take_errors();
        let path: Vec<&str> = item.key.split('.').collect();
        let can_have_group = is_group_key(&item.key) && store.can_have_group(&item.key);
        if !rejected.is_empty() && can_have_group && can_select_config(item) {
            merged.unknown.push(Unknown {
                cause: Cause::Override(index),
                kind: UnknownKind::ValueOrGroup {
                    path: path.iter().map(ToString::to_string).collect(),
                },
            });
            continue;
        }
        let mut unknown = merged.unknown.iter();
        let can_be_valid = unknown.any(|unknown| unknown.path().is_none())
            || merged.is_hidden(&path)
            || can_have_group;
        match kind {
            Some(kind) if !can_be_valid => errors.push(ComposeError {
                cause: Cause::Override(index),
                kind,
            }),
            _ => errors.extend(rejected),
        }
    }
    errors
}

/// Whether hydrust cannot read a key such as `_target_` of the mapping `node`.
fn is_unread_call(node: &ComposedNode) -> bool {
    node.entries().iter().any(|entry| {
        HYDRA_KEYWORDS.contains(&entry.key.as_str())
            && entry.value.kind == ComposedKind::Other
            && entry.value.source.is_python()
    })
}

fn has_unread_keyword(node: &ComposedNode) -> bool {
    is_unread_call(node)
        || node
            .entries()
            .iter()
            .any(|entry| has_unread_keyword(&entry.value))
        || node
            .items()
            .is_some_and(|items| items.iter().any(has_unread_keyword))
}

fn hide_unread_keywords(node: &mut ComposedNode) {
    if is_unread_call(node) {
        node.kind = ComposedKind::Other;
    }
    match &mut node.kind {
        ComposedKind::Mapping(mapping) => mapping
            .entries
            .iter_mut()
            .for_each(|entry| hide_unread_keywords(&mut entry.value)),
        ComposedKind::Sequence(items) => items.iter_mut().for_each(hide_unread_keywords),
        ComposedKind::Scalar(_) | ComposedKind::Other => {}
    }
}

/// Add the Python files of the sources in `node` to `files`.
fn add_python_files(
    db: &dyn ruff_db::Db,
    node: &ComposedNode,
    files: &mut Vec<(File, SystemPathBuf)>,
) {
    let mut add = |source| {
        if let Source::Python { file, .. } = source
            && !files.iter().any(|(known, _)| *known == file)
            && let Some(path) = file.path(db).as_system_path()
        {
            files.push((file, path.to_path_buf()));
        }
    };
    add(node.source);
    match &node.kind {
        ComposedKind::Mapping(mapping) => {
            mapping.sources.iter().copied().for_each(&mut add);
            for entry in &mapping.entries {
                add(entry.key_source);
            }
            for entry in &mapping.entries {
                add_python_files(db, &entry.value, files);
            }
        }
        ComposedKind::Sequence(items) => {
            for item in items {
                add_python_files(db, item, files);
            }
        }
        ComposedKind::Scalar(_) | ComposedKind::Other => {}
    }
}

/// What makes the launch load `config`, one of `configs`.
fn loaded_by(config: &ComposedConfig, configs: &[ComposedConfig]) -> Cause {
    match &config.included_by {
        Inclusion::Primary => Cause::Primary,
        Inclusion::Entry { config, entry, .. } => Cause::Entry {
            path: configs[config.index()].path.clone(),
            range: *entry,
        },
        Inclusion::Override(index) => Cause::Override(*index),
    }
}

#[cfg(test)]
mod tests {
    //! The expected configs were checked against Hydra 1.3.2 (`hydra.compose`), with the key
    //! order that OmegaConf gives.

    use salsa::Setter;

    use super::*;
    use crate::compose::test_support::{
        Fixture, app, composed, context, env, errors, json, loaded_paths, range, supplier, unknown,
    };
    use crate::config::add_editor_document;

    #[test]
    fn the_hydra_package_adds_no_keys_and_causes_no_error() {
        let fixture = app();
        fixture.write(
            "conf/job.yaml",
            "defaults:\n  - db: postgres\n  - settings: dirs\n  - override hydra/job_logging: colorlog\n  - override /hydra/launcher: joblib\nhydra:\n  run:\n    dir: out\nname: job\n",
        );
        fixture.write(
            "conf/settings/dirs.yaml",
            "# @package hydra.sweep\ndir: multirun\n",
        );

        let composition = composed(
            &fixture,
            "job",
            &[
                "hydra.run.dir=elsewhere",
                "hydra/launcher=submitit",
                "+hydra.job.name=x",
                "~hydra.sweep",
                "hydra.missing.key=1",
            ],
        );

        assert_eq!(composition.errors, []);
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"port":5432},"name":"job"}"#
        );
        assert!(composition.is_complete());
    }

    #[test]
    fn an_interpolation_stays_as_text_and_makes_an_entry_opaque() {
        let fixture = app();
        fixture.write(
            "conf/dynamic.yaml",
            "defaults:\n  - db: mysql\n  - server: ${db}_server\n  - experiment/${name}\nurl: ${db.host}:${db.port}\n",
        );

        let composition = composed(&fixture, "dynamic", &["experiment=baseline"]);

        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
        assert_eq!(
            loaded_paths(&composition),
            ["db/engine/innodb", "db/mysql", "dynamic"]
        );
        assert_eq!(
            composition.get_path(&["url"]).map(json),
            Some(r#""${db.host}:${db.port}""#.to_string())
        );
    }

    #[test]
    fn a_sweep_function_makes_the_launch_not_analysable() {
        let fixture = app();
        for (text, function) in [
            ("db.port=range(1,5)", "range"),
            ("db=choice(mysql,postgres)", "choice"),
            ("db=glob(*)", "glob"),
        ] {
            let composition = composed(&fixture, "config", &["name=x", text]);

            assert_eq!(
                composition.not_composed,
                Some(NotComposed::SweepFunction {
                    index: 1,
                    function: function.to_string()
                }),
                "{text}"
            );
            assert_eq!(composition.errors, []);
            assert!(composition.configs.is_empty());
            assert_eq!(json(&composition.root), "{}");
        }
    }

    #[test]
    fn a_launch_with_no_primary_config_is_not_composed() {
        let fixture = app();
        let (db, python) = env(&fixture);
        let mut launch = context(&fixture, "absent", &[]);

        assert_eq!(
            compose(&db, python, &launch).not_composed,
            Some(NotComposed::PrimaryNotFound)
        );
        launch.primary_config = None;
        assert_eq!(
            compose(&db, python, &launch).not_composed,
            Some(NotComposed::NoPrimary)
        );
    }

    #[test]
    fn reports_the_other_launches_that_hydra_rejects() {
        let fixture = app();
        fixture.write("conf/required.yaml", "defaults:\n  - db: ???\n");

        assert_eq!(
            errors(&fixture, "config", &["~experiment"]),
            [
                "Hydra rejects the override `~experiment`: Could not delete `experiment`: no defaults list selects this config group"
            ]
        );
        assert_eq!(
            errors(&fixture, "config", &["~db=postgres"]),
            [
                "Hydra rejects the override `~db=postgres`: Could not delete `db=postgres`: no defaults list selects this option"
            ]
        );
        assert_eq!(
            errors(&fixture, "required", &[]),
            [
                "Hydra rejects this runtime context: No option is selected for `db`: add `db=<option>` to the runtime context"
            ]
        );
        assert_eq!(
            composed(&fixture, "required", &[]).errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/required.yaml"),
                range: range(1, 4, 11),
            }
        );
        assert_eq!(errors(&fixture, "required", &["db=postgres"]), [""; 0]);
        // The skipped override can select the option.
        let (db, python) = env(&fixture);
        let mut skipped = context(&fixture, "required", &["db=*"]);
        skipped.unexpanded_wildcards = true;
        let composition = compose(&db, python, &skipped);
        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
        fixture.write(
            "conf/order.yaml",
            "defaults:\n  - override db: postgres\n  - db: mysql\n  - _self_\n",
        );
        assert_eq!(
            errors(&fixture, "order", &[]),
            [
                "Hydra rejects this runtime context: The `override` entry for `db` is above another entry of the defaults list. Put the `override` entries at the end of the list"
            ]
        );
        assert_eq!(
            composed(&fixture, "order", &[]).errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/order.yaml"),
                range: range(1, 4, 25),
            }
        );
        assert_eq!(
            errors(
                &fixture,
                "config",
                &[
                    "db.prot=7",
                    "name.first=x",
                    "+name=other",
                    "~db.user",
                    "~name=null"
                ]
            ),
            [
                "Hydra rejects the override `db.prot=7`: Could not override `db.prot`: the config has no such key. To add the key, use `+db.prot=7`",
                "Hydra rejects the override `name.first=x`: Could not override `name.first`: the config has no such key. To add the key, use `+name.first=x`",
                "Hydra rejects the override `+name=other`: Could not add `name`: the config has this key. To change its value, use `name=other`, or `++name=other` to add or change",
                "Hydra rejects the override `~db.user`: Could not delete `db.user`: the config has no such key",
            ]
        );
    }

    #[test]
    fn stays_silent_where_hydra_accepts_the_launch() {
        let fixture = app();
        fixture.write(
            "conf/optional.yaml",
            "defaults:\n  - optional db: oracle\n  - db@backup: mysql\n",
        );
        let launches: [(&str, &[&str]); 7] = [
            ("config", &[]),
            (
                "config",
                &["db=postgres", "server=nginx", "+experiment=baseline"],
            ),
            // An optional entry with no file still takes an override.
            ("optional", &["db=postgres", "db@backup=postgres"]),
            ("optional", &["~db", "~db@backup=mysql"]),
            (
                "config",
                &["+db.user=root", "++name=x", "++new.key=1", "~tags"],
            ),
            // A mapping and a list are merged in with `+`, also when the key is there.
            ("config", &["+db.pool={idle: 1}", "+tags=[c]"]),
            ("config", &["db.port=null", "+db.port=9"]),
        ];
        for (primary, overrides) in launches {
            assert_eq!(
                errors(&fixture, primary, overrides),
                [""; 0],
                "{overrides:?}"
            );
        }
    }

    #[test]
    fn stays_silent_when_a_root_has_no_known_directory() {
        use crate::config::SearchPathRoot;

        let fixture = app();
        let (db, python) = env(&fixture);
        let mut launch = context(
            &fixture,
            "config",
            &[
                "experiment=baseline",
                "db=oracle",
                "~cache",
                "missing.key=1",
            ],
        );
        launch
            .search_path
            .push(SearchPathRoot::parse("pkg://not_installed.conf"));

        let composition = compose(&db, python, &launch);

        assert_eq!(composition.errors, []);
        assert_eq!(
            unknown(&composition, &[]),
            [
                "The composed config is not fully checked: hydrust does not find the search path root 'pkg://not_installed.conf'"
            ]
        );
    }

    #[test]
    fn a_target_has_its_merged_arguments_and_where_each_came_from() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - model: resnet\n  - _self_\nmodel:\n  depth: 50\n  layers:\n    - _target_: pkg.Layer\n",
        );
        fixture.write(
            "conf/model/resnet.yaml",
            "_target_: pkg.ResNet\nwidth: 64\n",
        );

        let composition = composed(&fixture, "config", &["+model.dropout=0.1"]);

        let targets = composition.targets();
        let paths: Vec<String> = targets.iter().map(|target| target.path.join(".")).collect();
        assert_eq!(paths, ["model", "model.layers"]);
        let model = &targets[0];
        assert_eq!(model.target.value.scalar().unwrap().text, "pkg.ResNet");
        let arguments: Vec<(&str, String)> = model
            .node
            .entries()
            .iter()
            .map(|entry| {
                (
                    entry.key.as_str(),
                    supplier(&fixture, &composition, entry.value.source).0,
                )
            })
            .collect();
        assert_eq!(
            arguments,
            [
                ("_target_", "conf/model/resnet.yaml".to_string()),
                ("width", "conf/model/resnet.yaml".to_string()),
                ("depth", "conf/config.yaml".to_string()),
                ("layers", "conf/config.yaml".to_string()),
                ("dropout", "override 0".to_string()),
            ]
        );
        assert_eq!(
            supplier(&fixture, &composition, model.target.key_source),
            ("conf/model/resnet.yaml".to_string(), Some(range(0, 0, 8)))
        );

        // The entry that brings in the file of the target.
        let resnet = model.target.value.source.config().unwrap();
        assert_eq!(
            composition.inclusion_chain(resnet),
            [
                &Inclusion::Entry {
                    config: composition.merge_order[1],
                    range: range(1, 11, 17),
                    entry: range(1, 4, 17),
                },
                &Inclusion::Primary
            ]
        );
        assert!(composition.loads(&fixture.path("conf/model/resnet.yaml")));
        assert!(!composition.loads(&fixture.path("conf/model/vit.yaml")));
        assert_eq!(
            composition
                .primary()
                .map(|config| config.config_path.as_str()),
            Some("config")
        );
    }

    #[test]
    fn the_composition_is_cached_and_follows_the_files_the_launch_reaches() {
        let fixture = app();
        let (mut db, python) = env(&fixture);
        let launch = context(&fixture, "config", &[]);
        let port = |composition: &Composition| composition.get_path(&["db", "host"]).map(json);

        let first = compose(&db, python, &launch);
        assert!(Arc::ptr_eq(&first, &compose(&db, python, &launch)));
        assert_eq!(port(&first), Some(r#""localhost""#.to_string()));

        // A file that the launch does not reach: the cached composition stays.
        let unreached = fixture.write("conf/db/postgres.yaml", "port: 1\n");
        File::sync_path(&mut db, &unreached);
        let created = fixture.write("conf/other/new.yaml", "a: 1\n");
        File::sync_path(&mut db, &created);
        assert!(Arc::ptr_eq(&first, &compose(&db, python, &launch)));

        // A file that the launch reaches.
        let reached = fixture.write("conf/db/mysql.yaml", "host: remote\n");
        File::sync_path(&mut db, &reached);
        let second = compose(&db, python, &launch);
        assert_eq!(port(&second), Some(r#""remote""#.to_string()));
        assert_eq!(
            loaded_paths(&second),
            ["db/mysql", "server/apache", "config"]
        );

        // A file that the launch looks for and that was not there.
        let optional = fixture.write(
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - optional cache: redis\n",
        );
        File::sync_path(&mut db, &optional);
        let third = compose(&db, python, &launch);
        assert_eq!(loaded_paths(&third), ["db/mysql", "config"]);
        let cache = fixture.write("conf/cache/redis.yaml", "ttl: 60\n");
        File::sync_path(&mut db, &cache);
        assert_eq!(
            loaded_paths(&compose(&db, python, &launch)),
            ["db/mysql", "cache/redis", "config"]
        );
    }

    #[test]
    fn an_open_document_wins_over_the_file_on_disk() {
        let fixture = app();
        let (mut db, python) = env(&fixture);
        let launch = context(&fixture, "config", &[]);
        let host = |composition: &Composition| composition.get_path(&["db", "host"]).map(json);
        let buffer = Document::new(
            &db,
            "host: buffer\n".to_string(),
            1,
            Some(fixture.path("conf/db/mysql.yaml")),
        );
        // Open, and not on disk.
        let unsaved = Document::new(
            &db,
            "name: unsaved\n".to_string(),
            1,
            Some(fixture.path("conf/server/lighttpd.yaml")),
        );

        let on_disk = compose(&db, python, &launch);
        assert_eq!(host(&on_disk), Some(r#""localhost""#.to_string()));
        add_editor_document(&mut db, buffer);
        add_editor_document(&mut db, unsaved);
        let with_buffer = compose(&db, python, &launch);
        assert_eq!(host(&with_buffer), Some(r#""buffer""#.to_string()));
        let mysql = with_buffer
            .configs
            .iter()
            .find(|config| config.config_path == "db/mysql")
            .unwrap();
        assert_eq!(mysql.document, crate::config::ConfigDocument::Open(buffer));

        let lighttpd = context(&fixture, "config", &["server=lighttpd"]);
        let composition = compose(&db, python, &lighttpd);
        assert_eq!(composition.errors, []);
        assert_eq!(
            composition.get_path(&["server", "name"]).map(json),
            Some(r#""unsaved""#.to_string())
        );

        // An edit of the buffer is a new composition. An edit of a buffer that the launch
        // does not read is not.
        buffer.set_text(&mut db).to("host: edited\n".to_string());
        let edited = compose(&db, python, &launch);
        assert_eq!(host(&edited), Some(r#""edited""#.to_string()));
        unsaved.set_text(&mut db).to("name: changed\n".to_string());
        assert!(Arc::ptr_eq(&edited, &compose(&db, python, &launch)));
    }
}
