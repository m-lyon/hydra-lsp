//! The diagnostics of a launch, each in the file that causes it: what Hydra rejects, what
//! hydrust does not compose, the defaults-list entries that resolve to no file, and the
//! `_target_` and argument rules on the composed config.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Diagnostic, Range};

use super::composed::composed_diagnostics;
use super::launch_diagnostic::{LaunchDiagnostic, Place};
use super::unresolved_default::{is_selected, unresolved_defaults};
use crate::compose::{Cause, ComposeErrorKind, Composition, Inclusion, NotComposed, compose};
use crate::config::{Context, EditorOpen, Override, parent_group, same_path};
use crate::context::FileContext;
use crate::ide::launches::launch_label;
use crate::launch_code::PythonCall;
use crate::python::environment::PythonConfig;
use crate::rules::{DiagnosticRule, RuleSeverities};
use crate::yaml::{DefaultsList, InstantiateDefaults};

/// One composed launch and its diagnostics.
pub struct LaunchCheck {
    pub context: Context,
    /// See [`crate::context::ContextOrigin::python_call`].
    pub python_call: Option<PythonCall>,
    pub composition: Arc<Composition>,
    pub diagnostics: Vec<LaunchDiagnostic>,
}

impl LaunchCheck {
    /// The positions of the `_target_` keys of the file `path` that this launch covers. A key
    /// that another config or an override replaces is one of them: the launch does not
    /// build it.
    pub fn composed_targets(&self, path: &SystemPath) -> Vec<(u32, u32)> {
        if !self.composition.is_checked() {
            return Vec::new();
        }
        self.composition
            .loaded_targets
            .iter()
            .filter_map(|source| self.composition.location(*source))
            .filter(|(file, _)| same_path(file, path))
            .map(|(_, range)| (range.start.line, range.start.character))
            .collect()
    }

    /// Whether Hydra rejects the launch.
    pub fn is_rejected(&self) -> bool {
        !self.composition.errors.is_empty()
    }

    /// The range of the defaults-list entry in the file `holder` that makes the launch load
    /// the file `path`.
    pub fn entry_loading(&self, holder: &SystemPath, path: &SystemPath) -> Option<Range> {
        let composition = &self.composition;
        let config = composition.configs_at(path).next()?;
        composition
            .inclusion_chain(config)
            .into_iter()
            .find_map(|inclusion| match inclusion {
                Inclusion::Entry { config, entry, .. }
                    if same_path(&composition.config(*config).path, holder) =>
                {
                    Some(*entry)
                }
                _ => None,
            })
    }
}

/// Compose `launch` and find its diagnostics. A diagnostic that an `ignore` comment or a
/// file header turns off in the file that causes it is left out.
pub fn check_launch(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    launch: &FileContext,
    defaults: InstantiateDefaults,
    rule_levels: &RuleSeverities,
) -> LaunchCheck {
    let FileContext { context, origin } = launch;
    let composition = compose(db, python, context);
    let python_call = origin.python_call.clone();
    // The launches of a wildcard option get one message, with the override as the project
    // file writes it.
    let overrides = origin.pattern.as_deref().unwrap_or(&context.overrides);

    let mut diagnostics = Vec::new();
    diagnostics.extend(sweep_function(&composition, overrides));
    diagnostics.extend(compose_errors(
        &composition,
        overrides,
        python_call.as_ref(),
    ));
    diagnostics.extend(composition.unknown.iter().filter_map(|unknown| {
        let message = unknown.message(overrides)?;
        let place = place_of(&unknown.cause);
        Some(LaunchDiagnostic::new(place, unknown.rule(), message))
    }));
    if composition.is_composed() {
        diagnostics.extend(unresolved_entries(db, python, context, &composition));
    }
    let check_types = !rule_levels.is_off(DiagnosticRule::InvalidArgumentType);
    let composed = composed_diagnostics(db, python, context, defaults, check_types);
    diagnostics.extend(composed.iter().cloned());

    diagnostics.retain(|found| !ignored_where_caused(db, &composition, found));
    if let Some(call) = &python_call {
        diagnostics.retain(|found| {
            !DiagnosticRule::of(&found.diagnostic).is_some_and(|rule| call.ignored.contains(&rule))
        });
        for found in &mut diagnostics {
            if found.place == Place::Launch {
                let message = &mut found.diagnostic.message;
                *message = format!("{message} (from {call})");
            }
        }
    }
    LaunchCheck {
        context: context.clone(),
        python_call,
        composition,
        diagnostics,
    }
}

/// The override that calls a sweep function, which keeps the launch from being composed.
fn sweep_function(composition: &Composition, overrides: &[Override]) -> Option<LaunchDiagnostic> {
    let Some(NotComposed::SweepFunction { index, function }) = &composition.not_composed else {
        return None;
    };
    Some(LaunchDiagnostic::new(
        Place::Launch,
        DiagnosticRule::UnsupportedOverride,
        format!(
            "The override `{}` calls the sweep function `{function}()`, which hydrust does not read: this runtime context is not composed",
            overrides[*index]
        ),
    ))
}

/// What Hydra rejects in the launch, which `python_call` states if it is given.
fn compose_errors(
    composition: &Composition,
    overrides: &[Override],
    python_call: Option<&PythonCall>,
) -> Vec<LaunchDiagnostic> {
    // The option that the command line selects can also select the group of an override.
    let can_select_group = python_call.is_some_and(|call| call.is_main)
        && composition
            .errors
            .iter()
            .any(|error| matches!(error.kind, ComposeErrorKind::MissingChoice { .. }));
    let can_be_selected = |kind: &ComposeErrorKind| {
        matches!(
            kind,
            ComposeErrorKind::OverrideWithoutDefault {
                selected_later: false,
                ..
            }
        )
    };
    composition
        .errors
        .iter()
        .filter(|error| !(can_select_group && can_be_selected(&error.kind)))
        .map(|error| {
            let place = place_of(&error.cause);
            let message = error.message(overrides);
            let (rule, message) = match (&error.kind, python_call) {
                // The command line of the program can select the option.
                (ComposeErrorKind::MissingChoice { key }, Some(call)) if call.is_main => (
                    DiagnosticRule::MissingDefault,
                    format!(
                        "No option is selected for `{key}`, so the runtime context of `@hydra.main` at {call} is not checked: add a `run` directive with `{key}=<option>` to the primary config"
                    ),
                ),
                (ComposeErrorKind::MissingChoice { .. }, Some(call)) if place != Place::Launch => (
                    DiagnosticRule::InvalidRuntimeContext,
                    format!("{message} (from {call})"),
                ),
                _ => (DiagnosticRule::InvalidRuntimeContext, message),
            };
            LaunchDiagnostic::new(place, rule, message)
        })
        .collect()
}

/// The entries of the defaults lists of the launch that resolve to no file.
fn unresolved_entries(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    context: &Context,
    composition: &Composition,
) -> Vec<LaunchDiagnostic> {
    let open = EditorOpen::new(db);
    let search_path = context.resolve(db, python, &open);
    let mut found = Vec::new();
    let mut checked: Vec<(&SystemPathBuf, &str, DefaultsList)> = Vec::new();
    for config in &composition.configs {
        let Some(defaults) = config.defaults(db) else {
            continue;
        };
        let group = parent_group(&config.config_path);
        // One Python file can store several configs.
        let is_checked = checked
            .iter()
            .any(|(path, checked_group, checked_defaults)| {
                same_path(path, &config.path)
                    && *checked_group == group
                    && *checked_defaults == defaults
            });
        if is_checked {
            continue;
        }
        let unresolved = unresolved_defaults(db, &search_path, &open, group, &defaults)
            .into_iter()
            .filter(|unresolved| is_selected(composition, &config.path, unresolved));
        found.extend(unresolved.map(|unresolved| {
            let place = Place::File {
                path: config.path.clone(),
                range: unresolved.range,
            };
            LaunchDiagnostic::new(
                place,
                DiagnosticRule::UnresolvedDefault,
                unresolved.message(),
            )
        }));
        checked.push((&config.path, group, defaults));
    }
    found
}

fn place_of(cause: &Cause) -> Place {
    match cause {
        Cause::Entry { path, range } => Place::File {
            path: path.clone(),
            range: *range,
        },
        Cause::Override(_) | Cause::Primary => Place::Launch,
    }
}

fn ignored_where_caused(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    found: &LaunchDiagnostic,
) -> bool {
    let Place::File { path, range } = &found.place else {
        return false;
    };
    let Some(rule) = DiagnosticRule::of(&found.diagnostic) else {
        return false;
    };
    let Some(document) = composition.document_at(path) else {
        return false;
    };
    let parsed = document.parsed(db);
    let in_header = parsed
        .result()
        .is_ok_and(|parsed| parsed.file_suppressions.contains(&rule));
    in_header || document.ignores(db, range.start.line, rule)
}

/// Name the launch in each argument diagnostic that another checked launch of the same
/// file does not give.
pub fn label_disagreements(checks: &mut [LaunchCheck]) {
    let key = |path: &SystemPath, diagnostic: &Diagnostic| {
        (
            path.as_str().to_string(),
            (
                diagnostic.range.start.line,
                diagnostic.range.start.character,
            ),
            diagnostic.message.clone(),
        )
    };
    let mut given: HashMap<_, usize> = HashMap::new();
    let mut checking: HashMap<String, usize> = HashMap::new();
    for check in checks.iter() {
        if !check.composition.is_checked() {
            continue;
        }
        let mut paths: Vec<&str> = check
            .composition
            .configs
            .iter()
            .map(|config| config.path.as_str())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        for path in paths {
            *checking.entry(path.to_string()).or_default() += 1;
        }
        let keys: HashSet<_> = check
            .diagnostics
            .iter()
            .filter_map(|found| match &found.place {
                Place::File { path, .. } if found.argument => Some(key(path, &found.diagnostic)),
                _ => None,
            })
            .collect();
        for key in keys {
            *given.entry(key).or_default() += 1;
        }
    }
    for check in checks.iter_mut() {
        let label = launch_label(&check.context);
        for found in &mut check.diagnostics {
            let Place::File { path, .. } = &found.place else {
                continue;
            };
            if !found.argument {
                continue;
            }
            let count = given.get(&key(path, &found.diagnostic)).copied();
            if count < checking.get(path.as_str()).copied() {
                found.diagnostic.message =
                    format!("{} (runtime context: {label})", found.diagnostic.message);
            }
        }
    }
}
