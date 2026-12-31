//! The configs that `ConfigStore` calls store.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use ruff_text_size::TextSize;

use crate::config::{ComposedNode, parent_group, strip_extension};
use crate::python::location::PythonLocation;
use crate::yaml::{ConfigNode, DefaultsList, PackageHeader, normalize_config_path};

/// A call that stores a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCall {
    pub location: PythonLocation,
    /// From the workspace root, with `/` separators.
    pub(super) shown_path: String,
}

impl fmt::Display for StoreCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let line = self.location.range.start.line + 1;
        write!(f, "{}:{line}", self.shown_path)
    }
}

/// A config that a call stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConfig {
    /// The group and the name, such as `db/mysql`.
    pub config_path: String,
    pub package: Option<PackageHeader>,
    pub call: StoreCall,
    /// The dataclass that the config is made of.
    pub class: Option<PythonLocation>,
    /// `None` if hydrust cannot read it.
    pub node: Option<ComposedNode>,
    /// The class that hydrust cannot read `node` for, because Python can use another definition of
    /// it.
    pub unclear_class: Option<String>,
    /// `node` as a YAML file writes it.
    pub tree: Option<ConfigNode>,
    pub defaults: Option<DefaultsList>,
}

impl StoredConfig {
    /// Where the content of the config is: its dataclass, else the call.
    pub fn definition(&self) -> &PythonLocation {
        self.class.as_ref().unwrap_or(&self.call.location)
    }
}

/// A call whose group or name hydrust cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnreadCall {
    pub(super) call: StoreCall,
    pub(super) group: Option<String>,
    pub(super) name: Option<String>,
}

impl UnreadCall {
    fn can_store(&self, config_path: &str) -> bool {
        let name = config_path.rsplit('/').next();
        self.group
            .as_deref()
            .is_none_or(|group| group == parent_group(config_path))
            && self.name.as_deref().is_none_or(|own| Some(own) == name)
    }
}

/// When a statement runs, from what hydrust can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Time {
    /// In its place in the file.
    InOrder,
    /// In its place in the file, or never. For a file that an earlier import can have run, also
    /// before its place.
    Maybe,
    /// The function that holds it can run at any time.
    Unordered,
}

/// A call that can give a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub(super) config: Arc<StoredConfig>,
    /// The start of the block of statements that holds the call.
    pub(super) block: TextSize,
    pub(super) time: Time,
    /// Whether an import that always runs loads the file of the call.
    pub(super) is_imported: bool,
}

/// The configs that a set of `store` calls gives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigStore {
    /// The calls that can give each config. Hydra uses only one of them.
    pub(super) configs: BTreeMap<String, Vec<Candidate>>,
    pub(super) unread: Vec<UnreadCall>,
    /// Every call of the workspace, for a config that this store does not have.
    pub(super) workspace: Option<Arc<ConfigStore>>,
    /// The file of the launch, from the workspace root. Empty for the store of the workspace.
    pub(super) entry: String,
    /// Whether `ConfigStore` support is off.
    pub(super) is_off: bool,
    /// The imported modules whose installed packages are not searched yet. They can store any
    /// config.
    pub(super) unsearched: BTreeSet<String>,
}

/// What a [`ConfigStore`] has for a config path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Config(Arc<StoredConfig>),
    /// Several calls store the config, and hydrust does not know which one is the last.
    Several(Vec<Arc<StoredConfig>>),
    /// hydrust does not know if the code of the launch runs the calls.
    NotImported {
        configs: Vec<Arc<StoredConfig>>,
        /// The file of the launch.
        entry: String,
    },
    /// The call has a group or a name that hydrust cannot read, and it can store the config.
    Possible(StoreCall),
    /// The search of the installed packages still runs. The configs are those of the other code.
    NotSearched(Vec<Arc<StoredConfig>>),
}

impl Stored {
    /// The configs that it can be, of those that hydrust can read.
    pub(crate) fn into_configs(self) -> Vec<Arc<StoredConfig>> {
        match self {
            Self::Config(config) => vec![config],
            Self::Several(configs)
            | Self::NotImported { configs, .. }
            | Self::NotSearched(configs) => configs,
            Self::Possible(_) => Vec::new(),
        }
    }
}

impl ConfigStore {
    pub(crate) fn is_off(&self) -> bool {
        self.is_off
    }

    pub(super) fn unsearched(&self) -> &BTreeSet<String> {
        &self.unsearched
    }

    /// Whether the search of the installed packages can add configs, or replace them.
    pub(crate) fn can_change(&self) -> bool {
        !self.unsearched.is_empty()
    }

    pub(crate) fn find(&self, config_path: &str) -> Option<Stored> {
        let found = self.find_searched(config_path);
        if self.can_change() {
            let configs = found.map_or(Vec::new(), Stored::into_configs);
            return Some(Stored::NotSearched(configs));
        }
        found
    }

    fn find_searched(&self, config_path: &str) -> Option<Stored> {
        let config_path = strip_extension(config_path);
        let not_imported = |configs| Stored::NotImported {
            configs,
            entry: self.entry.clone(),
        };
        let configs: Vec<Arc<StoredConfig>> = self
            .configs
            .get(config_path)
            .into_iter()
            .flatten()
            .map(|candidate| candidate.config.clone())
            .collect();
        match configs.as_slice() {
            [] => {}
            [config] if self.configs[config_path][0].is_imported => {
                return Some(Stored::Config(config.clone()));
            }
            [_] => return Some(not_imported(configs)),
            _ => return Some(Stored::Several(configs)),
        }
        let unread = self.unread.iter();
        if let Some(unread) = unread.into_iter().find(|call| call.can_store(config_path)) {
            return Some(Stored::Possible(unread.call.clone()));
        }
        Some(match self.workspace.as_ref()?.find(config_path)? {
            Stored::Config(config) => not_imported(vec![config]),
            Stored::Several(configs) | Stored::NotImported { configs, .. } => not_imported(configs),
            other => other,
        })
    }

    pub(crate) fn has_group(&self, group: &str) -> bool {
        let prefix = format!("{group}/");
        !group.is_empty()
            && self.configs.iter().any(|(path, candidates)| {
                path.starts_with(&prefix) && candidates.iter().any(|found| found.is_imported)
            })
    }

    /// A call of the workspace that stores a config in `group` or below it.
    pub(crate) fn call_below(&self, group: &str) -> Option<&StoreCall> {
        let prefix = format!("{group}/");
        let mut stored = self.configs.iter();
        stored
            .find(|(path, _)| path.starts_with(&prefix))
            .and_then(|(_, candidates)| Some(&candidates.first()?.config.call))
            .or_else(|| self.workspace.as_ref()?.call_below(group))
    }

    pub(crate) fn can_have_group(&self, group: &str) -> bool {
        let prefix = format!("{group}/");
        !group.is_empty() && self.configs.keys().any(|path| path.starts_with(&prefix))
            || self.unread.iter().any(|unread| {
                unread.group.as_deref().is_none_or(|stored| {
                    stored == group
                        || stored
                            .strip_prefix(group)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
            || self
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.can_have_group(group))
    }

    /// Every call that hydrust knows, with its group if hydrust can read it.
    pub(crate) fn calls(&self) -> Vec<(&StoreCall, Option<&str>)> {
        let read = self.configs.values().flatten().map(|candidate| {
            let config = &candidate.config;
            (&config.call, Some(parent_group(&config.config_path)))
        });
        let unread = self.unread.iter();
        let unread = unread.map(|unread| (&unread.call, unread.group.as_deref()));
        let mut calls: Vec<_> = read.chain(unread).collect();
        calls.extend(self.workspace.iter().flat_map(|store| store.calls()));
        calls
    }

    /// The calls with a group or a name that hydrust cannot read, which can be `path` or, with
    /// `is_group`, a part of the group `path`.
    pub(crate) fn unread_calls(&self, path: &str, is_group: bool) -> Vec<&StoreCall> {
        let unread = self.unread.iter().filter(|call| match is_group {
            true => call.group.is_none(),
            false => call.can_store(path),
        });
        let mut calls: Vec<_> = unread.map(|unread| &unread.call).collect();
        let workspace = self.workspace.iter();
        calls.extend(workspace.flat_map(|store| store.unread_calls(path, is_group)));
        calls
    }

    /// The names of the configs of `group`.
    pub(crate) fn options(&self, group: &str) -> impl Iterator<Item = &str> {
        self.paths_below(group).filter(|name| !name.contains('/'))
    }

    /// The names of the groups directly in `group`. They can repeat.
    pub(crate) fn groups(&self, group: &str) -> impl Iterator<Item = &str> {
        self.paths_below(group)
            .filter_map(|path| Some(path.split_once('/')?.0))
    }

    fn paths_below(&self, group: &str) -> impl Iterator<Item = &str> {
        let prefix = match normalize_config_path(group) {
            group if group.is_empty() => group,
            group => format!("{group}/"),
        };
        self.configs
            .iter()
            .filter(|(_, candidates)| candidates.iter().any(|found| found.is_imported))
            .filter_map(move |(path, _)| path.strip_prefix(&prefix))
    }

    /// Whether the code of two launches stores the same configs.
    pub(crate) fn has_same_configs(&self, other: &Self) -> bool {
        self.configs == other.configs && self.unread == other.unread
    }

    /// Add a call that runs after the calls of this store. Returns whether it replaces a call
    /// that a later import can run again.
    pub(super) fn add(&mut self, candidate: Candidate) -> bool {
        let path = candidate.config.config_path.clone();
        let known = self.configs.entry(path).or_default();
        let location = &candidate.config.call.location;
        let replaces_maybe = candidate.time == Time::InOrder
            && known.iter().any(|earlier| earlier.time == Time::Maybe);
        known.retain(|earlier| {
            let is_same_block = earlier.block == candidate.block
                && earlier.config.call.location.file == location.file;
            let is_replaced = candidate.time == Time::InOrder && earlier.time != Time::Unordered;
            !is_same_block && !is_replaced
        });
        known.push(candidate);
        replaces_maybe
    }

    /// Set that the functions which hold a call ran before now, or do not run.
    pub(super) fn end_functions(&mut self) {
        for candidate in self.configs.values_mut().flatten() {
            candidate.time = candidate.time.min(Time::Maybe);
        }
    }

    /// Keep one of the calls that give an equal config.
    pub(super) fn merge_equal(&mut self) {
        for candidates in self.configs.values_mut() {
            let mut kept: Vec<Candidate> = Vec::new();
            for candidate in candidates.drain(..) {
                let same = kept
                    .iter_mut()
                    .find(|known| is_equal(&known.config, &candidate.config));
                match same {
                    Some(known) => known.is_imported |= candidate.is_imported,
                    None => kept.push(candidate),
                }
            }
            *candidates = kept;
        }
    }
}

fn is_equal(one: &StoredConfig, other: &StoredConfig) -> bool {
    let package = |config: &StoredConfig| {
        let header = config.package.as_ref();
        header.map(|header| header.package.clone())
    };
    one.class.is_some()
        && one.class == other.class
        && one.node == other.node
        && package(one) == package(other)
}
