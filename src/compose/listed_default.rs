//! One default of a defaults list, and the names that Hydra gives it.

use super::error::{Cause, OverrideFix};
use super::loaded_config::Inclusion;
use crate::config::{option_list, parent_group, unquote};
use crate::yaml::{GroupDefault, PackageHeader, normalize_config_path, resolve_config_path};

const GLOBAL: &str = "_global_";

/// The option, or options, that a group default selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Options {
    Null,
    One(String),
    Many(Vec<String>),
}

impl Options {
    /// Read the value of a `group=option` override.
    pub(super) fn from_override(value: &str) -> Self {
        match option_list(value) {
            Some(options) => Self::Many(options),
            None => Self::One(unquote(value.trim()).to_string()),
        }
    }
}

/// What a default names.
#[derive(Debug, Clone)]
pub(super) enum Target {
    /// `group: option`, with the group as it is written.
    Group {
        group: String,
        option: Option<String>,
    },
    /// A config by its path, as it is written.
    Config { path: String },
}

/// One default of a defaults list, with what Hydra needs from the config that holds it.
#[derive(Debug, Clone)]
pub(super) struct ListedDefault {
    pub(super) target: Target,
    /// The package after `@`, as it is written.
    pub(super) package: Option<String>,
    pub(super) optional: bool,
    /// The group of the config that holds the list.
    pub(super) parent_group: String,
    /// The package of the config that holds the list.
    pub(super) parent_package: String,
    pub(super) included_by: Inclusion,
    /// Where to report a problem with this default.
    pub(super) cause: Cause,
    /// What changed the option, when it is not the one the entry writes.
    pub(super) choice: Option<Cause>,
}

impl ListedDefault {
    /// A default that no config holds: the primary config, or a `+group=option` override.
    pub(super) fn at_root(target: Target, included_by: Inclusion, cause: Cause) -> Self {
        Self {
            target,
            package: None,
            optional: false,
            parent_group: String::new(),
            parent_package: String::new(),
            included_by,
            cause,
            choice: None,
        }
    }

    /// The override key of a group default. A config default has none.
    pub(super) fn choice_key(&self, legacy: bool) -> Option<String> {
        matches!(self.target, Target::Group { .. }).then(|| self.override_key(legacy))
    }

    /// What selects the config: a choice for the group, else the default itself.
    pub(super) fn choice_cause(&self) -> Cause {
        self.choice.as_ref().unwrap_or(&self.cause).clone()
    }

    pub(super) fn written_path(&self) -> &str {
        match &self.target {
            Target::Group { group, .. } => group,
            Target::Config { path } => path,
        }
    }

    pub(super) fn group_path(&self) -> String {
        match &self.target {
            Target::Group { group, .. } => resolve_config_path(&self.parent_group, group),
            Target::Config { .. } => {
                let config_path = self.config_path();
                parent_group(&config_path).to_string()
            }
        }
    }

    pub(super) fn name(&self) -> Option<&str> {
        match &self.target {
            Target::Group { option, .. } => option.as_deref(),
            Target::Config { path } => path.rsplit('/').next(),
        }
    }

    pub(super) fn config_path(&self) -> String {
        match &self.target {
            Target::Group { option, .. } => normalize_config_path(&format!(
                "{}/{}",
                self.group_path(),
                option.as_deref().unwrap_or_default()
            )),
            Target::Config { path } => resolve_config_path(&self.parent_group, path),
        }
    }

    /// The package Hydra gives a config with no `@package` and no header: its group as
    /// it is written in the entry.
    fn relative_package(&self) -> String {
        let written = self.written_path().trim_start_matches('/');
        let group = match &self.target {
            Target::Group { .. } => written,
            Target::Config { .. } => parent_group(written),
        };
        dotted(group)
    }

    fn default_package(&self) -> String {
        dotted(&self.group_path())
    }

    /// The package after `@`, with `_here_` and `_group_` resolved.
    pub(super) fn entry_package(&self) -> Option<String> {
        let package = self.package.as_deref()?;
        Some(if package == "_here_" {
            String::new()
        } else if package.contains("_group_") {
            format!(
                "{GLOBAL}.{}",
                package.replace("_group_", &self.default_package())
            )
        } else {
            package.to_string()
        })
    }

    /// The package of the header `header`, which Hydra reads from the root. Below
    /// `version_base="1.2"` (`legacy`), `_group_` is the group of the config.
    pub(super) fn header_package(&self, header: &PackageHeader, legacy: bool) -> Option<String> {
        let header = header.package.as_str();
        if legacy && header == "_group_" {
            return None;
        }
        let absolute = if header == GLOBAL || header.starts_with("_global_.") {
            header.to_string()
        } else {
            format!("{GLOBAL}.{header}")
        };
        Some(if legacy {
            absolute.replace("_group_", &self.default_package())
        } else {
            absolute
        })
    }

    /// The package the config is placed at. `header` is the package of its header.
    pub(super) fn final_package(&self, header: Option<String>, legacy: bool) -> String {
        let mut package = self
            .entry_package()
            .or(header)
            .unwrap_or_else(|| self.relative_package());
        if legacy && let Some(name) = self.name() {
            package = package.replace("_name_", name);
        }
        let joined = match (self.parent_package.as_str(), package.as_str()) {
            ("", _) => package,
            (parent, "") => parent.to_string(),
            (parent, package) => format!("{parent}.{package}"),
        };
        match joined.rfind(GLOBAL) {
            Some(index) => joined[index + GLOBAL.len()..]
                .trim_start_matches('.')
                .to_string(),
            None => joined,
        }
    }

    /// The key that an override names this default by: its group, and `@package` when
    /// the package is not the group.
    pub(super) fn override_key(&self, legacy: bool) -> String {
        let key = self.group_path();
        let final_package = self.final_package(None, legacy);
        if final_package == self.default_package() {
            key
        } else if final_package.is_empty() {
            format!("{key}@{GLOBAL}")
        } else {
            format!("{key}@{final_package}")
        }
    }

    pub(super) fn override_fixes(&self, header_applies: bool, legacy: bool) -> Vec<OverrideFix> {
        let written = self.written_path();
        let can_slash = !written.starts_with('/') && !self.parent_group.is_empty();
        let can_header = header_applies && !self.parent_package.is_empty();
        [(false, true), (true, false), (true, true)]
            .into_iter()
            .filter(|&(slash, header)| (!slash || can_slash) && (!header || can_header))
            .map(|(slash, header)| {
                let mut fixed = self.clone();
                let absolute_group = slash.then(|| format!("/{written}"));
                if let Some(group) = &absolute_group {
                    fixed.target = Target::Group {
                        group: group.clone(),
                        option: None,
                    };
                }
                if header {
                    fixed.parent_package = String::new();
                }
                OverrideFix {
                    key: fixed.override_key(legacy),
                    absolute_group,
                    global_header: header,
                }
            })
            .collect()
    }
}

/// The override key of `entry`, in a config of the group `parent_group` at `parent_package`.
pub(crate) fn override_key(
    entry: &GroupDefault,
    parent_group: &str,
    parent_package: &str,
    legacy: bool,
) -> String {
    let target = Target::Group {
        group: entry.group.text.clone(),
        option: None,
    };
    ListedDefault {
        package: entry.package.as_ref().map(|package| package.text.clone()),
        parent_group: parent_group.to_string(),
        parent_package: parent_package.to_string(),
        ..ListedDefault::at_root(target, Inclusion::Primary, Cause::Primary)
    }
    .override_key(legacy)
}

/// A group path as a package: `db/engine` gives `db.engine`.
///
/// As in Hydra, each `/` becomes a `.` and nothing else changes. So `../shared` gives
/// `...shared`, which places the config under three empty keys.
fn dotted(group: &str) -> String {
    group.trim_matches('/').replace('/', ".")
}
