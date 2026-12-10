//! Completion in a Hydra document.

use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, CompletionResponse, Position};

use crate::yaml::document::{DocumentInput, is_hydra_file, parsed_yaml};
use crate::yaml::{CompletionContext, ConvertMode, InstantiateFlag, completion_context_from_text};

/// What the cursor at `position` completes, or `None` outside a Hydra file.
///
/// The cached parse answers on the common path. A line that the parse does
/// not cover, such as one that is mid-edit, falls back to a scan of the raw
/// text.
pub(crate) fn completion_context(
    db: &dyn salsa::Database,
    input: DocumentInput,
    position: Position,
) -> Option<CompletionContext> {
    if !is_hydra_file(db, input) {
        return None;
    }
    let text = input.text(db);
    let parsed = parsed_yaml(db, input);
    if let Ok(content) = parsed.result() {
        let line_text = text.lines().nth(position.line as usize).unwrap_or("");
        if let Some(context) = content.completion_context_at(position, line_text) {
            return Some(context);
        }
    }
    completion_context_from_text(text, position).ok()
}

/// The items for `context`. Only the values of instantiate flags complete
/// today.
pub(crate) fn completion_items(context: CompletionContext) -> Option<CompletionResponse> {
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
