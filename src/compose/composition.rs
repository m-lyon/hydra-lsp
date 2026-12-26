//! The config that Hydra builds for a launch

use std::borrow::Cow;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Position, Range};

use super::merge::{Classes, HYDRA_KEY, Merged, select_mut};
use super::order::{can_select_config, merge_order};
use super::search_path::ResolvedSearchPath;
use super::source::{ConfigDocument, EditorOpen, OpenDocuments, path_key, same_path};
use super::tree::{ComposedEntry, ComposedKind, ComposedNode, ConfigId, Source};
use super::unknown::{Unknown, UnknownKind};
use super::value::sweep_function;
use super::view::ConfigView;
use crate::context::config_store::StoredConfig;
use crate::context::{Context, Override, is_group_key};
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;
use crate::yaml::{ConfigNode, DEFAULTS_KEY, DefaultsList, HYDRA_KEYWORDS, TARGET_KEY};

/// One config that a launch loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedConfig {
    pub path: SystemPathBuf,
    pub document: ConfigDocument,
    pub stored: Option<Arc<StoredConfig>>,
    pub config_path: String,
    pub package: String,
    pub included_by: Inclusion,
    pub choice: Option<Cause>,
}

/// What makes a launch load a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inclusion {
    Primary,
    /// A defaults-list entry of the config `config`.
    Entry {
        config: ConfigId,
        range: Range,
        entry: Range,
    },
    Override(usize),
}

/// What causes a problem of a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    Primary,
    Entry { path: SystemPathBuf, range: Range },
    Override(usize),
}

/// A reason why Hydra rejects a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeError {
    pub cause: Cause,
    pub kind: ComposeErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideFix {
    pub key: String,
    pub absolute_group: Option<String>,
    pub global_header: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeErrorKind {
    OverrideWithoutDefault {
        key: String,
        selected_later: bool,
        fix: Option<OverrideFix>,
    },
    DeleteWithoutDefault {
        key: String,
        option: Option<String>,
    },
    InvalidGroupOverride {
        key: String,
    },
    DuplicateDefault {
        key: String,
    },
    ConfigNotFound {
        config_path: String,
        group_path: String,
        hint: Option<&'static str>,
    },
    ConfigNotParsed {
        path: SystemPathBuf,
        error: String,
    },
    OverrideBeforeDefault {
        key: String,
    },
    MissingChoice {
        key: String,
    },
    KeyNotFound {
        key: String,
    },
    KeyExists {
        key: String,
    },
    DeleteKeyNotFound {
        key: String,
    },
    DeleteOtherValue {
        key: String,
        written: String,
        value: String,
    },
    DuplicateSelf,
    /// The key is not a field of the dataclass that gives the type of its mapping.
    KeyNotInClass {
        key: String,
        class: String,
    },
    /// OmegaConf does not convert the value to the type of its dataclass field.
    ValueNotConverted {
        key: String,
        value: String,
        expected: String,
    },
    DeleteKeyOfClass {
        key: String,
        class: String,
    },
    /// The value is in a frozen dataclass.
    FrozenClass {
        key: String,
        class: String,
    },
    /// A file has the path of a stored config that has a defaults list.
    SchemaWithDefaults {
        config_path: String,
        call: String,
    },
}

impl ComposeError {
    /// The message of this error for a launch with `overrides`.
    pub fn message(&self, overrides: &[Override]) -> String {
        use ComposeErrorKind::*;
        let written = match &self.cause {
            Cause::Override(index) => overrides.get(*index),
            _ => None,
        };
        // The text of the override without its prefix: `db=mysql` for `+db=mysql`.
        let plain = written.map(|item| {
            let text = item.to_string();
            text.trim_start_matches(['+', '~']).to_string()
        });
        let reason = match &self.kind {
            OverrideWithoutDefault {
                key,
                selected_later: true,
                ..
            } => format!(
                "Could not override `{key}`: the entry that selects this config group is below the config that holds the `override` entry. Hydra reads a defaults list from its last entry, so the config with the `override` entry must be below"
            ),
            OverrideWithoutDefault { key, fix, .. } => {
                let mut reason = format!(
                    "Could not override `{key}`: no defaults list selects this config group"
                );
                if let Some(plain) = &plain {
                    reason.push_str(&format!(". To add the group, use `+{plain}`"));
                } else if let Some((_, package)) = key.split_once('@') {
                    reason.push_str(&format!(" at the package `{package}`"));
                }
                if let Some(fix) = fix {
                    let target = &fix.key;
                    reason.push_str(&match (&fix.absolute_group, fix.global_header) {
                        (Some(group), true) => format!(
                            ". A group with no leading `/` is read from the group of its own config; write `{group}` and put `# @package _global_` in this config to override `{target}`"
                        ),
                        (Some(group), false) => format!(
                            ". A group with no leading `/` is read from the group of its own config; write `{group}` to override `{target}`"
                        ),
                        (None, _) => format!(
                            ". An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `{target}`"
                        ),
                    });
                }
                reason
            }
            DeleteWithoutDefault { key, option } => match option {
                Some(option) => format!(
                    "Could not delete `{key}={option}`: no defaults list selects this option"
                ),
                None => {
                    format!("Could not delete `{key}`: no defaults list selects this config group")
                }
            },
            InvalidGroupOverride { key } => format!(
                "`{key}` is a config group. Use `{key}=<option>` to change its option, `+{key}=<option>` to add the group, or `~{key}` to remove it"
            ),
            DuplicateDefault { key } => {
                let mut reason =
                    format!("The defaults list selects the config group `{key}` more than once");
                match &plain {
                    Some(plain) => {
                        reason.push_str(&format!(". To change its option, use `{plain}`"));
                    }
                    None => reason.push_str(
                        ". To change its option, use an `override` entry, or give the second one another package",
                    ),
                }
                reason
            }
            ConfigNotFound {
                config_path,
                group_path,
                hint,
            } => {
                let reason = format!(
                    "Could not find the config `{config_path}`: the config group `{group_path}` has no such option"
                );
                match hint {
                    Some(hint) => format!("{reason}. {hint}"),
                    None => reason,
                }
            }
            ConfigNotParsed { path, error } => format!("Could not parse `{path}`: {error}"),
            OverrideBeforeDefault { key } => format!(
                "The `override` entry for `{key}` is above another entry of the defaults list. Put the `override` entries at the end of the list"
            ),
            MissingChoice { key } => {
                format!(
                    "No option is selected for `{key}`: add `{key}=<option>` to the runtime context"
                )
            }
            KeyNotFound { key } => {
                let mut reason = format!("Could not override `{key}`: the config has no such key");
                if let Some(plain) = &plain {
                    reason.push_str(&format!(". To add the key, use `+{plain}`"));
                }
                reason
            }
            KeyExists { key } => {
                let mut reason = format!("Could not add `{key}`: the config has this key");
                if let Some(plain) = &plain {
                    reason.push_str(&format!(
                        ". To change its value, use `{plain}`, or `++{plain}` to add or change"
                    ));
                }
                reason
            }
            DeleteKeyNotFound { key } => {
                format!("Could not delete `{key}`: the config has no such key")
            }
            DeleteOtherValue {
                key,
                written,
                value,
            } => format!(
                "Could not delete `{key}={written}`: the value of this key is `{value}`. To delete the key, use `~{key}`"
            ),
            DuplicateSelf => {
                "The defaults list has more than one `_self_` entry. Keep only one".to_string()
            }
            KeyNotInClass { key, class } => {
                format!("`{key}` is not in the structured config `{class}`")
            }
            ValueNotConverted {
                key,
                value,
                expected,
            } => {
                let name = match key.as_str() {
                    "" => "The config".to_string(),
                    key => format!("`{key}`"),
                };
                format!("{name} has the type `{expected}`, which does not accept {value}")
            }
            DeleteKeyOfClass { key, class } => {
                format!("Could not delete `{key}`: it is in the structured config `{class}`")
            }
            FrozenClass { key, class } => {
                format!("Could not change `{key}`: the structured config `{class}` is frozen")
            }
            SchemaWithDefaults { config_path, call } => format!(
                "The file `{config_path}` has the name of a config that {call} stores with a defaults list. Hydra accepts no defaults list there. Use another name for one of them"
            ),
        };
        match written {
            Some(item) => format!("Hydra rejects the override `{item}`: {reason}"),
            None => format!("Hydra rejects this runtime context: {reason}"),
        }
    }
}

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

impl ComposedConfig {
    /// The defaults list that Hydra reads for this config.
    pub(crate) fn defaults(&self, db: &dyn ruff_db::Db) -> Option<DefaultsList> {
        if let (Some(stored), ConfigDocument::Python(_)) = (&self.stored, self.document) {
            return stored.defaults.clone();
        }
        let parsed = self.document.parsed(db);
        parsed
            .result()
            .ok()
            .and_then(|parsed| parsed.defaults.clone())
    }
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
    let sweep = context
        .overrides
        .iter()
        .enumerate()
        .find_map(|(index, item)| {
            let function = sweep_function(item.value.as_deref()?)?;
            Some(NotComposed::SweepFunction {
                index,
                function: function.to_string(),
            })
        });
    if let Some(sweep) = sweep {
        return Composition::not_composed(sweep);
    }
    let Some(primary) = &context.primary_config else {
        return Composition::not_composed(NotComposed::NoPrimary);
    };
    if search_path.find_config(db, open, primary).is_none()
        && search_path.find_stored(primary).is_none()
    {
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
        let config = &order.configs[id.index()];
        let parsed = &order.parsed[id.index()];
        let tree = parsed.result().ok().and_then(|parsed| parsed.tree.as_ref());
        let start = match (&config.stored, config.document) {
            (Some(stored), ConfigDocument::Python(file)) => Source::Python {
                file,
                range: stored.definition().range,
            },
            _ => Source::File {
                config: *id,
                range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            },
        };
        let mut schema = config
            .stored
            .as_ref()
            .and_then(|stored| stored.node.clone());
        let mut node = match tree {
            _ if matches!(config.document, ConfigDocument::Python(_)) => {
                schema.take().expect("the content of a stored config")
            }
            Some(tree) => ComposedNode::from_config(tree, *id),
            None => ComposedNode::empty_mapping(start),
        };
        let cause = loaded_by(config, &order.configs);
        let Some(mapping) = node.mapping_mut() else {
            // Hydra rejects a config that is not a mapping.
            merged.unknown.push(Unknown {
                cause,
                kind: UnknownKind::NotAMapping {
                    config_path: config.config_path.clone(),
                },
            });
            continue;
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
        loaded_targets.extend(
            targets_of(&node)
                .iter()
                .map(|target| target.target.key_source),
        );
        add_python_files(db, &node, &mut python_files);
        merged.merge(node, cause);
    }

    let can_change = search_path.store().can_change();
    let mut errors = order.errors;
    let known_errors = errors.len();
    errors.extend(merged.take_errors());
    for index in order.config_overrides {
        let item = &context.overrides[index];
        let kind = merged.apply_override(item, index);
        let rejected = merged.take_errors();
        let path: Vec<&str> = item.key.split('.').collect();
        let can_have_group =
            is_group_key(&item.key) && search_path.store().can_have_group(&item.key);
        if !rejected.is_empty() && can_have_group && can_select_config(item) {
            merged.unknown.push(Unknown {
                cause: Cause::Override(index),
                kind: UnknownKind::ValueOrGroup {
                    path: path.iter().map(ToString::to_string).collect(),
                },
            });
            continue;
        }
        let can_be_valid = merged
            .unknown
            .iter()
            .any(|unknown| unknown.path().is_none())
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
pub(crate) mod test_support {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::compose::{ConfigSearchPath, SearchPathRoot, VersionBase};
    use crate::context::{EntryCode, EntryPoint};
    use crate::database::HydraDatabase;
    use crate::python::test_support::test_db;
    use crate::yaml::ConfigScalar;

    pub(crate) fn env(fixture: &Fixture) -> (HydraDatabase, PythonConfig) {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        (db, python)
    }

    /// The launch of `primary` in the root `conf` of `fixture`, with `overrides`.
    pub(crate) fn context(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Context {
        Context {
            primary_config: Some(primary.to_string()),
            search_path: ConfigSearchPath::new(vec![SearchPathRoot::Directory(
                fixture.path("conf"),
            )]),
            overrides: overrides
                .iter()
                .map(|text| Override::parse(text).unwrap())
                .collect(),
            base_directory: fixture.path("."),
            version_base: VersionBase::Current,
            unexpanded_wildcards: false,
            // Where a test has the code that stores its configs.
            entry: EntryPoint {
                path: fixture.path("app.py"),
                code: EntryCode::Main,
            },
        }
    }

    pub(crate) fn composed(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Composition {
        let (db, python) = env(fixture);
        let context = context(fixture, primary, overrides);
        Arc::unwrap_or_clone(compose(&db, python, &context))
    }

    /// `node` as JSON, with each scalar as the value OmegaConf loads, and the keys in
    /// their order.
    pub(crate) fn json(node: &ComposedNode) -> String {
        match &node.kind {
            ComposedKind::Scalar(scalar) => match scalar.config_value() {
                ConfigScalar::Null => "null".to_string(),
                ConfigScalar::Bool(value) => value.to_string(),
                ConfigScalar::Int(Some(value)) => value.to_string(),
                ConfigScalar::Int(None) | ConfigScalar::Float => {
                    let text = scalar.text.replace('_', "");
                    match text.trim_start_matches('+').parse::<f64>() {
                        Ok(value) if value.is_finite() => format!("{value:?}"),
                        _ => format!("\"{text}\""),
                    }
                }
                ConfigScalar::Str(text) => serde_json::to_string(text).unwrap(),
            },
            ComposedKind::Sequence(items) => {
                let items: Vec<String> = items.iter().map(json).collect();
                format!("[{}]", items.join(","))
            }
            ComposedKind::Mapping(mapping) => {
                let entries: Vec<String> = mapping
                    .entries
                    .iter()
                    .map(|entry| {
                        format!(
                            "{}:{}",
                            serde_json::to_string(&entry.key).unwrap(),
                            json(&entry.value)
                        )
                    })
                    .collect();
                format!("{{{}}}", entries.join(","))
            }
            ComposedKind::Other => "\"<other>\"".to_string(),
        }
    }
}
