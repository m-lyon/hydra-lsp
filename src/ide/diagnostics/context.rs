//! The diagnostics a document gets from the contexts it runs in.

use std::collections::HashSet;

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Range};

use super::diagnostic_in;
use super::unresolved_default::unresolved_defaults;
use crate::compose::OpenDocuments;
use crate::context::{FileContexts, ProjectFile, file_contexts};
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::document::{DocumentInput, parsed_yaml};
use crate::yaml::{ParsedContent, inline_suppressions};

/// A document as the contexts see it: the config file at `path`, among the documents that
/// are `open` in the editor.
pub struct DocumentContexts<'a> {
    /// The absolute path of the document.
    pub path: &'a SystemPath,
    pub contexts: &'a FileContexts,
    pub open: &'a dyn OpenDocuments,
}

/// The contexts of the document `input`, which is the config file at `path`: from its
/// `run` directives, else from `project`. A document that does not parse has none.
pub fn document_file_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    project: Option<&ProjectFile>,
    path: &SystemPath,
    input: DocumentInput,
) -> FileContexts {
    let parsed = parsed_yaml(db, input);
    let run_directives = match parsed.result() {
        Ok(parsed) => parsed.run_directives.as_slice(),
        Err(_) => &[],
    };
    file_contexts(db, python, open, project, path, run_directives)
}

/// The `run` directives that give no context, and the defaults-list entries that resolve
/// to no file in a context of the document.
pub(super) fn context_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    input: DocumentInput,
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

    let rule = DiagnosticRule::UnresolvedDefault;
    let Some(defaults) = &parsed.defaults else {
        return diagnostics;
    };
    if suppressions.contains(&rule) {
        return diagnostics;
    }
    let text = input.text(db);
    let ignored_on_line = |range: Range| {
        text.lines()
            .nth(range.start.line as usize)
            .is_some_and(|line| inline_suppressions(line).contains(&rule))
    };
    let mut reported: HashSet<(u32, u32, String)> = HashSet::new();
    for context in &document.contexts.contexts {
        let search_path = context.resolve(db, python, document.open);
        let Some(group) = context.group_of(db, document.open, &search_path, document.path) else {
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
