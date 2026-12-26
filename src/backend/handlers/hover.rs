use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Hover, HoverParams, Position};

use super::lookup::{call_definitions, definition};
use crate::backend::HydraLspBackend;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::hover::{hover, launches_hover, signature_text};
use crate::ide::interpolations::interpolation_hover;
use crate::python::environment::PythonConfig;
use crate::python::model::ResolveError;
use crate::yaml::ParsedContent;

impl HydraLspBackend {
    pub(super) async fn hover_response(&self, params: HoverParams) -> Result<Option<Hover>> {
        let cursor = &params.text_document_position_params;
        let Some(doc) = self.document(&cursor.text_document.uri) else {
            return Ok(None);
        };
        self.composed_lookup(
            cursor,
            |f| f.hover,
            "hover",
            None,
            move |db, python_config, content, position, launches| {
                let hover =
                    interpolation_hover(db, python_config, doc, content, position, launches);
                if hover.is_some() {
                    return Ok(hover);
                }
                hover_at(db, python_config, content, position, launches)
            },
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
    let Some(hydra_object) = content
        .target_at_position(position)
        .filter(|object| !object.has_missing_target())
    else {
        return Ok(None);
    };
    tracing::debug!(target = hydra_object.target.value, "hover: found target");
    let entry = content.mapping_entries_at(position).into_iter().next();
    let mut calls = launches
        .zip(entry)
        .map(|(launches, entry)| launches.calls(db, entry.mapping))
        .unwrap_or_default();
    // The hover describes the text under the cursor, also if a launch replaces it.
    calls.retain(|call| call.has_own_target);
    if !calls.is_empty() {
        let texts = call_definitions(db, python_config, &calls, |def, call| {
            signature_text(def.definition_info.clone(), &call.object)
        })?;
        return Ok(Some(launches_hover(texts, hydra_object.target_range())));
    }
    definition(db, python_config, &hydra_object.target.value, |def| {
        hover(def.definition_info.clone(), hydra_object)
    })
    .map(Some)
}
