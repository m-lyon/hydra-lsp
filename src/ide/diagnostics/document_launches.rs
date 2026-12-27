//! The diagnostics that the launches of a document give it.

use std::collections::HashSet;

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticRelatedInformation, Location, Range, Url};

use super::launch::{LaunchCheck, check_launch, label_disagreements};
use super::launch_diagnostic::Place;
use crate::compose::compose;
use crate::config::same_path;
use crate::context::FileContexts;
use crate::ide::launches::{OpenLaunches, shown_path};
use crate::python::environment::PythonConfig;
use crate::rules::RuleSeverities;
use crate::yaml::InstantiateDefaults;
use crate::yaml::document::Document;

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

impl DocumentLaunches {
    /// Add what the launch of `check`, which loads the config file `path`, says about the file.
    /// This does not place its diagnostics.
    pub fn add_launch(&mut self, check: &LaunchCheck, path: &SystemPath) {
        self.loaded = true;
        self.is_composed |= check.composition.is_composed();
        self.rejected |= check.is_rejected();
        self.composed.extend(check.composed_targets(path));
    }

    /// Whether a launch loads the document with `contexts`, or a declaration makes it runnable.
    pub fn reach(&self, contexts: Option<&FileContexts>) -> bool {
        self.loaded
            || contexts.is_some_and(|contexts| contexts.is_runnable() || contexts.has_rejected_call)
    }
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
        found.loaded = own.is_some();
        label_disagreements(&mut checks);
        for (check, declared_at) in checks.iter().zip(declared) {
            found.add_launch(check, path);
            for launch_diagnostic in &check.diagnostics {
                let mut diagnostic = launch_diagnostic.diagnostic.clone();
                match &launch_diagnostic.place {
                    Place::Launch if own.is_some() => {
                        let Some(declared) = launch_diagnostic.declared(db, doc, declared_at)
                        else {
                            continue;
                        };
                        diagnostic = declared;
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
