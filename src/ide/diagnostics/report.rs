//! The diagnostics for a document, as the server sends them: with a YAML syntax
//! error for a document that does not parse, and as a pull report.

use tower_lsp::lsp_types::*;

use super::{
    DocumentContexts, EditorLaunches, OpenLaunches, create_diagnostic, document_file_contexts,
    validate_document_in_contexts,
};
use crate::compose::OpenSet;
use crate::context::{WildcardOptions, load_project_file};
use crate::database::HydraDatabase;
use crate::python::environment::PythonConfig;
use crate::rules::{DiagnosticRule, RuleSeverities};
use crate::yaml::InstantiateDefaults;
use crate::yaml::document::{Document, is_hydra_file};

/// The diagnostics for a `Document`
pub(crate) fn document_diagnostics(
    db: &HydraDatabase,
    doc: Document,
    rule_levels: &RuleSeverities,
    defaults: InstantiateDefaults,
    python_config: PythonConfig,
    open: &OpenSet,
    related_information: bool,
) -> Vec<Diagnostic> {
    // A project file that cannot be read is logged where it is parsed.
    let project = doc
        .path(db)
        .and_then(|_| load_project_file(db, python_config.workspace_root(db)).unwrap_or(None));
    let contexts = document_file_contexts(
        db,
        python_config,
        open,
        project.as_ref(),
        WildcardOptions::Skip,
        doc,
    );
    let editor = EditorLaunches {
        known: OpenLaunches {
            open,
            project: project.as_ref(),
        },
        defaults,
        rule_levels,
        related_information,
    };
    let launches = editor.document_launches(db, python_config, doc, contexts.as_ref());
    let reached = launches.loaded
        || contexts
            .as_ref()
            .is_some_and(|contexts| contexts.is_runnable() || contexts.has_rejected_call);
    if !reached && !is_hydra_file(db, doc) {
        return Vec::new();
    }
    let document = contexts
        .as_ref()
        .map(|contexts| DocumentContexts { contexts, open });
    let validated = validate_document_in_contexts(
        db,
        doc,
        rule_levels,
        defaults,
        python_config,
        document.as_ref(),
        &launches,
    );
    match validated {
        Ok(diagnostics) => diagnostics,
        Err(e) => rule_levels.apply(vec![yaml_syntax_error_diagnostic(&e)]),
    }
}

/// Build the single diagnostic shown for a YAML document that failed to parse.
fn yaml_syntax_error_diagnostic(msg: &str) -> Diagnostic {
    create_diagnostic(
        0,
        0,
        0,
        DiagnosticSeverity::ERROR,
        Some(DiagnosticRule::YamlSyntaxError),
        format!("YAML syntax error: {}", msg),
    )
}

/// An empty `Full` diagnostic report — nothing to show for this document.
pub(crate) fn empty_full_report() -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
        RelatedFullDocumentDiagnosticReport::default(),
    ))
}

/// A stable `result_id` for a set of diagnostics, or `None` when there are none.
///
/// `lsp_types::Diagnostic` isn't `Hash`, so we hash a stable JSON serialization.
/// The client echoes this id back as `previous_result_id` on the next pull; an
/// unchanged id lets us answer `Unchanged` and skip re-sending the items.
fn diagnostics_result_id(diags: &[Diagnostic]) -> Option<String> {
    if diags.is_empty() {
        return None;
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // Serialization is deterministic for a given value, so equal diagnostic
    // lists hash equally. Fall back to a length-based id if serialization ever
    // fails (it shouldn't for well-formed diagnostics).
    match serde_json::to_vec(diags) {
        Ok(bytes) => bytes.hash(&mut hasher),
        Err(_) => diags.len().hash(&mut hasher),
    }
    Some(format!("{:016x}", hasher.finish()))
}

/// Build a pull-diagnostic report, returning `Unchanged` when the freshly
/// computed `result_id` matches the client's `previous_result_id`.
pub(crate) fn build_diagnostic_report(
    diagnostics: Vec<Diagnostic>,
    previous_result_id: Option<&str>,
) -> DocumentDiagnosticReportResult {
    let result_id = diagnostics_result_id(&diagnostics);
    let report = match &result_id {
        Some(new_id) if Some(new_id.as_str()) == previous_result_id => {
            DocumentDiagnosticReport::Unchanged(RelatedUnchangedDocumentDiagnosticReport {
                related_documents: None,
                unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport {
                    result_id: new_id.clone(),
                },
            })
        }
        _ => DocumentDiagnosticReport::Full(RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                result_id,
                items: diagnostics,
            },
        }),
    };
    DocumentDiagnosticReportResult::Report(report)
}

#[cfg(test)]
mod tests {
    use salsa::Setter;

    use super::*;
    use crate::compose::add_editor_document;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::{write_file, write_venv};

    // --- Pull-diagnostic report helpers ---

    fn sample_diagnostic(message: &str) -> Diagnostic {
        Diagnostic {
            message: message.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn diagnostics_result_id_is_none_for_empty_and_stable_for_equal() {
        assert_eq!(diagnostics_result_id(&[]), None);

        let a = vec![sample_diagnostic("boom")];
        let b = vec![sample_diagnostic("boom")];
        let c = vec![sample_diagnostic("different")];
        assert_eq!(diagnostics_result_id(&a), diagnostics_result_id(&b));
        assert_ne!(diagnostics_result_id(&a), diagnostics_result_id(&c));
    }

    #[test]
    fn build_diagnostic_report_full_then_unchanged() {
        let diags = vec![sample_diagnostic("boom")];
        let id = diagnostics_result_id(&diags).expect("non-empty diags have an id");

        // No previous id → Full report carrying the items and the fresh id.
        match build_diagnostic_report(diags.clone(), None) {
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
                assert_eq!(full.full_document_diagnostic_report.items, diags);
                assert_eq!(
                    full.full_document_diagnostic_report.result_id,
                    Some(id.clone())
                );
            }
            other => panic!("expected Full, got {other:?}"),
        }

        // Matching previous id → Unchanged, echoing the id, dropping the items.
        match build_diagnostic_report(diags, Some(&id)) {
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(u)) => {
                assert_eq!(u.unchanged_document_diagnostic_report.result_id, id);
            }
            other => panic!("expected Unchanged, got {other:?}"),
        }
    }

    #[test]
    fn empty_diagnostics_always_report_full() {
        // An empty set has no result_id, so even a repeat pull stays Full (never
        // Unchanged), correctly clearing any prior diagnostics on the client.
        match build_diagnostic_report(Vec::new(), Some("stale-id")) {
            DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
                assert!(full.full_document_diagnostic_report.items.is_empty());
                assert_eq!(full.full_document_diagnostic_report.result_id, None);
            }
            other => panic!("expected Full, got {other:?}"),
        }
    }

    // --- Diagnostics before the search of the installed packages ends ---

    /// The diagnostics of each file of `conf`, before and after the search of the installed
    /// packages, as `line rule`. The files `opened` are open in the editor.
    fn early_and_final(
        files: &[(&str, &str)],
        opened: &[&str],
    ) -> Vec<(String, Vec<String>, Vec<String>)> {
        let fixture = Fixture::new();
        let site_packages = write_venv(&fixture.root.join(".venv"), "3.12");
        for (path, text) in files {
            match path.strip_prefix("site-packages/") {
                Some(path) => write_file(&site_packages.join(path), text),
                None => {
                    fixture.write(path, text);
                }
            }
        }
        let mut db = HydraDatabase::new(&fixture.path("."));
        let python = PythonConfig::frozen(&db, fixture.path("."), Some(fixture.path(".venv")));
        db.set_python_config(python);
        let mut documents = Vec::new();
        for (path, text) in files.iter().filter(|(path, _)| opened.contains(path)) {
            let doc = Document::new(&db, text.to_string(), 1, Some(fixture.path(path)));
            add_editor_document(&mut db, doc);
            documents.push((path.to_string(), doc));
        }
        let open = OpenSet::new(&db, documents.iter().map(|(_, doc)| *doc));
        let mut found = |is_searching: bool| {
            python.set_is_searching_packages(&mut db).to(is_searching);
            let levels = RuleSeverities::default();
            let defaults = InstantiateDefaults::default();
            let of = |doc| document_diagnostics(&db, doc, &levels, defaults, python, &open, true);
            let shown = |found: Diagnostic| {
                let Some(NumberOrString::String(rule)) = found.code else {
                    panic!("a diagnostic with no rule");
                };
                format!("{} {rule}", found.range.start.line)
            };
            let documents = documents.iter();
            documents
                .map(|(_, doc)| of(*doc).into_iter().map(shown).collect())
                .collect::<Vec<Vec<String>>>()
        };
        let early = found(true);
        let last = found(false);
        python.set_is_searching_packages(&mut db).to(true);
        let project = load_project_file(&db, python.workspace_root(&db)).unwrap();
        let known = OpenLaunches {
            open: &open,
            project: project.as_ref(),
        };
        assert!(known.can_change(&db, python) || early == last);
        let paths = documents.iter().map(|(path, _)| path.clone());
        paths
            .zip(early.into_iter().zip(last))
            .map(|(path, (early, last))| (path, early, last))
            .collect()
    }

    const APP: &str = "import hydra\nimport lib\n\ndef f(a: int, b: int): ...\n\n@hydra.main(config_path='conf', config_name='config', version_base=None)\ndef main(cfg): ...\n";

    /// `lib` stores the config `path` with the content `node`.
    fn library(path: &str, node: &str) -> String {
        format!(
            "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store('{path}', {node})\n"
        )
    }

    /// The early and the final diagnostics of `conf/config.yaml`, with the installed module `lib`.
    fn with_library(library: &str, config: &str) -> [Vec<String>; 2] {
        let files = [
            ("app.py", APP),
            ("site-packages/lib.py", library),
            ("conf/config.yaml", config),
        ];
        let found = early_and_final(&files, &["conf/config.yaml"]);
        let [(_, early, last)] = found.try_into().unwrap();
        [early, last]
    }

    #[test]
    fn what_a_schema_cannot_change_is_shown_before_the_search_ends() {
        let config = "x:\n  _target_: app.f\n  c: 1\ny:\n  _target_: app.missing\n";
        let [early, last] = with_library("", config);
        assert_eq!(early, ["2 unknown-argument", "4 unresolved-reference"]);
        assert_eq!(
            last,
            [
                "1 missing-argument",
                "1 missing-argument",
                "2 unknown-argument",
                "4 unresolved-reference"
            ]
        );
        let schema = library("config", "{'x': {'a': 1, 'b': 2}}");
        assert_eq!(with_library(&schema, config), [early.clone(), early]);
    }

    #[test]
    fn an_interpolation_of_a_key_that_a_schema_can_have_waits_for_the_search() {
        let config = "# @hydra\nx: ${a}\n";
        let [early, last] = with_library("", config);
        assert_eq!(early, [""; 0]);
        assert_eq!(last, ["1 unresolved-interpolation"]);
        let schema = library("config", "{'a': 1}");
        assert_eq!(with_library(&schema, config), [[""; 0], [""; 0]]);
    }

    #[test]
    fn a_config_that_a_package_can_store_waits_for_the_search() {
        let config = "defaults:\n  - base\n  - _self_\nx:\n  _target_: app.f\n  c: 1\n";
        let [early, last] = with_library("", config);
        assert_eq!(early, [""; 0]);
        assert_eq!(last[0], "1 unresolved-default");

        let stored = library("base", "{'x': {'a': 1, 'b': 2}}");
        let [early, last] = with_library(&stored, config);
        assert_eq!(early, [""; 0]);
        assert_eq!(last, ["5 unknown-argument"]);
    }

    #[test]
    fn a_launch_that_a_package_can_give_waits_for_the_search() {
        let named = APP.replace("'config'", "'app_config'");
        let unnamed = APP.replace("config_name='config', ", "");
        let block = "[[context]]\nmain = 'app:main'\nconfig-name = 'app_config'\n";
        let stored = "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store('app_config', {'defaults': [{'db': 'mysql'}], 'db': {'a': 1, 'b': 2}})\n";
        // With no launch, a file of the project file is a fragment, which can be incomplete.
        let missing = "0 missing-argument";
        for (main, project, alone) in [
            (&named, "", &[missing, missing][..]),
            (&unnamed, block, &[]),
        ] {
            let found = |library| {
                let files = [
                    ("app.py", main.as_str()),
                    ("hydrust.toml", project),
                    ("site-packages/lib.py", library),
                    ("conf/db/mysql.yaml", "_target_: app.f\n"),
                ];
                early_and_final(&files, &["conf/db/mysql.yaml"]).remove(0)
            };
            let (_, early, last) = found("");
            assert_eq!(early, [""; 0]);
            assert_eq!(last, alone);
            let (_, early, last) = found(stored);
            assert_eq!((early, last), (Vec::new(), Vec::new()));
            let (_, early, last) = found(&stored.replace(", 'b': 2", ""));
            assert_eq!(early, [""; 0]);
            assert_eq!(last, [missing]);
        }
    }

    /// The schema of the primary config, which is merged last, can replace the call.
    #[test]
    fn a_call_of_an_earlier_config_waits_for_the_search() {
        let schema = library("config", "{'db': None}");
        let files = |library| {
            [
                ("app.py", APP),
                ("site-packages/lib.py", library),
                ("conf/config.yaml", "defaults:\n  - db: mysql\n  - _self_\n"),
                ("conf/db/mysql.yaml", "_target_: app.f\nc: 1\n"),
            ]
        };
        let found = |library| early_and_final(&files(library), &["conf/config.yaml"]).remove(0);
        let (_, early, last) = found("");
        assert_eq!(early, [""; 0]);
        assert_eq!(last.len(), 3, "{last:?}");
        let (_, early, last) = found(&schema);
        assert_eq!((early, last), (Vec::new(), Vec::new()));
    }

    #[test]
    fn an_override_that_can_select_a_stored_config_waits_for_the_search() {
        let app = "import hydra\nimport lib\n\nwith hydra.initialize('conf'):\n    hydra.compose('config', overrides=['db=mysql'])\n";
        let files = |library| {
            [
                ("app.py", app),
                ("site-packages/lib.py", library),
                ("conf/config.yaml", "defaults:\n  - db: ???\n  - _self_\n"),
            ]
        };
        let stored = library("db/mysql", "{}").replace("'db/mysql', {}", "'mysql', {}, 'db'");
        let found = |library| early_and_final(&files(library), &["conf/config.yaml"]).remove(0);
        let (_, early, last) = found("");
        assert_eq!(early, [""; 0]);
        assert_eq!(
            last,
            ["0 invalid-runtime-context", "1 invalid-runtime-context"]
        );
        let (_, early, last) = found(&stored);
        assert_eq!((early, last), (Vec::new(), Vec::new()));
    }

    #[test]
    fn a_run_directive_that_the_search_can_make_valid_waits_for_it() {
        let config = "# hydrust: run[--main app:main -cn app_config]\n_target_: app.f\n";
        let stored = "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store('app_config', {'defaults': ['config'], 'a': 1, 'b': 2})\n";
        let [early, last] = with_library("", config);
        assert_eq!(early, [""; 0]);
        assert_eq!(last[0], "0 invalid-hydra-parameter");
        assert_eq!(with_library(stored, config), [[""; 0], [""; 0]]);
    }
}
