//! The diagnostics a document gets from the contexts it runs in.

use std::collections::HashSet;
use std::sync::Arc;

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticRelatedInformation, Location, Range, Url};

use super::composed::Place;
use super::diagnostic_in;
use super::launch::{LaunchCheck, check_launch, label_disagreements, rule_of};
use super::unresolved_default::{is_selected, unresolved_defaults};
use crate::compose::{Composition, compose};
use crate::config::{Context, OpenDocuments, OpenSet, path_key, same_path};
use crate::context::{
    ContextOrigin, FileContexts, ProjectFile, WildcardOptions, can_find_primary, file_contexts,
};
use crate::python::environment::PythonConfig;
use crate::rules::{DiagnosticRule, RuleSeverities};
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{ContextDirectives, InstantiateDefaults, ParsedContent, inline_suppressions};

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
    let no_directives = ContextDirectives::default();
    let directives = parsed
        .result()
        .map_or(&no_directives, |parsed| &parsed.context_directives);
    Some(file_contexts(
        db, python, open, project, wildcards, path, directives,
    ))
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

pub(crate) fn document_key(path: &SystemPath) -> String {
    path_key(path.as_str(), cfg!(windows))
}

/// What the known launches that load a document give it.
#[derive(Debug, Default)]
pub struct DocumentLaunches {
    /// Their diagnostics, placed in the document.
    pub diagnostics: Vec<Diagnostic>,
    /// The `(line, column)` of each `_target_` key of the document that they cover. The
    /// argument rules do not check these alone.
    pub composed: HashSet<(u32, u32)>,
    /// Whether a known launch loads the document.
    pub loaded: bool,
    /// Whether hydrust composes a known launch that loads the document.
    pub is_composed: bool,
    /// Whether Hydra rejects a known launch that loads the document.
    pub rejected: bool,
    /// Whether the search of the installed packages can find a launch that loads the document, or
    /// a config that replaces its values.
    pub can_change: bool,
}

/// The launches that the open documents and the project file give.
#[derive(Clone, Copy)]
pub struct OpenLaunches<'a> {
    pub open: &'a OpenSet,
    pub project: Option<&'a ProjectFile>,
}

impl OpenLaunches<'_> {
    /// The composed launches that load `doc`: those of its contexts, or if it has none, those
    /// of the other open documents.
    pub fn compositions(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> Vec<(Context, Arc<Composition>)> {
        let Some(path) = doc.path(db) else {
            return Vec::new();
        };
        let own = self.runnable_contexts(db, python, doc);
        self.launches(db, python, doc, own.as_ref())
            .into_iter()
            .map(|(context, _)| {
                let composition = compose(db, python, &context);
                (context, composition)
            })
            .filter(|(_, composition)| composition.loads(path))
            .collect()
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
            let Some(contexts) = contexts else {
                continue;
            };
            for (context, origin) in contexts.contexts.into_iter().zip(contexts.origins) {
                let launch = (
                    context,
                    origin.python_call.is_some().then(|| ContextOrigin {
                        python_call: origin.python_call,
                        ..ContextOrigin::default()
                    }),
                );
                if !launches.contains(&launch) {
                    launches.push(launch);
                }
            }
        }
        launches
    }

    /// The [`path_key`] of each file that the launches shown in `doc` depend on: the files
    /// they read, and the open documents that declare them.
    pub fn launch_files(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> HashSet<String> {
        let Some(path) = doc.path(db) else {
            return HashSet::new();
        };
        if let Some(own) = self.runnable_contexts(db, python, doc) {
            return own
                .contexts
                .iter()
                .flat_map(|context| compose(db, python, context).read_keys().collect::<Vec<_>>())
                .collect();
        }
        let mut files = HashSet::new();
        for other in self.open.documents().filter(|other| *other != doc) {
            let Some(contexts) = self.runnable_contexts(db, python, other) else {
                continue;
            };
            for context in &contexts.contexts {
                let composition = compose(db, python, context);
                if composition.loads(path) {
                    files.extend(composition.read_keys());
                    files.extend(other.path(db).map(document_key));
                }
            }
        }
        files
    }

    /// The open documents whose diagnostics can depend on the file `path` as the launches
    /// are now. What a launch read before a change is in [`Self::launch_files`].
    pub fn dependents(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        path: &SystemPath,
    ) -> HashSet<Document> {
        let mut dependents = HashSet::new();
        let mut without_context = Vec::new();
        let mut affected_launches = Vec::new();
        for doc in self.open.documents() {
            let Some(contexts) = self.contexts(db, python, doc) else {
                continue;
            };
            // The files that the error of a directive depends on are not known.
            if !contexts.errors.is_empty() {
                dependents.insert(doc);
            }
            if !contexts.is_runnable() {
                without_context.push(doc);
                continue;
            }
            let declared_here = doc.path(db).is_some_and(|own| same_path(own, path));
            for context in &contexts.contexts {
                let composition = compose(db, python, context);
                let reads = composition.reads(path);
                if reads {
                    dependents.insert(doc);
                }
                if reads || declared_here {
                    affected_launches.push(composition);
                }
            }
        }
        dependents.extend(without_context.into_iter().filter(|doc| {
            doc.path(db)
                .is_some_and(|path| affected_launches.iter().any(|launch| launch.loads(path)))
        }));
        dependents
    }

    /// Whether the search of the installed packages can find a launch: one whose primary config is
    /// stored, or one of a `run` directive that hydrust cannot check before.
    fn can_find_launch(&self, db: &dyn ty_python_semantic::Db, python: PythonConfig) -> bool {
        python.is_searching_packages(db)
            && (can_find_primary(db, python, self.open)
                || self.open.documents().any(|doc| {
                    self.contexts(db, python, doc)
                        .is_some_and(|contexts| contexts.can_change)
                }))
    }

    /// Whether the search of the installed packages can change the diagnostics of an open document.
    pub fn can_change(&self, db: &dyn ty_python_semantic::Db, python: PythonConfig) -> bool {
        python.is_searching_packages(db)
            && (self.can_find_launch(db, python)
                || self.open.documents().any(|doc| {
                    self.contexts(db, python, doc).is_some_and(|found| {
                        found
                            .contexts
                            .iter()
                            .any(|context| context.can_change(db, python))
                    })
                }))
    }

    fn runnable_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> Option<FileContexts> {
        self.contexts(db, python, doc)
            .filter(FileContexts::is_runnable)
    }

    fn contexts(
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
}

/// `path` as a message shows it: relative to the workspace root if it is below it.
pub(crate) fn shown_path(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    path: &SystemPath,
) -> String {
    path.strip_prefix(python.workspace_root(db))
        .unwrap_or(path)
        .as_str()
        .replace('\\', "/")
}

/// How the editor shows the diagnostics of launches in a document.
pub struct EditorLaunches<'a> {
    pub known: OpenLaunches<'a>,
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
            check_launch(db, python, context, origin, self.defaults, self.rule_levels)
        };
        let own = contexts.filter(|contexts| contexts.is_runnable());
        let launches = self.known.launches(db, python, doc, own);
        found.can_change = self.known.can_find_launch(db, python)
            || launches
                .iter()
                .any(|(context, _)| compose(db, python, context).waits_for_packages());
        let (mut checks, declared): (Vec<LaunchCheck>, Vec<Range>) = launches
            .iter()
            .filter(|(context, _)| own.is_some() || compose(db, python, context).loads(path))
            .map(|(context, origin)| {
                let declared_at = origin.as_ref().and_then(|origin| origin.directive);
                (
                    check(context, origin.as_ref()),
                    declared_at.unwrap_or_default(),
                )
            })
            .unzip();
        found.loaded = own.is_some() || !checks.is_empty();
        found.is_composed = checks.iter().any(|check| check.composition.is_composed());
        found.rejected = checks
            .iter()
            .any(|check| !check.composition.errors.is_empty());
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
                        if self.known.shows_launch_diagnostics(db, python, file) {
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
        diagnostic.message = format!(
            "{} (in {}:{})",
            diagnostic.message,
            shown_path(db, python, path),
            range.start.line + 1
        );
    }
}
