use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{CompletionParams, CompletionResponse};

use crate::backend::HydraLspBackend;
use crate::ide::completion::{completion_context, completion_items};

impl HydraLspBackend {
    pub(super) async fn completion_response(
        &self,
        params: CompletionParams,
    ) -> Result<Option<CompletionResponse>> {
        let response = self
            .cursor_job(
                &params.text_document_position,
                |f| f.completion,
                "completion",
                |db, _python_config, cursor| {
                    completion_context(db, cursor.input, cursor.position).and_then(completion_items)
                },
            )
            .await?;
        Ok(response.flatten())
    }
}
