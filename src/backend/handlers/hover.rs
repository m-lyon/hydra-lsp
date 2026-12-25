use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Hover, HoverParams, Position, Range};

use super::lookup::{call_definitions, definition};
use crate::backend::HydraLspBackend;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::{ComposedCall, DocumentCompositions, TargetOrigin};
use crate::ide::hover::{composed_text, hover, launches_hover};
use crate::python::environment::PythonConfig;
use crate::python::model::ResolveError;
use crate::yaml::ParsedContent;

impl HydraLspBackend {
    pub(super) async fn hover_response(&self, params: HoverParams) -> Result<Option<Hover>> {
        self.composed_lookup(
            &params.text_document_position_params,
            |f| f.hover,
            "hover",
            None,
            hover_at,
        )
        .await
    }
}

fn hover_at(
    db: &HydraDatabase,
    python_config: PythonConfig,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> std::result::Result<Option<Hover>, ResolveError> {
    let Some(hydra_object) = content.target_at_position(position) else {
        let Some((calls, key)) =
            launches.and_then(|launches| argument_calls(db, content, position, launches))
        else {
            return Ok(None);
        };
        return composed_hover(db, python_config, &calls, key).map(Some);
    };
    if hydra_object.has_missing_target() {
        return Ok(None);
    }
    tracing::debug!(target = hydra_object.target.value, "hover: found target");
    let entry = content.mapping_entries_at(position).into_iter().next();
    let mut calls = launches
        .zip(entry)
        .map(|(launches, entry)| launches.calls(db, entry.mapping))
        .unwrap_or_default();
    // The hover describes the text under the cursor, also if a launch replaces it.
    calls.retain(|call| call.target_origin == TargetOrigin::Mapping);
    if !calls.is_empty() {
        return composed_hover(db, python_config, &calls, hydra_object.target_range()).map(Some);
    }
    definition(db, python_config, &hydra_object.target.value, |def| {
        hover(def.definition_info.clone(), hydra_object)
    })
    .map(Some)
}

/// The calls that take the argument whose key is under the cursor, and the range of the key.
/// `None` if the `_target_` is beside the key in every launch.
fn argument_calls(
    db: &HydraDatabase,
    content: &ParsedContent,
    position: Position,
    launches: &DocumentCompositions,
) -> Option<(Vec<ComposedCall>, Range)> {
    let (mapping, key) = content
        .mapping_entries_at(position)
        .into_iter()
        .filter_map(|entry| Some((entry.mapping, entry.key?)))
        .find(|(_, key)| key.start <= position && position < key.end)?;
    let calls = launches.calls(db, mapping);
    calls
        .iter()
        .any(|call| call.target_origin != TargetOrigin::Mapping)
        .then_some((calls, key))
}

fn composed_hover(
    db: &HydraDatabase,
    python_config: PythonConfig,
    calls: &[ComposedCall],
    range: Range,
) -> std::result::Result<Hover, ResolveError> {
    let texts = call_definitions(db, python_config, calls, |def, call| {
        composed_text(db, python_config, def.definition_info.clone(), call)
    })?;
    Ok(launches_hover(texts, range))
}
