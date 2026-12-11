use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Hover, HoverParams, MessageType};

use crate::backend::HydraLspBackend;
use crate::ide::hover::hover;

impl HydraLspBackend {
    pub(super) async fn hover_response(&self, params: HoverParams) -> Result<Option<Hover>> {
        if !self.settings.read().features.hover {
            return Ok(None);
        }
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let Some(parsed) = self.cached_parsed_yaml(&uri, "hover") else {
            return Ok(None);
        };
        let Ok(content) = parsed.result() else {
            return Ok(None);
        };
        let Some(hydra_object) = content
            .target_at_position(position)
            .filter(|object| !object.has_missing_target())
        else {
            return Ok(None);
        };

        self.outbox.log(
            MessageType::LOG,
            format!("Found target at position: {:?}", hydra_object),
        );

        let lookup = self
            .spawn_definition_lookup(hydra_object.target.value.clone(), |_, def| {
                def.definition_info.clone()
            })
            .await;
        match lookup {
            Ok(definition_info) => Ok(Some(hover(definition_info, hydra_object))),
            Err(e) => {
                self.log_lookup_failure(&e, None);
                Ok(None)
            }
        }
    }
}
