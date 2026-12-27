//! The diagnostics a document gets from the contexts it runs in.

use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Range};

use super::diagnostic_in;
use super::launch::launch_diagnostics;
use super::unresolved_default::unresolved_defaults;
use crate::compose::{OpenDocuments, OpenSet};
use crate::context::{FileContexts, ProjectFile, WildcardOptions, file_contexts};
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{ParsedContent, inline_suppressions};

/// A document as the contexts see it: among the documents that are `open` in the editor.
pub struct DocumentContexts<'a> {
    pub contexts: &'a FileContexts,
    pub open: &'a OpenSet,
}

/// The contexts of the document `doc`: from its `run` directives, else from `project`.
/// A document that does not parse has none. `None` when `doc` has no path.
pub fn document_file_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    project: Option<&ProjectFile>,
    wildcards: WildcardOptions,
    doc: Document,
) -> Option<FileContexts> {
    let path = doc.path(db)?;
    let parsed = parsed_yaml(db, doc);
    let run_directives = match parsed.result() {
        Ok(parsed) => parsed.run_directives.as_slice(),
        Err(_) => &[],
    };
    Some(file_contexts(
        db,
        python,
        open,
        project,
        wildcards,
        path,
        run_directives,
    ))
}

/// The `run` directives that give no context, the launches that Hydra rejects, and the
/// defaults-list entries that resolve to no file in a context of the document.
pub(super) fn context_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    doc: Document,
    parsed: &ParsedContent,
    document: &DocumentContexts<'_>,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    let rule = DiagnosticRule::InvalidHydraParameter;
    if !suppressions.contains(&rule) {
        diagnostics.extend(document.contexts.errors.iter().map(|error| {
            diagnostic_in(
                error.range,
                DiagnosticSeverity::ERROR,
                Some(rule),
                error.message.clone(),
            )
        }));
    }

    let Some(path) = doc.path(db) else {
        return diagnostics;
    };
    let text = doc.text(db);
    diagnostics.extend(launch_diagnostics(
        db,
        python,
        path,
        text,
        document,
        suppressions,
    ));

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
    for context in &document.contexts.contexts {
        let search_path = context.resolve(db, python, document.open);
        let Some(group) = context.group_of(db, document.open, &search_path, path) else {
            continue;
        };
        for unresolved in unresolved_defaults(db, &search_path, document.open, &group, defaults) {
            let start = unresolved.range.start;
            let key = (start.line, start.character, unresolved.config_path.clone());
            if ignored_on_line(unresolved.range) || !reported.insert(key) {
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
