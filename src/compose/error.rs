//! The reasons why Hydra rejects a launch.

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::Range;

use crate::config::Override;
use crate::yaml::SELF_ENTRY;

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
                format!("The defaults list has more than one `{SELF_ENTRY}` entry. Keep only one")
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
