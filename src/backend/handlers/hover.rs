use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Hover, HoverParams};

use crate::backend::HydraLspBackend;
use crate::ide::hover::hover_at;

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
                hover_at(db, python_config, doc, content, position, launches)
            },
        )
        .await
    }
}
