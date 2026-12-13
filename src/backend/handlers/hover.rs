use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Hover, HoverParams};

use super::lookup::definition;
use crate::backend::HydraLspBackend;
use crate::ide::hover::hover;

impl HydraLspBackend {
    pub(super) async fn hover_response(&self, params: HoverParams) -> Result<Option<Hover>> {
        self.cursor_lookup(
            &params.text_document_position_params,
            |f| f.hover,
            "hover",
            None,
            |db, python_config, content, position| {
                let Some(hydra_object) = content
                    .target_at_position(position)
                    .filter(|object| !object.has_missing_target())
                else {
                    return Ok(None);
                };
                tracing::debug!(target = hydra_object.target.value, "hover: found target");
                definition(db, python_config, &hydra_object.target.value, |def| {
                    hover(def.definition_info.clone(), hydra_object)
                })
                .map(Some)
            },
        )
        .await
    }
}
