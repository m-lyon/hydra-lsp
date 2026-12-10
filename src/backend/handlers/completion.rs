use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{CompletionParams, CompletionResponse};

use crate::backend::HydraLspBackend;
use crate::ide::completion::{completion_context, completion_items};

impl HydraLspBackend {
    pub(super) async fn completion_response(
        &self,
        params: CompletionParams,
    ) -> Result<Option<CompletionResponse>> {
        if !self.settings.read().features.completion {
            return Ok(None);
        }
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let Some(input) = self.document_input(&uri) else {
            return Ok(None);
        };

        // Inline under the db lock, because the work is cheap. If completion
        // starts to read Python, move it to `snapshot()` + `spawn_on_pool`,
        // as hover does, so that it does not block the write path.
        let context = self
            .with_session("completion", |s| {
                completion_context(&*s.db.lock(), input, position)
            })
            .flatten();
        Ok(context.and_then(completion_items))
    }
}
