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
    use super::*;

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
}
