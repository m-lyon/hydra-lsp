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
