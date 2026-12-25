//! What hydrust does not know about a composed config, and why.

use super::composition::Cause;
use super::order::MAX_CONFIGS;
use crate::context::Override;

/// A part of a launch that hydrust does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    pub cause: Cause,
    pub kind: UnknownKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownKind {
    /// Another diagnostic gives the reason.
    Reported,
    UnreadableRoot {
        root: String,
    },
    RootNotFound {
        root: String,
    },
    Wildcard,
    /// The override selects a group that only `ConfigStore` can have.
    GroupNotFound,
    ConfigNotFound {
        config_path: String,
    },
    DynamicDefault {
        text: String,
    },
    MalformedDefault,
    IncludeCycle {
        config_path: String,
    },
    TooManyConfigs,
    NotAMapping {
        config_path: String,
    },
    DeleteThroughInterpolation,
    /// Only the value at `path` is not known, and what is below it.
    MergeOntoInterpolation {
        path: Vec<String>,
        interpolation: String,
    },
}

impl Unknown {
    /// The only part of the config that this makes unknown. `None` if any part can be.
    pub fn path(&self) -> Option<&[String]> {
        match &self.kind {
            UnknownKind::MergeOntoInterpolation { path, .. } => Some(path),
            _ => None,
        }
    }

    /// The message for a launch with `overrides`. `None` if another diagnostic gives the reason.
    pub fn message(&self, overrides: &[Override]) -> Option<String> {
        use UnknownKind::*;
        let written = match self.cause {
            Cause::Override(index) => overrides.get(index).map(ToString::to_string),
            _ => None,
        }
        .unwrap_or_default();
        let reason = match &self.kind {
            Reported => return None,
            UnreadableRoot { root } if root.is_empty() => {
                "hydrust cannot read a root of 'hydra.searchpath'".to_string()
            }
            UnreadableRoot { root } => {
                format!("hydrust cannot read the search path root '{root}'")
            }
            RootNotFound { root } => format!("hydrust does not find the search path root '{root}'"),
            Wildcard => format!("the override '{written}' is not expanded"),
            GroupNotFound => {
                format!("hydrust does not find the config group of the override '{written}'")
            }
            ConfigNotFound { config_path } => {
                format!("hydrust does not find the config '{config_path}'")
            }
            DynamicDefault { text } => {
                format!("hydrust does not resolve '{text}' in a defaults list")
            }
            MalformedDefault => "hydrust cannot read this defaults-list entry".to_string(),
            IncludeCycle { config_path } => format!("the config '{config_path}' includes itself"),
            TooManyConfigs => format!("it loads more than {MAX_CONFIGS} configs"),
            NotAMapping { config_path } => format!("the config '{config_path}' is not a mapping"),
            DeleteThroughInterpolation => format!(
                "the override '{written}' goes through an interpolation that hydrust does not resolve"
            ),
            MergeOntoInterpolation {
                path,
                interpolation,
            } => {
                return Some(format!(
                    "'{}' is not checked in the composed config: it merges onto '{interpolation}', which hydrust does not resolve",
                    path.join(".")
                ));
            }
        };
        Some(format!(
            "The composed config is not fully checked: {reason}"
        ))
    }
}
