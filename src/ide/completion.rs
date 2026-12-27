//! Completion in a Hydra document.

use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, CompletionResponse, Position};

use crate::config::OpenSet;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::interpolations::{key_completions, unfinished_interpolation};
use crate::python::environment::PythonConfig;
use crate::yaml::document::{Document, is_hydra_file, parsed_yaml};
use crate::yaml::{CompletionContext, ConvertMode, InstantiateFlag, completion_context_from_text};

/// The completions at `position` of `doc`: the keys of an interpolation that is not closed, else
/// the values of an instantiate flag.
pub(crate) fn completion_at(
    db: &HydraDatabase,
    python_config: PythonConfig,
    open: &OpenSet,
    doc: Document,
    position: Position,
) -> Option<CompletionResponse> {
    let line = position.line as usize;
    let line = doc.text(db).lines().nth(line).unwrap_or_default();
    let Some(unfinished) = unfinished_interpolation(line, position) else {
        return completion_context(db, doc, position).and_then(completion_items);
    };
    let launches = DocumentCompositions::find(db, python_config, open, doc);
    if launches.is_none() && !is_hydra_file(db, doc) {
        return None;
    }
    key_completions(db, doc, &unfinished, launches.as_ref())
}

/// What the cursor at `position` completes, or `None` outside a Hydra file.
///
/// The cached parse answers on the common path. A line that the parse does
/// not cover, such as one that is mid-edit, falls back to a scan of the raw
/// text.
fn completion_context(
    db: &dyn salsa::Database,
    doc: Document,
    position: Position,
) -> Option<CompletionContext> {
    if !is_hydra_file(db, doc) {
        return None;
    }
    let text = doc.text(db);
    let parsed = parsed_yaml(db, doc);
    if let Ok(content) = parsed.result() {
        let line_text = text.lines().nth(position.line as usize).unwrap_or("");
        if let Some(context) = content.completion_context_at(position, line_text) {
            return Some(context);
        }
    }
    Some(completion_context_from_text(text, position))
}

/// The items for `context`. Only the values of instantiate flags complete
/// today.
fn completion_items(context: CompletionContext) -> Option<CompletionResponse> {
    match context {
        CompletionContext::TargetValue { partial } => {
            // TODO: Implement module/class completion
            tracing::debug!(%partial, "target completion requested");
            None
        }
        CompletionContext::ParameterKey { target, partial } => {
            // TODO: Resolve target and get parameter completions
            tracing::debug!(%target, %partial, "parameter completion requested");
            None
        }
        CompletionContext::InstantiateFlagValue { flag, .. } => {
            let items = match flag {
                InstantiateFlag::Partial | InstantiateFlag::Recursive => ["true", "false"]
                    .into_iter()
                    .map(|label| CompletionItem {
                        label: label.to_string(),
                        kind: Some(CompletionItemKind::VALUE),
                        detail: Some("Boolean value".to_string()),
                        ..Default::default()
                    })
                    .collect(),
                InstantiateFlag::Convert => ConvertMode::variants()
                    .iter()
                    .map(|v| CompletionItem {
                        label: v.to_string(),
                        kind: Some(CompletionItemKind::ENUM_MEMBER),
                        detail: Some(format!("{} convert mode", v)),
                        ..Default::default()
                    })
                    .collect(),
            };
            Some(CompletionResponse::Array(items))
        }
        CompletionContext::ParameterValue {
            target,
            parameter,
            partial,
        } => {
            tracing::debug!(%target, %parameter, %partial, "parameter value completion requested");
            None
        }
        CompletionContext::Unknown => None,
    }
}
