//! The diagnostics a document gets from the contexts it runs in.

use std::collections::HashSet;

use tower_lsp::lsp_types::Diagnostic;

use super::diagnostic::rule_diagnostic;
use super::unresolved_default::{is_selected, unresolved_defaults};
use crate::compose::compose;
use crate::config::{ConfigDocument, OpenDocuments};
use crate::context::{FileContext, FileContexts};
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::ParsedContent;
use crate::yaml::document::Document;

/// A document as the contexts see it: among the documents that are `open` in the editor.
pub struct DocumentContexts<'a> {
    pub contexts: &'a FileContexts,
    pub open: &'a dyn OpenDocuments,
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
            .map(|error| rule_diagnostic(error.range, error.rule, error.message.clone())),
    );

    let Some(path) = doc.path(db) else {
        return diagnostics;
    };

    let rule = DiagnosticRule::UnresolvedDefault;
    let Some(defaults) = &parsed.defaults else {
        return diagnostics;
    };
    if suppressions.contains(&rule) {
        return diagnostics;
    }
    let mut reported: HashSet<(u32, u32, String)> = HashSet::new();
    for FileContext { context, origin } in &document.contexts.contexts {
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
            if ConfigDocument::Open(doc).ignores(db, start.line, rule)
                || !is_selected(&composition, path, &unresolved)
                || !reported.insert(key)
            {
                continue;
            }
            diagnostics.push(rule_diagnostic(
                unresolved.range,
                rule,
                unresolved.message(),
            ));
        }
    }
    diagnostics
}
