//! The diagnostics a document gets from the contexts it runs in.

use std::collections::HashSet;

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{
    Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, Location, Range, Url,
};

use super::composed::Place;
use super::diagnostic_in;
use super::launch::{LaunchCheck, check_launch, label_disagreements, rule_of};
use super::unresolved_default::unresolved_defaults;
use crate::compose::{OpenDocuments, OpenSet, compose, same_path};
use crate::context::{
    Context, ContextOrigin, FileContexts, ProjectFile, WildcardOptions, file_contexts,
};
use crate::python::environment::PythonConfig;
use crate::rules::{DiagnosticRule, RuleSeverities};
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{InstantiateDefaults, ParsedContent, inline_suppressions};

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

/// The `run` directives that give no context, and the defaults-list entries that resolve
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

/// What the known launches that load a document give it.
#[derive(Debug, Default)]
pub struct DocumentLaunches {
    /// Their diagnostics, placed in the document.
    pub diagnostics: Vec<Diagnostic>,
    /// The `(line, column)` of each `_target_` key of the document that their argument rules
    /// check.
    pub composed: HashSet<(u32, u32)>,
    /// Whether a known launch loads the document.
    pub loaded: bool,
}

/// How the editor shows the diagnostics of launches in a document.
pub struct EditorLaunches<'a> {
    pub open: &'a OpenSet,
    pub project: Option<&'a ProjectFile>,
    pub defaults: InstantiateDefaults,
    pub rule_levels: &'a RuleSeverities,
    /// Whether the client shows `relatedInformation`.
    pub related_information: bool,
}

impl EditorLaunches<'_> {
    /// The launches of `doc` when it has contexts, else those of the other open documents
    /// that load it.
    ///
    /// A diagnostic in a closed file, or in an open file with contexts of its own, is shown
    /// on the defaults-list entry that loads that file.
    pub fn document_launches(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
        contexts: Option<&FileContexts>,
    ) -> DocumentLaunches {
        let mut found = DocumentLaunches::default();
        let Some(path) = doc.path(db) else {
            return found;
        };
        let check = |context, origin| {
            check_launch(
                db,
                python,
                self.open,
                context,
                origin,
                self.defaults,
                self.rule_levels,
            )
        };
        let own = contexts.filter(|contexts| contexts.is_runnable());
        let launches = self.launches(db, python, doc, own);
        let (mut checks, declared): (Vec<LaunchCheck>, Vec<Range>) = launches
            .iter()
            .filter(|(context, _)| {
                own.is_some() || compose(db, python, self.open, context).loads(path)
            })
            .map(|(context, origin)| {
                let declared_at = origin.as_ref().and_then(|origin| origin.directive);
                (
                    check(context, origin.as_ref()),
                    declared_at.unwrap_or_default(),
                )
            })
            .unzip();
        found.loaded = own.is_some() || !checks.is_empty();
        label_disagreements(&mut checks);

        let header = parsed_yaml(db, doc)
            .result()
            .map(|parsed| parsed.file_suppressions.clone())
            .unwrap_or_default();
        for (check, declared_at) in checks.iter().zip(declared) {
            found.composed.extend(check.composed_targets(path));
            for launch_diagnostic in &check.diagnostics {
                let mut diagnostic = launch_diagnostic.diagnostic.clone();
                match &launch_diagnostic.place {
                    Place::Launch if own.is_some() => {
                        if rule_of(&diagnostic).is_some_and(|rule| header.contains(&rule)) {
                            continue;
                        }
                        diagnostic.range = declared_at;
                    }
                    Place::File { path: file, .. } if same_path(file, path) => {}
                    Place::File { path: file, range } if own.is_some() => {
                        if self.shows_launch_diagnostics(db, python, file) {
                            continue;
                        }
                        diagnostic.range = check.entry_loading(path, file).unwrap_or(declared_at);
                        self.link(db, python, &mut diagnostic, file, *range);
                    }
                    _ => continue,
                }
                found.diagnostics.push(diagnostic);
            }
        }
        found
    }

    /// The contexts of `own` with their origins, else those of the other open documents.
    fn launches(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
        own: Option<&FileContexts>,
    ) -> Vec<(Context, Option<ContextOrigin>)> {
        if let Some(contexts) = own {
            let origins = contexts.origins.iter().cloned().map(Some);
            return contexts.contexts.iter().cloned().zip(origins).collect();
        }
        let mut launches: Vec<(Context, Option<ContextOrigin>)> = Vec::new();
        for other in self.open.documents().filter(|other| *other != doc) {
            let contexts = self.runnable_contexts(db, python, other);
            for context in contexts
                .map(|contexts| contexts.contexts)
                .unwrap_or_default()
            {
                if !launches.iter().any(|(known, _)| *known == context) {
                    launches.push((context, None));
                }
            }
        }
        launches
    }

    /// Whether the diagnostics of `doc` can change when the file `path` changes, or is
    /// opened or closed: a launch that `doc` shows loads it.
    pub fn depends_on(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
        path: &SystemPath,
    ) -> bool {
        let Some(own_path) = doc.path(db) else {
            return false;
        };
        let contexts = self.runnable_contexts(db, python, doc);
        self.launches(db, python, doc, contexts.as_ref())
            .iter()
            .map(|(context, _)| compose(db, python, self.open, context))
            .filter(|composition| contexts.is_some() || composition.loads(own_path))
            .any(|composition| composition.loads(path))
    }

    fn runnable_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> Option<FileContexts> {
        document_file_contexts(
            db,
            python,
            self.open,
            self.project,
            WildcardOptions::Skip,
            doc,
        )
        .filter(FileContexts::is_runnable)
    }

    /// Whether the file `path` is open and has no context of its own, so it shows the
    /// diagnostics of the launches that load it.
    fn shows_launch_diagnostics(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        path: &SystemPath,
    ) -> bool {
        self.open
            .open_document(path)
            .is_some_and(|doc| self.runnable_contexts(db, python, doc).is_none())
    }

    /// Point `diagnostic` at `range` in the file `path`: with `relatedInformation`, or in
    /// the message when the client does not show it.
    fn link(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        diagnostic: &mut Diagnostic,
        path: &SystemPath,
        range: Range,
    ) {
        if self.related_information
            && let Ok(uri) = Url::from_file_path(path.as_std_path())
        {
            diagnostic.related_information = Some(vec![DiagnosticRelatedInformation {
                location: Location { uri, range },
                message: diagnostic.message.clone(),
            }]);
            return;
        }
        let root = python.workspace_root(db);
        let shown = path
            .strip_prefix(root)
            .unwrap_or(path)
            .as_str()
            .replace('\\', "/");
        diagnostic.message = format!(
            "{} (in {shown}:{})",
            diagnostic.message,
            range.start.line + 1
        );
    }
}
