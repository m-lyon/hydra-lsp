//! The diagnostics for a launch that Hydra rejects, and for a launch that hydrust does not
//! compose.

use std::collections::HashSet;

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{Diagnostic, Range};

use super::context::DocumentContexts;
use super::diagnostic_in;
use crate::compose::{Cause, NotComposed, compose, same_path};
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::inline_suppressions;

/// Compose each context of the document at `path` and report what Hydra rejects.
///
/// A problem that an entry of this document causes is on the entry. A problem that an
/// override causes is on the `run` directive that declares the launch, or at the start of
/// the document when the project file or the command line declares it. A problem that an
/// entry of another file causes is not reported here.
pub(super) fn launch_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    path: &SystemPath,
    text: &str,
    document: &DocumentContexts<'_>,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let invalid = DiagnosticRule::InvalidLaunch;
    let unsupported = DiagnosticRule::UnsupportedOverride;
    if suppressions.contains(&invalid) && suppressions.contains(&unsupported) {
        return Vec::new();
    }
    let ignored_on_line = |range: Range, rule: DiagnosticRule| {
        text.lines()
            .nth(range.start.line as usize)
            .is_some_and(|line| inline_suppressions(line).contains(&rule))
    };
    let mut diagnostics = Vec::new();
    let mut reported: HashSet<(u32, u32, String)> = HashSet::new();
    let mut report = |range: Range, rule: DiagnosticRule, message: String| {
        let key = (range.start.line, range.start.character, message.clone());
        if suppressions.contains(&rule) || !reported.insert(key) {
            return;
        }
        diagnostics.push(diagnostic_in(
            range,
            rule.default_severity(),
            Some(rule),
            message,
        ));
    };

    let contexts = document.contexts;
    for (index, context) in contexts.contexts.iter().enumerate() {
        let origin = contexts.origins.get(index);
        let declared_at = origin
            .and_then(|origin| origin.directive)
            .unwrap_or_default();
        // The launches of a wildcard option get one message, with the override as the
        // project file writes it.
        let overrides = origin
            .and_then(|origin| origin.pattern.as_deref())
            .unwrap_or(&context.overrides);
        let composition = compose(db, python, document.open, context);
        if let Some(NotComposed::SweepFunction { index, function }) = &composition.not_composed {
            report(
                declared_at,
                unsupported,
                format!(
                    "The override `{}` calls the sweep function `{function}()`, which hydrust does not read: this launch is not composed",
                    overrides[*index]
                ),
            );
        }
        for error in &composition.errors {
            let range = match &error.cause {
                Cause::Entry { path: file, range } if same_path(file, path) => {
                    if ignored_on_line(*range, invalid) {
                        continue;
                    }
                    *range
                }
                Cause::Entry { .. } => continue,
                Cause::Override(_) | Cause::Primary => declared_at,
            };
            report(range, invalid, error.message(overrides));
        }
    }
    diagnostics
}
