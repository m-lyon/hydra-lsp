//! The config that Hydra builds for a launch: the configs of the defaults lists, merged
//! in Hydra's order, with the overrides applied. Each node records what supplied it.

use std::sync::Arc;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Position, Range};

use super::order::{is_hydra_key, merge_order};
use super::search_path::ResolvedSearchPath;
use super::source::{ConfigDocument, OpenDocuments, OpenSet, same_path};
use super::tree::{ComposedEntry, ComposedKind, ComposedNode, ConfigId, Source};
use super::value::{parse_value, sweep_function};
use crate::context::{Context, Override, OverrideKind};
use crate::python::environment::PythonConfig;
use crate::yaml::{DEFAULTS_KEY, TARGET_KEY};

/// The key of Hydra's own config. Its content comes from `pkg://hydra.conf`, plugins and
/// `ConfigStore`, which hydrust does not read, and Hydra takes it out of the job config.
const HYDRA_KEY: &str = "hydra";

/// One config that a launch loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedConfig {
    pub path: SystemPathBuf,
    pub document: ConfigDocument,
    /// The path of the config from the root of the search path, such as `db/mysql`.
    pub config_path: String,
    /// The package the config is placed at, such as `db` or `backup.db`. Empty for the
    /// root.
    pub package: String,
    pub included_by: Inclusion,
    /// What selected this option, when it is not the option the entry writes: an
    /// override of the command line, or an `override` entry of a defaults list.
    pub choice: Option<Cause>,
}

/// What makes a launch load a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inclusion {
    Primary,
    /// A defaults-list entry of the config `config`.
    Entry {
        config: ConfigId,
        /// The text that names the config: the option of a group entry, or the path of
        /// a config entry.
        range: Range,
        /// The whole entry.
        entry: Range,
    },
    /// The `+group=option` override at this index of `Context::overrides`.
    Override(usize),
}

/// What causes a problem of a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// The choice of the primary config.
    Primary,
    /// The defaults-list entry at `range` of the file `path`.
    Entry { path: SystemPathBuf, range: Range },
    /// The override at this index of `Context::overrides`.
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
    /// `group=option` or an `override group: option` entry, and no defaults list
    /// selects the group at that package.
    ///
    /// `selected_later` is set when a defaults list does select it, in an entry that
    /// Hydra reads after the `override` entry: one that is below the config of the
    /// `override` entry in the list.
    ///
    /// `fix` is the change to an `override` entry that makes it name a group that the
    /// launch has actually selected.
    OverrideWithoutDefault {
        key: String,
        selected_later: bool,
        fix: Option<OverrideFix>,
    },
    /// `~group` or `~group=option`, and no defaults list selects it.
    DeleteWithoutDefault { key: String, option: Option<String> },
    /// Two defaults select one group at one package: two entries, or an entry and
    /// `+group=option`.
    DuplicateDefault { key: String },
    /// An override selects an option that its config group does not have.
    ConfigNotFound {
        config_path: String,
        group_path: String,
        hint: Option<&'static str>,
    },
    /// An `override` entry is above an entry that is not one.
    OverrideBeforeDefault { key: String },
    /// `group: ???`, and no override selects an option.
    MissingChoice { key: String },
    /// `key=value`, and the config has no such key.
    KeyNotFound { key: String },
    /// `+key=value`, and the config has the key.
    KeyExists { key: String },
    /// `~key`, and the config has no such key.
    DeleteKeyNotFound { key: String },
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
            OverrideBeforeDefault { key } => format!(
                "The `override` entry for `{key}` is above another entry of the defaults list. Put the `override` entries at the end of the list"
            ),
            MissingChoice { key } => {
                format!("No option is selected for `{key}`: add `{key}=<option>` to the launch")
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
        };
        match written {
            Some(item) => format!("Hydra rejects the override `{item}`: {reason}"),
            None => format!("Hydra rejects this launch: {reason}"),
        }
    }
}

/// Why a launch is not composed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotComposed {
    /// The launch names no primary config.
    NoPrimary,
    /// No root of the search path has the primary config.
    PrimaryNotFound,
    /// The override at `index` calls a sweep function, such as `range()`. It gives one
    /// launch for each value, and hydrust does not list them.
    SweepFunction { index: usize, function: String },
}

/// The config that Hydra builds for one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composition {
    /// The composed config: a mapping. Empty when the launch is not composed.
    pub root: ComposedNode,
    /// Every config the launch loads. The primary config is first.
    pub configs: Vec<ComposedConfig>,
    /// The configs in the order Hydra merges them: a later one wins.
    pub merge_order: Vec<ConfigId>,
    /// The reasons why Hydra rejects the launch. With an error, `root` is what hydrust
    /// could build, and Hydra builds nothing.
    pub errors: Vec<ComposeError>,
    /// Whether hydrust read every part of the launch. It is `false` when a part is
    /// opaque: a search path root with no known directory, a config that `ConfigStore`
    /// can supply, a config that does not parse, or a defaults-list entry with an
    /// interpolation. Then a key that is absent from `root` can still be in the config
    /// Hydra builds.
    pub complete: bool,
    /// Why the launch is not composed. `None` when it is.
    pub not_composed: Option<NotComposed>,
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
    fn not_composed(reason: NotComposed, complete: bool) -> Self {
        Self {
            root: empty_root(),
            configs: Vec::new(),
            merge_order: Vec::new(),
            errors: Vec::new(),
            complete,
            not_composed: Some(reason),
        }
    }

    pub fn is_composed(&self) -> bool {
        self.not_composed.is_none()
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
        walk(&self.root, &mut Vec::new(), &mut found);
        found
    }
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

/// The key of [`composition`]: a launch, among the documents that are open.
#[salsa::interned(debug)]
struct ComposeKey<'db> {
    #[returns(ref)]
    context: Context,
    #[returns(ref)]
    open: OpenSet,
}

/// Compose the launch `context`: the config Hydra builds for it, and the reasons why
/// Hydra rejects it.
///
/// The result is cached for the launch and the set of open documents. It is computed
/// again only after a file that the launch reads changes: a config it loads, a
/// directory it looks in, or the Python module of a `pkg://` root.
pub fn compose(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &OpenSet,
    context: &Context,
) -> Arc<Composition> {
    composition(
        db,
        python,
        ComposeKey::new(db, context.clone(), open.clone()),
    )
}

#[salsa::tracked(returns(clone), lru = 256)]
fn composition<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: ComposeKey<'db>,
) -> Arc<Composition> {
    tracing::debug!("composition: executing (cache miss)");
    let context = key.context(db);
    let open = key.open(db);
    let search_path = context.resolve(db, python, open);
    Arc::new(compose_on(db, &search_path, open, context))
}

/// Compose the launch `context` on its resolved search path.
fn compose_on(
    db: &dyn ruff_db::Db,
    search_path: &ResolvedSearchPath,
    open: &dyn OpenDocuments,
    context: &Context,
) -> Composition {
    let complete = search_path.is_complete();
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
        return Composition::not_composed(sweep, complete);
    }
    let Some(primary) = &context.primary_config else {
        return Composition::not_composed(NotComposed::NoPrimary, complete);
    };
    if search_path.find_config(db, open, primary).is_none() {
        return Composition::not_composed(NotComposed::PrimaryNotFound, complete);
    }

    let mut merged = merge_order(
        db,
        search_path,
        open,
        primary,
        &context.overrides,
        context.unexpanded_wildcards,
    );
    let mut root = empty_root();
    for id in &merged.order {
        let config = &merged.configs[id.index()];
        let parsed = &merged.parsed[id.index()];
        let tree = parsed.result().ok().and_then(|parsed| parsed.tree.as_ref());
        let start = Source::File {
            config: *id,
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        };
        let mut node = match tree {
            Some(tree) => ComposedNode::from_config(tree, *id),
            None => ComposedNode::empty_mapping(start),
        };
        let Some(mapping) = node.mapping_mut() else {
            // Hydra rejects a config that is not a mapping.
            merged.complete = false;
            continue;
        };
        mapping.remove(DEFAULTS_KEY);
        // An empty part is an empty key, as in OmegaConf. Only the empty package has none.
        let package: Vec<&str> = if config.package.is_empty() {
            Vec::new()
        } else {
            config.package.split('.').collect()
        };
        root.merge(node.at_package(&package, start));
    }
    if let Some(mapping) = root.mapping_mut() {
        mapping.remove(HYDRA_KEY);
    }

    let mut errors = merged.errors;
    for index in merged.config_overrides {
        let item = &context.overrides[index];
        if let Some(kind) = apply_override(&mut root, item, index)
            && merged.complete
        {
            errors.push(ComposeError {
                cause: Cause::Override(index),
                kind,
            });
        }
    }
    Composition {
        root,
        configs: merged.configs,
        merge_order: merged.order,
        errors,
        complete: merged.complete,
        not_composed: None,
    }
}

/// Apply the `key=value` override `item` to `root`, as Hydra does. The value is set also
/// when Hydra rejects the override; the reason is returned.
fn apply_override(
    root: &mut ComposedNode,
    item: &Override,
    index: usize,
) -> Option<ComposeErrorKind> {
    let key = item.key.clone();
    if is_hydra_key(&key) || key.contains(['[', ']', '/']) {
        return None;
    }
    let source = Source::Override(index);
    let path: Vec<&str> = item.key.split('.').collect();
    let (last, parents) = path.split_last()?;
    if path.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    // What OmegaConf's `select` gives: a `null` counts as absent.
    let existing = select(root, &path);
    let exists = existing.is_some_and(|node| !node.is_null());
    let has_key = existing.is_some();

    if item.kind == OverrideKind::Delete {
        if !exists {
            return Some(ComposeErrorKind::DeleteKeyNotFound { key });
        }
        if let Some(parent) = select_mut(root, parents) {
            match &mut parent.kind {
                ComposedKind::Mapping(mapping) => {
                    mapping.remove(last);
                }
                ComposedKind::Sequence(items) => {
                    if let Some(position) = last.parse().ok().filter(|index| *index < items.len()) {
                        items.remove(position);
                    }
                }
                _ => {}
            }
        }
        return None;
    }

    let value = parse_value(item.value.as_deref().unwrap_or_default(), source);
    let is_container = matches!(
        value.kind,
        ComposedKind::Mapping(_) | ComposedKind::Sequence(_)
    );
    let rejected = match item.kind {
        OverrideKind::Change if !has_key => Some(ComposeErrorKind::KeyNotFound { key }),
        OverrideKind::Add if exists && !is_container => Some(ComposeErrorKind::KeyExists { key }),
        _ => None,
    };
    set(root, &path, value, source);
    rejected
}

/// The node at `path`, through mapping keys and list indexes.
fn select<'a>(root: &'a ComposedNode, path: &[&str]) -> Option<&'a ComposedNode> {
    path.iter().try_fold(root, |node, key| match &node.kind {
        ComposedKind::Mapping(mapping) => mapping.entry(key).map(|entry| &entry.value),
        ComposedKind::Sequence(items) => items.get(key.parse::<usize>().ok()?),
        _ => None,
    })
}

fn select_mut<'a>(root: &'a mut ComposedNode, path: &[&str]) -> Option<&'a mut ComposedNode> {
    path.iter()
        .try_fold(root, |node, key| match &mut node.kind {
            ComposedKind::Mapping(mapping) => mapping.entry_mut(key).map(|entry| &mut entry.value),
            ComposedKind::Sequence(items) => items.get_mut(key.parse::<usize>().ok()?),
            _ => None,
        })
}

/// Set the node at `path` to `value`, as `OmegaConf.update(merge=True)` does: a mapping
/// merges into a mapping, any other value replaces what is there, and a parent that is
/// not a container becomes a mapping.
fn set(root: &mut ComposedNode, path: &[&str], value: ComposedNode, source: Source) {
    let Some((key, rest)) = path.split_first() else {
        root.merge(value);
        return;
    };
    if let ComposedKind::Sequence(items) = &mut root.kind {
        if let Some(item) = key
            .parse::<usize>()
            .ok()
            .and_then(|index| items.get_mut(index))
        {
            set(item, rest, value, source);
        }
        return;
    }
    if root.mapping().is_none() {
        *root = ComposedNode::empty_mapping(source);
    }
    let mapping = root.mapping_mut().expect("a mapping");
    if mapping.entry(key).is_none() {
        mapping.sources.push(source);
        mapping.entries.push(ComposedEntry {
            key: (*key).to_string(),
            key_source: source,
            value: ComposedNode::empty_mapping(source),
        });
        let entry = mapping.entries.last_mut().expect("the new entry");
        if rest.is_empty() {
            entry.value = value;
        } else {
            set(&mut entry.value, rest, value, source);
        }
        return;
    }
    let entry = mapping.entry_mut(key).expect("the entry");
    if rest.is_empty() {
        let both_mappings = entry.value.mapping().is_some() && value.mapping().is_some();
        if !both_mappings {
            entry.key_source = source;
        }
        entry.value.merge(value);
    } else {
        set(&mut entry.value, rest, value, source);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::compose::{ConfigSearchPath, SearchPathRoot, VersionBase};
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
        }
    }

    pub(crate) fn composed(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Composition {
        let (db, python) = env(fixture);
        let context = context(fixture, primary, overrides);
        Arc::unwrap_or_clone(compose(&db, python, &OpenSet::default(), &context))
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
