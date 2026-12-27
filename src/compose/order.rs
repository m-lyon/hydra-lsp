//! The order in which Hydra merges the configs of a launch. This follows the defaults-list
//! algorithm of Hydra 1.1 and later (`hydra/_internal/defaults_list.py`): the defaults
//! tree is built depth first, each list from its last entry to its first, and a config
//! with no `_self_` gets one at the end.

use std::collections::HashMap;
use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::Range;

use super::defaults::{in_hydra_group, is_dynamic};
use super::error::{Cause, ComposeError, ComposeErrorKind, OverrideFix};
use super::listed_default::{ListedDefault, Options, Target};
use super::loaded_config::{ComposedConfig, Inclusion};
use super::search_path::ResolvedSearchPath;
use super::unknown::{MAX_CONFIGS, Unknown, UnknownKind};
use crate::config::{
    ConfigDocument, ConfigId, OpenDocuments, Override, OverrideKind, has_wildcard, is_group_key,
    is_hydra_key, unquote,
};
use crate::launch_code::{Stored, StoredConfig};
use crate::yaml::document::ParsedYaml;
use crate::yaml::{DefaultKind, DefaultOptions, DefaultsEntry, MISSING};

/// A choice that replaces the option of a group default: `group=option` on the command
/// line, or an `override group: option` entry.
struct Choice {
    key: String,
    options: Options,
    used: bool,
    cause: Cause,
    fixes: Vec<OverrideFix>,
}

/// `~group` or `~group=option`.
struct Deletion {
    key: String,
    option: Option<String>,
    used: bool,
    index: usize,
}

/// The defaults tree of one config: its children in merge order. A config with no
/// children is merged at its own place.
struct Tree {
    id: ConfigId,
    children: Vec<Child>,
}

enum Child {
    /// `_self_`: the content of the config that holds the list.
    SelfConfig,
    Config(Tree),
}

/// One entry of a defaults list, as the algorithm reads it.
enum Item {
    SelfConfig,
    /// An `override group: option` entry.
    Override(ListedDefault, Options),
    Default(ListedDefault, Vec<(String, Range)>, Options),
}

/// The configs that a launch loads, in the order Hydra merges them.
pub(super) struct MergeOrder {
    pub(super) configs: Vec<ComposedConfig>,
    /// The parse of each config, by [`ConfigId`].
    pub(super) parsed: Vec<ParsedYaml>,
    pub(super) order: Vec<ConfigId>,
    pub(super) errors: Vec<ComposeError>,
    /// Why some config of the launch was not read.
    pub(super) unknown: Vec<Unknown>,
    /// The indexes of the overrides that set a value of the config, not a group.
    pub(super) config_overrides: Vec<usize>,
}

struct Builder<'a> {
    db: &'a dyn ruff_db::Db,
    search_path: &'a ResolvedSearchPath,
    open: &'a dyn OpenDocuments,
    /// Below `version_base="1.2"`: `_group_` and `_name_` are read in a package.
    legacy: bool,
    choices: Vec<Choice>,
    deletions: Vec<Deletion>,
    /// The option of each group default that was visited, by override key.
    known: HashMap<String, (Option<String>, Cause)>,
    configs: Vec<ComposedConfig>,
    parsed: Vec<ParsedYaml>,
    errors: Vec<ComposeError>,
    unknown: Vec<Unknown>,
    /// The config paths that are being expanded, to stop at a cycle.
    stack: Vec<String>,
}

/// Whether `item` reads as `+group=option`, which adds a value when the group does not exist.
fn can_add_group(item: &Override) -> bool {
    item.kind == OverrideKind::Add
        && is_group_key(&item.key)
        && item
            .value
            .as_deref()
            .is_some_and(|value| !value.trim_start().starts_with(['{', '[']))
}

fn is_dict(item: &Override) -> bool {
    let value = item.value.as_deref();
    value.is_some_and(|value| value.trim_start().starts_with('{'))
}

/// Whether `item` can select a config of a group, by its form.
pub(super) fn can_select_config(item: &Override) -> bool {
    is_group_key(&item.key) && !is_dict(item)
}

/// Whether `item` names a key below `key`: `db.port` for `db`.
fn is_below(item: &Override, key: &str) -> bool {
    item.key
        .strip_prefix(key)
        .is_some_and(|rest| rest.starts_with('.'))
}

/// Find the merge order of the launch of `primary` with `overrides`.
pub(super) fn merge_order(
    db: &dyn ruff_db::Db,
    search_path: &ResolvedSearchPath,
    open: &dyn OpenDocuments,
    primary: &str,
    overrides: &[Override],
    unexpanded_wildcards: bool,
) -> MergeOrder {
    let mut builder = Builder {
        db,
        search_path,
        open,
        legacy: search_path.version_base().loads_yml(),
        choices: Vec::new(),
        deletions: Vec::new(),
        known: HashMap::new(),
        configs: Vec::new(),
        parsed: Vec::new(),
        errors: Vec::new(),
        unknown: search_path
            .unknown_roots()
            .iter()
            .map(|root| Unknown {
                cause: Cause::Primary,
                kind: root.clone(),
            })
            .collect(),
        stack: Vec::new(),
    };
    let mut appended = Vec::new();
    let mut config_overrides = Vec::new();
    for (index, item) in overrides.iter().enumerate() {
        let group = item.key.trim_matches('/');
        if is_hydra_key(group) {
            continue;
        }
        let value = item.value.as_deref();
        // A pattern of the project file: the option of this launch is not known, and the
        // group can be one that no root has.
        if unexpanded_wildcards && is_group_key(group) && value.is_some_and(has_wildcard) {
            builder.unknown(Cause::Override(index), UnknownKind::Pattern);
            continue;
        }
        if is_dict(item) || !search_path.has_group(db, group) {
            // An installed package can have the group.
            if search_path.store().can_change() && can_select_config(item) {
                builder.unknown(Cause::Override(index), UnknownKind::NotSearched);
                continue;
            }
            // With a package or a `/`, Hydra reads a group that only `ConfigStore` can have.
            if item.package.is_none() && !item.key.contains('/') {
                config_overrides.push(index);
                if can_add_group(item)
                    && overrides[index + 1..]
                        .iter()
                        .any(|other| is_below(other, &item.key))
                {
                    builder.unknown(Cause::Override(index), UnknownKind::GroupNotFound);
                }
            } else {
                builder.unknown(Cause::Override(index), UnknownKind::GroupNotFound);
            }
            continue;
        }
        // A `run` directive or the command line states one launch, so its `*` is not a
        // pattern. Hydra looks for a config with that name and finds none. hydrust
        // gives no error and records the option as not known.
        if value.is_some_and(has_wildcard) {
            builder.unknown(Cause::Override(index), UnknownKind::Wildcard);
            continue;
        }
        let key = match &item.package {
            Some(package) => format!("{group}@{package}"),
            None => group.to_string(),
        };
        let is_null = value.is_none_or(|value| value.trim().eq_ignore_ascii_case("null"));
        match (item.kind, value) {
            (OverrideKind::Delete, option) => builder.deletions.push(Deletion {
                key,
                option: option.map(|option| unquote(option.trim()).to_string()),
                used: false,
                index,
            }),
            (OverrideKind::Add, Some(value)) if !is_null => {
                appended.push((index, group, Options::from_override(value)));
            }
            (OverrideKind::Change, Some(value)) if !is_null => {
                builder.choices.retain(|choice| choice.key != key);
                builder.choices.push(Choice {
                    key,
                    options: Options::from_override(value),
                    used: false,
                    cause: Cause::Override(index),
                    fixes: Vec::new(),
                });
            }
            // Hydra rejects `++group=option`, and `group=null`.
            _ => {
                builder.unknown(Cause::Override(index), UnknownKind::Reported);
                builder.error(
                    Cause::Override(index),
                    ComposeErrorKind::InvalidGroupOverride { key },
                );
            }
        }
    }

    let root = ListedDefault {
        target: Target::Config {
            path: primary.to_string(),
        },
        package: None,
        optional: false,
        parent_group: String::new(),
        parent_package: String::new(),
        included_by: Inclusion::Primary,
        cause: Cause::Primary,
        choice: None,
    };
    let appended: Vec<Item> = appended
        .into_iter()
        .map(|(index, group, options)| {
            let default = ListedDefault {
                target: Target::Group {
                    group: group.to_string(),
                    option: None,
                },
                package: overrides[index].package.clone(),
                optional: false,
                parent_group: String::new(),
                parent_package: String::new(),
                included_by: Inclusion::Override(index),
                cause: Cause::Override(index),
                choice: Some(Cause::Override(index)),
            };
            Item::Default(default, Vec::new(), options)
        })
        .collect();
    let tree = builder.expand(root, Some(appended));

    let mut order = Vec::new();
    if let Some(tree) = &tree {
        flatten(tree, &mut order);
    }
    if builder.unknown.is_empty() {
        for choice in builder.choices.iter().filter(|choice| !choice.used) {
            builder.errors.push(ComposeError {
                cause: choice.cause.clone(),
                kind: ComposeErrorKind::OverrideWithoutDefault {
                    selected_later: builder.known.contains_key(&choice.key),
                    fix: choice
                        .fixes
                        .iter()
                        .find(|fix| builder.known.contains_key(&fix.key))
                        .cloned(),
                    key: choice.key.clone(),
                },
            });
        }
        for deletion in builder.deletions.iter().filter(|deletion| !deletion.used) {
            builder.errors.push(ComposeError {
                cause: Cause::Override(deletion.index),
                kind: ComposeErrorKind::DeleteWithoutDefault {
                    key: deletion.key.clone(),
                    option: deletion.option.clone(),
                },
            });
        }
    } else {
        // What was not read can select the option.
        builder
            .errors
            .retain(|error| !matches!(error.kind, ComposeErrorKind::MissingChoice { .. }));
    }
    MergeOrder {
        configs: builder.configs,
        parsed: builder.parsed,
        order,
        errors: builder.errors,
        unknown: builder.unknown,
        config_overrides,
    }
}

fn stored_document(stored: &StoredConfig) -> (SystemPathBuf, ConfigDocument) {
    let path = stored.definition().path.clone();
    (path, ConfigDocument::Python(stored.definition().file))
}

/// Why the config that `stored` gives at `config_path` is not known.
fn stored_unknown(config_path: String, stored: &Stored) -> UnknownKind {
    let calls = |configs: &[Arc<StoredConfig>]| {
        let calls = configs.iter().map(|config| config.call.to_string());
        calls.collect()
    };
    match stored {
        Stored::Config(config) => UnknownKind::StoredNotRead {
            config_path,
            call: config.call.to_string(),
        },
        Stored::Several(configs) => UnknownKind::StoredTwice {
            config_path,
            calls: calls(configs),
        },
        Stored::NotImported { configs, entry } => UnknownKind::StoredNotImported {
            config_path,
            calls: calls(configs),
            entry: entry.clone(),
        },
        Stored::Possible(call) => UnknownKind::StoredNameNotRead {
            config_path,
            call: call.to_string(),
        },
        Stored::NotSearched(_) => UnknownKind::NotSearched,
    }
}

fn flatten(tree: &Tree, order: &mut Vec<ConfigId>) {
    if tree.children.is_empty() {
        order.push(tree.id);
        return;
    }
    for child in &tree.children {
        match child {
            Child::SelfConfig => order.push(tree.id),
            Child::Config(tree) => flatten(tree, order),
        }
    }
}

impl Builder<'_> {
    fn error(&mut self, cause: Cause, kind: ComposeErrorKind) {
        self.errors.push(ComposeError { cause, kind });
    }

    fn unknown(&mut self, cause: Cause, kind: UnknownKind) {
        self.unknown.push(Unknown { cause, kind });
    }

    /// Load the config that `default` selects and expand its defaults list. `appended`
    /// holds the `+group=option` overrides, for the primary config.
    ///
    /// `None` when the default adds no config: it is deleted, it selects `null`, or its
    /// config is not read.
    fn expand(&mut self, default: ListedDefault, appended: Option<Vec<Item>>) -> Option<Tree> {
        let is_group = matches!(default.target, Target::Group { .. });
        let group_path = default.group_path();
        if in_hydra_group(&group_path) {
            return None;
        }
        if is_dynamic(default.written_path()) {
            let text = default.written_path().to_string();
            self.unknown(default.cause, UnknownKind::DynamicDefault { text });
            return None;
        }
        let key = is_group.then(|| default.override_key(self.legacy));
        if let Some(key) = &key {
            let option = default.name();
            if let Some(deletion) = self.deletions.iter_mut().find(|deletion| {
                deletion.key == *key
                    && deletion
                        .option
                        .as_deref()
                        .is_none_or(|name| Some(name) == option)
            }) {
                deletion.used = true;
                return None;
            }
        }
        let Some(name) = default.name() else {
            self.set_known_choice(key, &default);
            return None;
        };
        if name == MISSING {
            if let Some(key) = &key {
                let kind = ComposeErrorKind::MissingChoice { key: key.clone() };
                self.error(default.cause.clone(), kind);
            }
            self.set_known_choice(key, &default);
            return None;
        }
        if is_dynamic(name) {
            let text = name.to_string();
            let cause = default.choice.unwrap_or(default.cause);
            self.unknown(cause, UnknownKind::DynamicDefault { text });
            return None;
        }

        let config_path = default.config_path();
        let file = self
            .search_path
            .find_config(self.db, self.open, &config_path);
        let stored = match self.search_path.find_stored(&config_path) {
            Some(Stored::Config(stored)) => Some(stored),
            // The call probably does not store a schema for this file.
            Some(Stored::Possible(_) | Stored::NotImported { .. }) if file.is_some() => None,
            // `Composition::can_change` tells that a package can store one.
            Some(Stored::NotSearched(_)) if file.is_some() => None,
            Some(stored) => {
                let kind = stored_unknown(config_path, &stored);
                self.unknown(default.choice.unwrap_or(default.cause), kind);
                return None;
            }
            None => None,
        };
        if let Some(stored) = stored.as_ref().filter(|stored| stored.node.is_none()) {
            let kind = UnknownKind::StoredNotRead {
                config_path: config_path.clone(),
                call: stored.call.to_string(),
            };
            self.unknown(
                default.choice.clone().unwrap_or(default.cause.clone()),
                kind,
            );
            if file.is_none() {
                self.set_known_choice(key, &default);
                return None;
            }
        }
        let Some((path, document)) = file
            .map(|file| (file.path, file.document))
            .or_else(|| stored.as_deref().map(stored_document))
        else {
            if default.optional {
                return None;
            }
            let is_complete = self.search_path.is_complete();
            let is_reported = is_complete
                && !group_path.is_empty()
                && self.search_path.has_group(self.db, &group_path);
            let cause = default.choice.clone().unwrap_or(default.cause);
            let kind = match default.choice {
                _ if !is_complete => UnknownKind::Reported,
                Some(Cause::Override(_)) if !is_reported => UnknownKind::GroupNotFound,
                _ => UnknownKind::DefaultNotFound,
            };
            self.unknown(cause, kind);
            // A choice of the command line names the config. An entry of a defaults
            // list that names it has the `unresolved-default` rule.
            if is_reported && let Some(Cause::Override(index)) = default.choice {
                self.error(
                    Cause::Override(index),
                    ComposeErrorKind::ConfigNotFound {
                        hint: self.search_path.version_base().yml_hint(&config_path),
                        config_path,
                        group_path,
                    },
                );
            }
            return None;
        };
        if self.stack.contains(&config_path) {
            self.unknown(default.cause, UnknownKind::IncludeCycle { config_path });
            return None;
        }
        if self.configs.len() >= MAX_CONFIGS {
            let is_first = !self
                .unknown
                .iter()
                .any(|unknown| unknown.kind == UnknownKind::TooManyConfigs);
            if is_first {
                self.unknown(default.cause, UnknownKind::TooManyConfigs);
            }
            return None;
        }
        // A default whose config is not found is not counted: it has a problem of its
        // own, and Hydra stops there.
        self.set_known_choice(key, &default);
        let parsed = document.parsed(self.db);
        let content = match parsed.result() {
            Ok(content) => content,
            Err(error) => {
                self.unknown(default.cause.clone(), UnknownKind::Reported);
                // The check of the primary config itself gives its parse error.
                if default.cause != Cause::Primary {
                    let kind = ComposeErrorKind::ConfigNotParsed {
                        path: path.clone(),
                        error: error.to_string(),
                    };
                    self.error(default.choice.unwrap_or(default.cause), kind);
                }
                return None;
            }
        };

        let (header, defaults) = match (&stored, document) {
            (Some(stored), ConfigDocument::Python(_)) => (&stored.package, &stored.defaults),
            _ => (&content.package, &content.defaults),
        };
        if let Some(stored) = &stored
            && stored.defaults.is_some()
            && !matches!(document, ConfigDocument::Python(_))
        {
            let kind = ComposeErrorKind::SchemaWithDefaults {
                config_path: config_path.clone(),
                call: stored.call.to_string(),
            };
            self.error(
                default.choice.clone().unwrap_or(default.cause.clone()),
                kind,
            );
        }
        let header = header
            .as_ref()
            .and_then(|header| default.header_package(header, self.legacy));
        let package = default.final_package(header, self.legacy);
        let id = ConfigId(self.configs.len() as u32);
        self.configs.push(ComposedConfig {
            path: path.clone(),
            document,
            stored: stored.clone(),
            config_path: config_path.clone(),
            package: package.clone(),
            included_by: default.included_by.clone(),
            choice: default.choice.clone(),
        });
        self.parsed.push(parsed.clone());

        let entries = defaults
            .as_ref()
            .map_or(&[][..], |defaults| defaults.entries.as_slice());
        let mut items: Vec<Item> = entries
            .iter()
            .filter_map(|entry| self.item(entry, id, &path, &group_path, &package))
            .collect();
        let second_self = entries
            .iter()
            .filter(|entry| matches!(entry.kind, DefaultKind::SelfConfig))
            .nth(1);
        if let Some(entry) = second_self {
            let cause = Cause::Entry {
                path: path.clone(),
                range: entry.range,
            };
            self.error(cause, ComposeErrorKind::DuplicateSelf);
        }
        let has_self = items.iter().any(|item| matches!(item, Item::SelfConfig));
        let has_default = items.iter().any(|item| matches!(item, Item::Default(..)));
        // As Hydra does, a list of `override` entries only gets no `_self_`.
        if !has_self && (has_default || items.is_empty()) {
            items.push(Item::SelfConfig);
        }
        items.extend(appended.into_iter().flatten());
        // A package after `@` in the entry that includes this config replaces its header.
        let header_applies = default.entry_package().is_none();
        let mut last_override: Option<&ListedDefault> = None;
        for item in &items {
            let (entry, options) = match item {
                Item::Override(entry, options) => (entry, options),
                Item::Default(default, ..) => {
                    // An entry of the `hydra` group can be an override below 1.2.
                    let counts = !matches!(default.included_by, Inclusion::Override(_))
                        && !in_hydra_group(&default.group_path());
                    if counts && let Some(entry) = last_override.take() {
                        let key = entry.override_key(self.legacy);
                        let kind = ComposeErrorKind::OverrideBeforeDefault { key };
                        self.errors.push(ComposeError {
                            cause: entry.cause.clone(),
                            kind,
                        });
                    }
                    continue;
                }
                Item::SelfConfig => continue,
            };
            last_override = Some(entry);
            if in_hydra_group(&entry.group_path()) {
                continue;
            }
            if is_dynamic(entry.written_path()) {
                self.unknown.push(Unknown {
                    cause: entry.cause.clone(),
                    kind: UnknownKind::DynamicDefault {
                        text: entry.written_path().to_string(),
                    },
                });
                continue;
            }
            let key = entry.override_key(self.legacy);
            if !self.choices.iter().any(|choice| choice.key == key) {
                self.choices.push(Choice {
                    key,
                    options: options.clone(),
                    used: false,
                    cause: entry.cause.clone(),
                    fixes: entry.override_fixes(header_applies, self.legacy),
                });
            }
        }

        self.stack.push(config_path);
        let mut children = Vec::new();
        for item in items.into_iter().rev() {
            match item {
                Item::SelfConfig => children.push(Child::SelfConfig),
                Item::Override(..) => {}
                Item::Default(mut default, ranges, mut options) => {
                    if matches!(default.target, Target::Group { .. }) {
                        let key = default.override_key(self.legacy);
                        if let Some(choice) =
                            self.choices.iter_mut().find(|choice| choice.key == key)
                        {
                            choice.used = true;
                            options = choice.options.clone();
                            default.choice = Some(choice.cause.clone());
                        }
                    }
                    self.expand_options(default, options, &ranges, &mut children);
                }
            }
        }
        self.stack.pop();
        children.reverse();
        Some(Tree { id, children })
    }

    /// Expand `default` for the options it selects, and add each config to `children`.
    fn expand_options(
        &mut self,
        mut default: ListedDefault,
        options: Options,
        ranges: &[(String, Range)],
        children: &mut Vec<Child>,
    ) {
        let Target::Group { group, .. } = &default.target else {
            children.extend(self.expand(default, None).map(Child::Config));
            return;
        };
        let group = group.clone();
        match options {
            Options::Null => {
                default.target = Target::Group {
                    group,
                    option: None,
                };
                children.extend(self.expand(default, None).map(Child::Config));
            }
            Options::One(option) => {
                default.target = Target::Group {
                    group,
                    option: Some(option),
                };
                children.extend(self.expand(default, None).map(Child::Config));
            }
            // Hydra reads each option of a list as a config default.
            Options::Many(options) => {
                for option in options.into_iter().rev() {
                    let mut item = default.clone();
                    if let Some((_, range)) = ranges.iter().find(|(text, _)| *text == option)
                        && let Inclusion::Entry { range: named, .. } = &mut item.included_by
                    {
                        *named = *range;
                    }
                    item.target = Target::Config {
                        path: format!("{group}/{option}"),
                    };
                    children.extend(self.expand(item, None).map(Child::Config));
                }
            }
        }
    }

    /// Record that a group default with the override key `key` was visited. Hydra
    /// rejects a launch that selects one group at one package twice.
    fn set_known_choice(&mut self, key: Option<String>, default: &ListedDefault) {
        let Some(key) = key else {
            return;
        };
        let name = default.name().map(str::to_string);
        let Some((first_name, first)) = self.known.get(&key).cloned() else {
            self.known.insert(key, (name, default.cause.clone()));
            return;
        };
        // Two defaults that load no config, such as two `null` options, are accepted.
        let loads = |name: &Option<String>| name.as_deref().is_some_and(|name| name != MISSING);
        if first_name == name && !loads(&name) {
            return;
        }
        // Blame the override that adds the group. Else blame the later of two entries
        // of one file, and the entry that Hydra visits second across files.
        let cause = match (&first, &default.cause) {
            (Cause::Override(_), _) => first,
            (
                Cause::Entry {
                    path: first_path,
                    range: first_range,
                },
                Cause::Entry { path, range },
            ) if first_path == path && first_range.start > range.start => first,
            (_, cause) => cause.clone(),
        };
        self.error(cause, ComposeErrorKind::DuplicateDefault { key });
    }

    /// Read the entry `entry` of the defaults list of the config `id`, which is at
    /// `path`, in the group `group` and at the package `package`.
    fn item(
        &mut self,
        entry: &DefaultsEntry,
        id: ConfigId,
        path: &SystemPathBuf,
        group: &str,
        package: &str,
    ) -> Option<Item> {
        let default =
            |target: Target, written: Option<String>, optional: bool, named: Range| ListedDefault {
                target,
                package: written,
                optional,
                parent_group: group.to_string(),
                parent_package: package.to_string(),
                included_by: Inclusion::Entry {
                    config: id,
                    range: named,
                    entry: entry.range,
                },
                cause: Cause::Entry {
                    path: path.clone(),
                    range: entry.range,
                },
                choice: None,
            };
        match &entry.kind {
            DefaultKind::SelfConfig => Some(Item::SelfConfig),
            // It can be valid in Hydra, as `{db: mysql, optional: true}` is below 1.2.
            DefaultKind::Malformed => {
                let cause = Cause::Entry {
                    path: path.clone(),
                    range: entry.range,
                };
                self.unknown(cause, UnknownKind::MalformedDefault);
                None
            }
            DefaultKind::Config(config) => Some(Item::Default(
                default(
                    Target::Config {
                        path: config.path.text.clone(),
                    },
                    config.package.as_ref().map(|package| package.text.clone()),
                    false,
                    config.path.range,
                ),
                Vec::new(),
                Options::Null,
            )),
            DefaultKind::Group(entry) => {
                let (options, named) = match &entry.options {
                    DefaultOptions::Null(range) => (Options::Null, *range),
                    DefaultOptions::One(option) => {
                        (Options::One(option.text.clone()), option.range)
                    }
                    DefaultOptions::Many(options) => (
                        Options::Many(options.iter().map(|option| option.text.clone()).collect()),
                        entry.group.range,
                    ),
                };
                let ranges = entry
                    .options
                    .selected()
                    .iter()
                    .map(|option| (option.text.clone(), option.range))
                    .collect();
                let default = default(
                    Target::Group {
                        group: entry.group.text.clone(),
                        option: None,
                    },
                    entry.package.as_ref().map(|package| package.text.clone()),
                    entry.optional.is_some(),
                    named,
                );
                Some(if entry.override_keyword.is_some() {
                    Item::Override(default, options)
                } else {
                    Item::Default(default, ranges, options)
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! The expected configs were checked against Hydra 1.3.2 (`hydra.compose`), with the key
    //! order that OmegaConf gives.

    use super::*;
    use crate::compose::composition::compose;
    use crate::compose::test_support::{
        Fixture, app, composed, config, context, env, errors, json, loaded_paths, range, unknown,
    };
    use crate::config::VersionBase;

    #[test]
    fn composes_depth_first_with_an_implicit_self_at_the_end() {
        let fixture = app();

        let composition = composed(&fixture, "config", &[]);

        assert_eq!(
            loaded_paths(&composition),
            ["db/engine/innodb", "db/mysql", "server/apache", "config"]
        );
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"engine":{"kind":"innodb"},"port":1,"host":"localhost","pool":{"max":9,"min":1}},"server":{"name":"apache","tags":["x"]},"name":"app","tags":["a","b"]}"#
        );
        assert!(composition.is_complete());
        assert_eq!(composition.errors, []);
    }

    #[test]
    fn self_sets_where_the_content_of_a_config_goes() {
        let fixture = app();
        fixture.write(
            "conf/first.yaml",
            "defaults:\n  - _self_\n  - db: postgres\ndb:\n  port: 1\n  extra: 2\n",
        );
        fixture.write(
            "conf/middle.yaml",
            "defaults:\n  - db: postgres\n  - _self_\n  - server: nginx\ndb:\n  port: 1\nserver:\n  name: mine\n",
        );

        assert_eq!(
            config(&fixture, "first", &[]),
            r#"{"db":{"port":5432,"extra":2}}"#
        );
        assert_eq!(
            config(&fixture, "middle", &[]),
            r#"{"db":{"port":1},"server":{"name":"nginx"}}"#
        );
    }

    #[test]
    fn an_override_entry_changes_the_choice_of_a_group() {
        let fixture = app();
        fixture.write(
            "conf/train.yaml",
            "defaults:\n  - db: mysql\n  - experiment: baseline\nname: train\n",
        );
        fixture.write(
            "conf/same_list.yaml",
            "defaults:\n  - db: mysql\n  - override db: postgres\n",
        );

        let composition = composed(&fixture, "train", &[]);

        assert_eq!(composition.errors, []);
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"port":5432},"name":"train"}"#
        );
        let postgres = &composition.configs[composition.merge_order[0].index()];
        assert_eq!(postgres.config_path, "db/postgres");
        assert_eq!(
            postgres.choice,
            Some(Cause::Entry {
                path: fixture.path("conf/experiment/baseline.yaml"),
                range: range(2, 4, 26),
            })
        );
        assert_eq!(
            config(&fixture, "same_list", &[]),
            r#"{"db":{"port":5432}}"#
        );
    }

    #[test]
    fn an_optional_entry_with_no_file_and_a_null_option_add_nothing() {
        let fixture = app();
        fixture.write(
            "conf/optional.yaml",
            "defaults:\n  - optional db: oracle\n  - optional cache: redis\n  - server: null\n  - db: postgres\n  - override db: null\na: 1\n",
        );

        let composition = composed(&fixture, "optional", &[]);

        assert_eq!(json(&composition.root), r#"{"a":1}"#);
        assert_eq!(composition.errors, []);
        assert!(composition.is_complete());
    }

    #[test]
    fn a_list_of_options_loads_each_option() {
        let fixture = app();
        fixture.write("conf/list.yaml", "defaults:\n  - db: [mysql, postgres]\n");

        let composition = composed(&fixture, "list", &[]);

        assert_eq!(
            loaded_paths(&composition),
            ["db/engine/innodb", "db/mysql", "db/postgres", "list"]
        );
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"engine":{"kind":"innodb"},"port":5432,"host":"localhost","pool":{"max":9}}}"#
        );
        let postgres = composition
            .configs
            .iter()
            .find(|config| config.config_path == "db/postgres")
            .unwrap();
        assert_eq!(
            postgres.included_by,
            Inclusion::Entry {
                config: composition.merge_order[3],
                range: range(1, 16, 24),
                entry: range(1, 4, 25),
            }
        );
    }

    #[test]
    fn a_config_is_placed_at_its_package() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - db@backup.db: postgres\n  - server: apache\n  - shared/common\n  - shared/common@top\n  - experiment: local\n",
        );
        fixture.write(
            "conf/db/mysql.yaml",
            "defaults:\n  - base\n  - /shared/common\n  - /server@_here_: nginx\n  - /server@_global_.web: nginx\n  - engine@_group_.custom: innodb\nport: 3306\n",
        );
        fixture.write("conf/db/base.yaml", "user: root\n");
        fixture.write("conf/db/postgres.yaml", "defaults:\n  - base\nport: 5432\n");
        fixture.write("conf/db/engine/innodb.yaml", "kind: innodb\n");
        fixture.write("conf/shared/common.yaml", "common: true\n");
        fixture.write(
            "conf/server/apache.yaml",
            "# @package web.main\nname: apache\n",
        );
        fixture.write("conf/server/nginx.yaml", "name: nginx\n");
        fixture.write(
            "conf/experiment/local.yaml",
            "# @package _global_\nlocal: true\n",
        );

        assert_eq!(
            config(&fixture, "config", &[]),
            concat!(
                r#"{"db":{"user":"root","shared":{"common":true},"name":"nginx","engine":{"custom":{"kind":"innodb"}},"port":3306},"#,
                r#""web":{"name":"nginx","main":{"name":"apache"}},"#,
                r#""backup":{"db":{"user":"root","port":5432}},"#,
                r#""shared":{"common":true},"top":{"common":true},"local":true}"#
            )
        );
    }

    #[test]
    fn a_primary_config_in_a_group_is_placed_at_its_group() {
        let fixture = app();
        fixture.write(
            "conf/job/train.yaml",
            "defaults:\n  - /db: postgres\nsteps: 3\n",
        );
        fixture.write(
            "conf/job/global.yaml",
            "# @package _global_\ndefaults:\n  - /db: postgres\nsteps: 3\n",
        );

        assert_eq!(
            config(&fixture, "job/train", &[]),
            r#"{"job":{"db":{"port":5432},"steps":3}}"#
        );
        assert_eq!(
            config(&fixture, "job/global", &[]),
            r#"{"db":{"port":5432},"steps":3}"#
        );
    }

    /// Hydra makes a package from a group by turning each `/` into a `.`, so a config that is
    /// reached through `..` lands under empty keys unless it has a package of its own.
    #[test]
    fn a_config_above_the_root_lands_under_empty_keys() {
        let fixture = app();
        fixture.write("full/bench/x.yaml", "b: 2\n");
        fixture.write("full/bench/g.yaml", "# @package _global_\nb: 2\n");
        fixture.write("shared/base.yaml", "c: 3\n");
        fixture.write("shared/db/mysql.yaml", "port: 3306\n");
        fixture.write(
            "conf/one.yaml",
            "defaults:\n  - /../shared/base\n  - _self_\na: 1\n",
        );
        fixture.write(
            "conf/two.yaml",
            "defaults:\n  - /../shared/db: mysql\n  - _self_\na: 1\n",
        );
        fixture.write(
            "conf/three.yaml",
            "defaults:\n  - ../shared/db: mysql\n  - _self_\na: 1\n",
        );

        for (primary, expected) in [
            (
                "../full/bench/x",
                r#"{"":{"":{"":{"full":{"bench":{"b":2}}}}}}"#,
            ),
            ("../full/bench/g", r#"{"b":2}"#),
            ("one", r#"{"":{"":{"":{"shared":{"c":3}}}},"a":1}"#),
            (
                "two",
                r#"{"":{"":{"":{"shared":{"db":{"port":3306}}}}},"a":1}"#,
            ),
            (
                "three",
                r#"{"":{"":{"":{"shared":{"db":{"port":3306}}}}},"a":1}"#,
            ),
        ] {
            assert_eq!(config(&fixture, primary, &[]), expected, "{primary}");
        }
    }

    /// Hydra reads `_group_` and `_name_` in a header only below `version_base="1.2"`.
    #[test]
    fn group_and_name_in_a_header_follow_the_version_base() {
        let fixture = Fixture::new();
        fixture.write("conf/group.yaml", "defaults:\n  - model: resnet\n");
        fixture.write("conf/name.yaml", "defaults:\n  - model: vit\n");
        fixture.write("conf/model/resnet.yaml", "# @package _group_\ndepth: 50\n");
        fixture.write(
            "conf/model/vit.yaml",
            "# @package _group_._name_\ndepth: 12\n",
        );
        let (db, python) = env(&fixture);
        let of = |primary: &str, version_base| {
            let mut launch = context(&fixture, primary, &[]);
            launch.version_base = version_base;
            json(&compose(&db, python, &launch).root)
        };

        for legacy in [VersionBase::Compat, VersionBase::Unknown] {
            assert_eq!(of("group", legacy), r#"{"model":{"depth":50}}"#);
            assert_eq!(of("name", legacy), r#"{"model":{"vit":{"depth":12}}}"#);
        }
        assert_eq!(
            of("group", VersionBase::Current),
            r#"{"_group_":{"depth":50}}"#
        );
        assert_eq!(
            of("name", VersionBase::Current),
            r#"{"_group_":{"_name_":{"depth":12}}}"#
        );
    }

    #[test]
    fn group_overrides_change_add_and_remove_a_choice() {
        let fixture = app();
        fixture.write(
            "conf/two.yaml",
            "defaults:\n  - db: mysql\n  - db@backup.db: mysql\n",
        );

        // `group=option`
        assert_eq!(
            config(&fixture, "config", &["db=postgres"]),
            r#"{"db":{"port":1,"pool":{"min":1}},"server":{"name":"apache","tags":["x"]},"name":"app","tags":["a","b"]}"#
        );
        // `+group=option` goes after the content of the primary config.
        assert_eq!(
            config(&fixture, "config", &["+experiment=baseline"]),
            r#"{"db":{"port":1,"pool":{"min":1}},"server":{"name":"apache","tags":["x"]},"name":"baseline","tags":["a","b"]}"#
        );
        // `~group` and `~group=option`
        assert_eq!(
            config(&fixture, "config", &["~db", "~server=apache"]),
            r#"{"name":"app","db":{"port":1,"pool":{"min":1}},"tags":["a","b"]}"#
        );
        // `group@package=option`
        assert_eq!(
            config(&fixture, "two", &["db@backup.db=postgres"]),
            r#"{"db":{"engine":{"kind":"innodb"},"port":3306,"host":"localhost","pool":{"max":9}},"backup":{"db":{"port":5432}}}"#
        );
        assert_eq!(
            config(&fixture, "two", &["~db@backup.db"]),
            r#"{"db":{"engine":{"kind":"innodb"},"port":3306,"host":"localhost","pool":{"max":9}}}"#
        );
        // `+group@package=option` and a list of options
        assert_eq!(
            config(&fixture, "two", &["+server@web=nginx", "db=[postgres]"]),
            r#"{"db":{"port":5432},"backup":{"db":{"engine":{"kind":"innodb"},"port":3306,"host":"localhost","pool":{"max":9}}},"web":{"name":"nginx"}}"#
        );
    }

    #[test]
    fn a_group_override_is_recorded_on_the_config_it_selects() {
        let fixture = app();

        let composition = composed(&fixture, "config", &["db=postgres", "+experiment=baseline"]);

        let by_path = |config_path: &str| -> &ComposedConfig {
            composition
                .configs
                .iter()
                .find(|config| config.config_path == config_path)
                .unwrap()
        };
        let postgres = by_path("db/postgres");
        assert_eq!(postgres.choice, Some(Cause::Override(0)));
        assert!(matches!(postgres.included_by, Inclusion::Entry { .. }));
        let baseline = by_path("experiment/baseline");
        assert_eq!(baseline.included_by, Inclusion::Override(1));
        assert_eq!(baseline.package, "");
    }

    #[test]
    fn a_config_that_config_store_can_supply_is_opaque() {
        let fixture = app();
        fixture.write(
            "conf/store.yaml",
            "defaults:\n  - base_schema\n  - model: resnet\n  - db: mysql\nname: store\n",
        );

        // An override that the unread config can make valid is not an error.
        let launches: [&[&str]; 4] = [
            &[],
            &["optimizer=adam"],
            &["~experiment"],
            &["missing.key=1"],
        ];
        for overrides in launches {
            let composition = composed(&fixture, "store", overrides);
            assert_eq!(composition.errors, [], "{overrides:?}");
            assert!(!composition.is_complete(), "{overrides:?}");
            assert_eq!(
                composition.get_path(&["name"]).map(json),
                Some(r#""store""#.to_string())
            );
        }
        // A group with a package that no root has is a `ConfigStore` group to Hydra.
        let composition = composed(&fixture, "config", &["scheduler@sched=cosine"]);
        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
    }

    #[test]
    fn an_override_that_can_add_a_config_store_group_is_opaque() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "name: app\nmodel: {hidden: 8}\n");

        let opaque: [&[&str]; 2] = [
            &["+model/encoder=vit", "model.encoder.depth=3"],
            &["+db=mysql", "db.port=1"],
        ];
        for overrides in opaque {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors, [], "{overrides:?}");
            assert!(!composition.is_complete(), "{overrides:?}");
        }

        let rejected: [&[&str]; 4] = [
            &["model.hiden=3"],
            &["+name=other"],
            &["+db=mysql", "model.hiden=3"],
            &["+db={host: a}", "db.port=1"],
        ];
        for overrides in rejected {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors.len(), 1, "{overrides:?}");
            assert!(composition.is_complete(), "{overrides:?}");
        }
    }

    #[test]
    fn a_defaults_entry_that_is_not_read_is_opaque() {
        let fixture = app();
        fixture.write(
            "conf/old.yaml",
            "defaults:\n  - {db: mysql, optional: true}\n  - server: apache\n",
        );

        let composition = composed(&fixture, "old", &["db=postgres", "db.port=1"]);

        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
    }

    #[test]
    fn reports_an_override_of_a_group_that_no_defaults_list_selects() {
        let fixture = app();
        fixture.write(
            "conf/train.yaml",
            "defaults:\n  - db: mysql\n  - experiment: nested\n",
        );
        // With no `# @package _global_`, the entry overrides `db` at the package `experiment.db`.
        fixture.write(
            "conf/experiment/nested.yaml",
            "defaults:\n  - override /db: postgres\n",
        );
        fixture.write(
            "conf/early.yaml",
            "defaults:\n  - experiment: baseline\n  - db: mysql\n",
        );

        let composition = composed(&fixture, "config", &["experiment=baseline"]);
        assert_eq!(
            composition.errors[0].kind,
            ComposeErrorKind::OverrideWithoutDefault {
                key: "experiment".to_string(),
                selected_later: false,
                fix: None,
            }
        );
        assert_eq!(composition.errors[0].cause, Cause::Override(0));
        assert_eq!(
            errors(&fixture, "config", &["experiment=baseline"]),
            [
                "Hydra rejects the override `experiment=baseline`: Could not override `experiment`: no defaults list selects this config group. To add the group, use `+experiment=baseline`"
            ]
        );
        assert_eq!(
            errors(&fixture, "config", &["db@backup=postgres"]),
            [
                "Hydra rejects the override `db@backup=postgres`: Could not override `db@backup`: no defaults list selects this config group. To add the group, use `+db@backup=postgres`"
            ]
        );

        // An `override` entry of a defaults list.
        let composition = composed(&fixture, "train", &[]);
        assert_eq!(
            composition.errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/experiment/nested.yaml"),
                range: range(1, 4, 26),
            }
        );
        assert_eq!(
            errors(&fixture, "train", &[]),
            [
                "Hydra rejects this runtime context: Could not override `db@experiment.db`: no defaults list selects this config group at the package `experiment.db`. An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `db`"
            ]
        );
        // Hydra reads a list from its last entry: the `db` entry is read after the experiment.
        assert_eq!(
            errors(&fixture, "early", &[]),
            [
                "Hydra rejects this runtime context: Could not override `db`: the entry that selects this config group is below the config that holds the `override` entry. Hydra reads a defaults list from its last entry, so the config with the `override` entry must be below"
            ]
        );
    }

    /// The message names only a change that makes the entry match a selected group.
    #[test]
    fn suggests_the_change_that_makes_an_override_entry_match() {
        const HEADER: &str = "# @package _global_\n";
        const PREFIX: &str = "Hydra rejects this runtime context: Could not override ";
        const SELECTS: &str = "no defaults list selects this config group";
        const RELATIVE: &str =
            "A group with no leading `/` is read from the group of its own config; write `/db`";
        let cases = [
            // The header is there, and the `/` is missing.
            (
                HEADER,
                "db",
                "+experiment=nested",
                format!(
                    "`experiment/db@db`: {SELECTS} at the package `db`. {RELATIVE} to override `db`"
                ),
            ),
            // Both are missing.
            (
                "",
                "db",
                "+experiment=nested",
                format!(
                    "`experiment/db`: {SELECTS}. {RELATIVE} and put `# @package _global_` in this config to override `db`"
                ),
            ),
            // Another header does not help, and `_global_` does.
            (
                "# @package foo\n",
                "/db",
                "+experiment=nested",
                format!(
                    "`db@foo.db`: {SELECTS} at the package `foo.db`. An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `db`"
                ),
            ),
            // The package of the launch replaces the header.
            (
                HEADER,
                "/db",
                "+experiment@foo=nested",
                format!("`db@foo.db`: {SELECTS} at the package `foo.db`"),
            ),
            // No change makes these entries match.
            (
                HEADER,
                "/db@backup",
                "+experiment=nested",
                format!("`db@backup`: {SELECTS} at the package `backup`"),
            ),
            (
                "",
                "/cache",
                "+experiment=nested",
                format!("`cache@experiment.cache`: {SELECTS} at the package `experiment.cache`"),
            ),
        ];
        for (header, group, launch, expected) in cases {
            let fixture = app();
            fixture.write(
                "conf/experiment/nested.yaml",
                &format!("{header}defaults:\n  - override {group}: postgres\n"),
            );
            assert_eq!(
                errors(&fixture, "config", &[launch]),
                [format!("{PREFIX}{expected}")],
                "{header:?} {group} {launch}"
            );
        }
    }

    #[test]
    fn reports_a_group_that_is_selected_twice() {
        let fixture = app();
        fixture.write(
            "conf/twice.yaml",
            "defaults:\n  - db: mysql\n  - db: postgres\n",
        );
        fixture.write(
            "conf/across.yaml",
            "defaults:\n  - db: mysql\n  - experiment: plain\n",
        );
        fixture.write(
            "conf/experiment/plain.yaml",
            "# @package _global_\ndefaults:\n  - /db: postgres\n",
        );

        // `+group=option` for a group that is there already: the override is the cause.
        let composition = composed(&fixture, "config", &["+db=postgres"]);
        assert_eq!(composition.errors.len(), 1);
        assert_eq!(composition.errors[0].cause, Cause::Override(0));
        assert_eq!(
            errors(&fixture, "config", &["+db=postgres"]),
            [
                "Hydra rejects the override `+db=postgres`: The defaults list selects the config group `db` more than once. To change its option, use `db=postgres`"
            ]
        );

        // Two entries of one list: the later entry is the cause.
        let composition = composed(&fixture, "twice", &[]);
        assert_eq!(
            composition.errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/twice.yaml"),
                range: range(2, 4, 16),
            }
        );
        assert_eq!(
            errors(&fixture, "twice", &[]),
            [
                "Hydra rejects this runtime context: The defaults list selects the config group `db` more than once. To change its option, use an `override` entry, or give the second one another package"
            ]
        );

        // Entries of two files: the entry that Hydra reads second is the cause.
        let composition = composed(&fixture, "across", &[]);
        assert_eq!(
            composition.errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/across.yaml"),
                range: range(1, 4, 13),
            }
        );
        // The same group at another package is not a duplicate.
        assert_eq!(
            errors(&fixture, "config", &["+db@backup=postgres"]),
            [""; 0]
        );
    }

    #[test]
    fn reports_an_override_that_selects_a_config_that_does_not_exist() {
        let fixture = app();
        fixture.write("conf/db/sqlite.yml", "port: 0\n");

        for (text, config_path) in [
            ("db=oracle", "db/oracle"),
            ("+experiment=none", "experiment/none"),
        ] {
            let composition = composed(&fixture, "config", &[text]);
            assert_eq!(composition.errors.len(), 1, "{text}");
            assert_eq!(composition.errors[0].cause, Cause::Override(0));
            assert!(
                matches!(&composition.errors[0].kind, ComposeErrorKind::ConfigNotFound { config_path: found, .. } if found == config_path),
                "{text}"
            );
            assert!(!composition.is_complete());
        }
        assert_eq!(
            errors(&fixture, "config", &["db=oracle"]),
            [
                "Hydra rejects the override `db=oracle`: Could not find the config `db/oracle`: the config group `db` has no such option"
            ]
        );
        // From `version_base="1.2"`, Hydra adds `.yaml` to a `.yml` name.
        assert_eq!(
            errors(&fixture, "config", &["db=sqlite.yml"]),
            [
                "Hydra rejects the override `db=sqlite.yml`: Could not find the config `db/sqlite.yml`: the config group `db` has no such option. Hydra adds `.yaml` to a `.yml` name from `version_base=\"1.2\"`: rename the file to `.yaml`"
            ]
        );
    }

    #[test]
    fn names_an_override_whose_option_is_in_a_group_that_does_not_exist() {
        let fixture = app();

        let overrides = ["+experiment=[sub/missing]"];
        let composition = composed(&fixture, "config", &overrides);
        assert!(composition.errors.is_empty());
        assert_eq!(
            unknown(&composition, &overrides),
            [
                "The composed config is not fully checked: hydrust does not find the config group of the override '+experiment=[sub/missing]'"
            ]
        );
    }

    #[test]
    fn reports_a_second_self_entry() {
        let fixture = Fixture::new();
        fixture.write("conf/db/mysql.yaml", "port: 1\n");
        fixture.write(
            "conf/twice.yaml",
            "defaults:\n  - _self_\n  - db: mysql\n  - _self_\nname: app\n",
        );
        fixture.write(
            "conf/three_times.yaml",
            "defaults: [_self_, _self_, _self_]\n",
        );
        fixture.write(
            "conf/nested.yaml",
            "defaults:\n  - cache: twice\n  - _self_\n",
        );
        fixture.write(
            "conf/cache/twice.yaml",
            "defaults:\n  - _self_\n  - _self_\nttl: 1\n",
        );
        fixture.write(
            "conf/once_each.yaml",
            "defaults:\n  - _self_\n  - cache: once\n",
        );
        fixture.write("conf/cache/once.yaml", "defaults:\n  - _self_\nttl: 1\n");

        for (primary, path, second_self) in [
            ("twice", "conf/twice.yaml", range(3, 4, 10)),
            ("three_times", "conf/three_times.yaml", range(0, 19, 25)),
            ("nested", "conf/cache/twice.yaml", range(2, 4, 10)),
        ] {
            assert_eq!(
                errors(&fixture, primary, &[]),
                [
                    "Hydra rejects this runtime context: The defaults list has more than one `_self_` entry. Keep only one"
                ],
                "{primary}"
            );
            assert_eq!(
                composed(&fixture, primary, &[]).errors[0].cause,
                Cause::Entry {
                    path: fixture.path(path),
                    range: second_self,
                }
            );
        }
        assert_eq!(errors(&fixture, "once_each", &[]), [""; 0]);
    }
}
