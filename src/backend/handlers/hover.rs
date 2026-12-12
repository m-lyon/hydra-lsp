use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Hover, HoverParams, MessageType};

use crate::backend::HydraLspBackend;
use crate::ide::hover::hover;

impl HydraLspBackend {
    pub(super) async fn hover_response(&self, params: HoverParams) -> Result<Option<Hover>> {
        let Some(cursor) = self.cursor(&params.text_document_position_params, |f| f.hover, "hover")
        else {
            return Ok(None);
        };
        let Some(hydra_object) = cursor.find(|content, position| {
            content
                .target_at_position(position)
                .filter(|object| !object.has_missing_target())
        }) else {
            return Ok(None);
        };

        self.outbox.log(
            MessageType::LOG,
            format!("Found target at position: {:?}", hydra_object),
        );

        let definition_info = self
            .lookup_definition_info(hydra_object.target.value.clone(), None)
            .await;
        Ok(definition_info.map(|info| hover(info, hydra_object)))
    }
}
