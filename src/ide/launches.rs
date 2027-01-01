//! The launches that the open documents and the project file give.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::Url;

use crate::compose::{Composition, compose};
use crate::config::{Context, OpenDocuments, OpenSet, path_key, same_path, slashed};
use crate::context::{
    ContextOrigin, FileContext, FileContexts, ProjectFile, WildcardOptions, can_find_primary,
    file_contexts, load_project_file,
};
use crate::python::environment::PythonConfig;
use crate::yaml::document::{Document, edited_yaml, parsed_yaml};
use crate::yaml::{ContextDirectives, LineEdit};

/// The contexts of the document `doc`: those of its `run` directives, of `project` and of the
/// Python calls that name it.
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

/// The launches that the open documents and the project file give.
pub struct OpenLaunches<'a> {
    pub(super) open: &'a OpenSet,
    project: Option<ProjectFile>,
    /// The contexts of each document that were found before.
    contexts: RefCell<HashMap<Document, Option<Rc<FileContexts>>>>,
}

impl<'a> OpenLaunches<'a> {
    /// The launches of `open` and of the project file of the workspace. A project file that
    /// cannot be read is logged where it is parsed, and gives no launch.
    pub fn new(db: &dyn ty_python_semantic::Db, python: PythonConfig, open: &'a OpenSet) -> Self {
        let project = load_project_file(db, python.workspace_root(db)).unwrap_or(None);
        Self {
            open,
            project,
            contexts: RefCell::default(),
        }
    }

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
        let launches = self.launches(db, python, doc, own.as_deref()).into_iter();
        loading(db, python, path, launches.map(|found| found.context))
    }

    /// The contexts that `doc` has of its own.
    pub(super) fn own_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> Option<Vec<Context>> {
        let own = self.runnable_contexts(db, python, doc)?;
        let contexts = own.contexts.iter();
        Some(contexts.map(|found| found.context.clone()).collect())
    }

    /// [`Self::own_contexts`] with `edit` made in `doc`. Empty if the edited text does not parse.
    pub(super) fn edited_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
        edit: LineEdit,
    ) -> Option<Vec<Context>> {
        let path = doc.path(db)?;
        let parsed = edited_yaml(db, doc, edit);
        let Ok(parsed) = parsed.result() else {
            return Some(Vec::new());
        };
        let own = file_contexts(
            db,
            python,
            self.open,
            self.project.as_ref(),
            WildcardOptions::Skip,
            path,
            &parsed.context_directives,
        );
        let contexts = own.contexts.iter().map(|found| found.context.clone());
        own.is_runnable().then(|| contexts.collect())
    }

    /// The contexts of `own` with their origins, else those of the other open documents.
    pub(super) fn launches(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
        own: Option<&FileContexts>,
    ) -> Vec<FileContext> {
        if let Some(contexts) = own {
            return contexts.contexts.clone();
        }
        let mut launches: Vec<FileContext> = Vec::new();
        for other in self.open.documents().filter(|other| *other != doc) {
            let contexts = self.runnable_contexts(db, python, other);
            let Some(contexts) = contexts else {
                continue;
            };
            for FileContext { context, origin } in &contexts.contexts {
                // The directive and the pattern are of the other document.
                let origin = ContextOrigin {
                    python_call: origin.python_call.clone(),
                    ..ContextOrigin::default()
                };
                let context = context.clone();
                let launch = FileContext { context, origin };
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
                .flat_map(|found| {
                    compose(db, python, &found.context)
                        .read_keys()
                        .collect::<Vec<_>>()
                })
                .collect();
        }
        let mut files = HashSet::new();
        for other in self.open.documents().filter(|other| *other != doc) {
            let Some(contexts) = self.runnable_contexts(db, python, other) else {
                continue;
            };
            for FileContext { context, .. } in &contexts.contexts {
                let composition = compose(db, python, context);
                if composition.loads(path) {
                    files.extend(composition.read_keys());
                    files.extend(other.path(db).map(path_key));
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
            for FileContext { context, .. } in &contexts.contexts {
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
    pub(super) fn can_find_launch(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
    ) -> bool {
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
                            .any(|found| found.context.can_change(db, python))
                    })
                }))
    }

    fn runnable_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> Option<Rc<FileContexts>> {
        self.contexts(db, python, doc)
            .filter(|contexts| contexts.is_runnable())
    }

    /// The contexts of `doc`. `None` when it has no path.
    pub(super) fn contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        doc: Document,
    ) -> Option<Rc<FileContexts>> {
        if let Some(found) = self.contexts.borrow().get(&doc) {
            return found.clone();
        }
        let project = self.project.as_ref();
        let wildcards = WildcardOptions::Skip;
        let found = document_file_contexts(db, python, self.open, project, wildcards, doc);
        let found = found.map(Rc::new);
        self.contexts.borrow_mut().insert(doc, found.clone());
        found
    }

    /// Whether the file `path` is open and has no context of its own, so it shows the
    /// diagnostics of the launches that load it.
    pub(super) fn shows_launch_diagnostics(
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

/// The compositions of `contexts` that load the file `path`.
pub(super) fn loading(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    path: &SystemPath,
    contexts: impl IntoIterator<Item = Context>,
) -> Vec<(Context, Arc<Composition>)> {
    let composed = contexts.into_iter().map(|context| {
        let composition = compose(db, python, &context);
        (context, composition)
    });
    composed
        .filter(|(_, composition)| composition.loads(path))
        .collect()
}

/// `path` as a message shows it: relative to the workspace root if it is below it.
pub(crate) fn shown_path(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    path: &SystemPath,
) -> String {
    let shown = path.strip_prefix(python.workspace_root(db)).unwrap_or(path);
    slashed(shown)
}

/// A Markdown link to the file `path`, at the zero-based line `line`.
pub(crate) fn place_link(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    path: &SystemPath,
    line: Option<u32>,
) -> String {
    let (mut shown, mut fragment) = (shown_path(db, python, path), String::new());
    if let Some(line) = line {
        shown.push_str(&format!(":{}", line + 1));
        fragment = format!("#L{}", line + 1);
    }
    match Url::from_file_path(path.as_std_path()) {
        Ok(url) => format!("[{shown}]({url}{fragment})"),
        Err(()) => shown,
    }
}

/// The launch as a command line: its primary config and overrides.
pub(crate) fn launch_label(context: &Context) -> String {
    let mut parts: Vec<String> = context.primary_config.iter().cloned().collect();
    parts.extend(context.overrides.iter().map(ToString::to_string));
    parts.join(" ")
}
