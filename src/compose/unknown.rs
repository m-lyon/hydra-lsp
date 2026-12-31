//! What hydrust does not know about a composed config, and why.

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::Range;

use super::error::Cause;
use crate::config::{Override, same_path};
use crate::rules::DiagnosticRule;
use crate::yaml::MAX_DEPTH;

/// A launch that loads more configs than this is not composed to the end.
pub(crate) const MAX_CONFIGS: usize = 2000;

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
    /// A pattern of the project file, which other launches expand.
    Pattern,
    Wildcard,
    /// The override selects a group that only `ConfigStore` can have.
    GroupNotFound,
    /// An entry of a defaults list, which the `unresolved-default` rule reports.
    DefaultNotFound,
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
    DeepPackage {
        config_path: String,
    },
    /// The content of a stored config.
    StoredNotRead {
        config_path: String,
        call: String,
    },
    /// Python can use another definition of the class that gives the content of a stored config.
    StoredClassUnclear {
        config_path: String,
        call: String,
        class: String,
    },
    /// Several calls store the config.
    StoredTwice {
        config_path: String,
        calls: Vec<String>,
    },
    /// hydrust does not know if the launch runs one of the calls that store the config.
    StoredNotImported {
        config_path: String,
        calls: Vec<String>,
        entry: String,
    },
    /// The call can store the config that the launch needs.
    StoredNameNotRead {
        config_path: String,
        call: String,
    },
    /// The search of the installed packages, which can store the config, still runs.
    NotSearched,
    DeleteThroughInterpolation,
    /// Only the value at `path` is not known, and what is below it.
    MergeOntoInterpolation {
        path: Vec<String>,
        interpolation: String,
    },
    /// The override sets the value at `path`, or selects a stored config that hydrust did not
    /// read.
    ValueOrGroup {
        path: Vec<String>,
    },
}

impl Unknown {
    /// The only part of the config that this makes unknown. `None` if any part can be.
    pub fn path(&self) -> Option<&[String]> {
        match &self.kind {
            UnknownKind::MergeOntoInterpolation { path, .. }
            | UnknownKind::ValueOrGroup { path } => Some(path),
            _ => None,
        }
    }

    /// Whether any part of the config can be unknown.
    pub(super) fn affects_all(&self) -> bool {
        self.path().is_none()
    }

    /// Whether a defaults-list entry at `range` of the file `path` selects a config that no
    /// root has.
    pub fn is_default_not_found(&self, path: &SystemPath, range: Range) -> bool {
        self.kind == UnknownKind::DefaultNotFound
            && matches!(
                &self.cause,
                Cause::Entry { path: file, range: entry }
                    if same_path(file, path) && entry.start <= range.start && range.end <= entry.end
            )
    }

    pub fn rule(&self) -> DiagnosticRule {
        match self.kind {
            UnknownKind::StoredClassUnclear { .. }
            | UnknownKind::StoredTwice { .. }
            | UnknownKind::StoredNotImported { .. } => DiagnosticRule::NotStaticallyKnown,
            _ => DiagnosticRule::IncompleteRuntimeContext,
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
            Reported | DefaultNotFound | NotSearched => return None,
            UnreadableRoot { root } if root.is_empty() => {
                "hydrust cannot read a root of 'hydra.searchpath'".to_string()
            }
            UnreadableRoot { root } => {
                format!("hydrust cannot read the search path root '{root}'")
            }
            RootNotFound { root } => format!("hydrust does not find the search path root '{root}'"),
            Pattern => format!(
                "the override '{written}' is not expanded. To check the config files that it matches together with this config, open them"
            ),
            Wildcard => format!("the override '{written}' is not expanded"),
            GroupNotFound => {
                format!("hydrust does not find the config group of the override '{written}'")
            }
            DynamicDefault { text } => {
                format!("hydrust does not resolve '{text}' in a defaults list")
            }
            MalformedDefault => "hydrust cannot read this defaults-list entry".to_string(),
            IncludeCycle { config_path } => format!("the config '{config_path}' includes itself"),
            TooManyConfigs => format!("it loads more than {MAX_CONFIGS} configs"),
            NotAMapping { config_path } => format!("the config '{config_path}' is not a mapping"),
            DeepPackage { config_path } => {
                format!("the package of the config '{config_path}' has more than {MAX_DEPTH} keys")
            }
            StoredNotRead { config_path, call } => {
                format!(
                    "hydrust cannot read the content of the stored config '{config_path}' ({call})"
                )
            }
            StoredClassUnclear {
                config_path,
                call,
                class,
            } => format!(
                "hydrust does not know which definition of '{class}' the stored config '{config_path}' uses ({call})"
            ),
            StoredTwice { config_path, calls } => format!(
                "hydrust does not know which call stores the config '{config_path}' last ({})",
                calls.join(", ")
            ),
            StoredNotImported {
                config_path,
                calls,
                entry,
            } => {
                format!(
                    "hydrust does not know if {entry} imports the code that stores the config '{config_path}' ({})",
                    calls.join(", ")
                )
            }
            StoredNameNotRead { config_path, call } => format!(
                "hydrust does not find the config '{config_path}', and cannot read the name of the config that {call} stores"
            ),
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
            ValueOrGroup { path } => {
                return Some(format!(
                    "'{}' is not checked in the composed config: hydrust does not know if the override '{written}' selects a config from `ConfigStore`",
                    path.join(".")
                ));
            }
        };
        Some(format!(
            "The composed config is not fully checked: {reason}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::{app, composed, unknown};
    use crate::yaml::test_support::range;

    #[test]
    fn each_part_that_is_not_read_has_a_reason() {
        let fixture = app();
        fixture.write("conf/list.yaml", "[1, 2]\n");
        fixture.write("conf/cycle.yaml", "defaults: [cycle]\n");
        let package = vec!["a"; 129].join(".");
        fixture.write("conf/deep.yaml", &format!("# @package {package}\nx: 1\n"));
        let entry = Cause::Entry {
            path: fixture.path("conf/partial.yaml"),
            range: Range::default(),
        };
        for (default, overrides, cause, reason) in [
            (
                "db: mysql",
                &["db=*"][..],
                Cause::Override(0),
                "the override 'db=*' is not expanded",
            ),
            (
                "db: mysql",
                &["+model/encoder=vit"],
                Cause::Override(0),
                "hydrust does not find the config group of the override '+model/encoder=vit'",
            ),
            (
                "deep",
                &[],
                entry.clone(),
                "the package of the config 'deep' has more than 128 keys",
            ),
            (
                "db: ${name}",
                &[],
                entry.clone(),
                "hydrust does not resolve '${name}' in a defaults list",
            ),
            (
                "${name}/x",
                &[],
                entry.clone(),
                "hydrust does not resolve '${name}/x' in a defaults list",
            ),
            (
                "{db: mysql, a: b}",
                &[],
                entry.clone(),
                "hydrust cannot read this defaults-list entry",
            ),
            (
                "list",
                &[],
                entry.clone(),
                "the config 'list' is not a mapping",
            ),
        ] {
            fixture.write(
                "conf/partial.yaml",
                &format!("defaults:\n  - {default}\nname: app\n"),
            );
            let composition = composed(&fixture, "partial", overrides);

            assert_eq!(
                unknown(&composition, overrides),
                [format!(
                    "The composed config is not fully checked: {reason}"
                )]
            );
            let expected = match cause {
                Cause::Entry { path, .. } => Cause::Entry {
                    path,
                    range: range(1, 4, 4 + default.len() as u32),
                },
                cause => cause,
            };
            assert_eq!(composition.unknown[0].cause, expected, "{default}");
            assert!(!composition.is_mostly_known());
        }

        let composition = composed(&fixture, "cycle", &[]);
        assert_eq!(
            unknown(&composition, &[]),
            ["The composed config is not fully checked: the config 'cycle' includes itself"]
        );
        // These have a diagnostic of their own.
        for overrides in [["db=oracle"], ["db=null"]] {
            let composition = composed(&fixture, "config", &overrides);
            assert!(!composition.is_complete());
            assert_eq!(unknown(&composition, &overrides), [""; 0]);
        }
    }
}
