//! The diagnostics a document gets from the contexts it runs in.

use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, Range};

use super::diagnostic::diagnostic_in;
use super::unresolved_default::{is_selected, unresolved_defaults};
use crate::compose::compose;
use crate::config::OpenSet;
use crate::context::FileContexts;
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::document::Document;
use crate::yaml::{ParsedContent, inline_suppressions};

/// A document as the contexts see it: among the documents that are `open` in the editor.
pub struct DocumentContexts<'a> {
    pub contexts: &'a FileContexts,
    pub open: &'a OpenSet,
}

/// The invalid `run` and `fragment` directives, and the defaults-list entries that resolve
/// to no file in a context of the document.
pub(super) fn context_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    doc: Document,
    parsed: &ParsedContent,
    document: &DocumentContexts<'_>,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    let errors = document.contexts.errors.iter();
    diagnostics.extend(
        errors
            .filter(|error| !suppressions.contains(&error.rule))
            .map(|error| {
                diagnostic_in(
                    error.range,
                    error.rule.default_severity(),
                    Some(error.rule),
                    error.message.clone(),
                )
            }),
    );

    let Some(path) = doc.path(db) else {
        return diagnostics;
    };
    let text = doc.text(db);

    let rule = DiagnosticRule::UnresolvedDefault;
    let Some(defaults) = &parsed.defaults else {
        return diagnostics;
    };
    if suppressions.contains(&rule) {
        return diagnostics;
    }
    let ignored_on_line = |range: Range| {
        text.lines()
            .nth(range.start.line as usize)
            .is_some_and(|line| inline_suppressions(line).contains(&rule))
    };
    let mut reported: HashSet<(u32, u32, String)> = HashSet::new();
    let contexts = document.contexts.contexts.iter();
    for (context, origin) in contexts.zip(&document.contexts.origins) {
        let call = origin.python_call.as_ref();
        if call.is_some_and(|call| call.ignored.contains(&rule)) {
            continue;
        }
        let search_path = context.resolve(db, python, document.open);
        let Some(group) = context.group_of(db, document.open, &search_path, path) else {
            continue;
        };
        let composition = compose(db, python, context);
        for unresolved in unresolved_defaults(db, &search_path, document.open, &group, defaults) {
            let start = unresolved.range.start;
            let key = (start.line, start.character, unresolved.config_path.clone());
            if ignored_on_line(unresolved.range)
                || !is_selected(&composition, path, &unresolved)
                || !reported.insert(key)
            {
                continue;
            }
            diagnostics.push(diagnostic_in(
                unresolved.range,
                rule.default_severity(),
                Some(rule),
                unresolved.message(),
            ));
        }
    }
    diagnostics
}
