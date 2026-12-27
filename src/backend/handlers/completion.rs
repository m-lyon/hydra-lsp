use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{CompletionParams, CompletionResponse};

use crate::backend::HydraLspBackend;
use crate::backend::session::open_set;
use crate::ide::completion::completion_at;

impl HydraLspBackend {
    pub(super) async fn completion_response(
        &self,
        params: CompletionParams,
    ) -> Result<Option<CompletionResponse>> {
        let docs = self.documents();
        let response = self
            .cursor_job(
                &params.text_document_position,
                |f| f.completion,
                "completion",
                move |db, python_config, cursor| {
                    let open = open_set(&docs, db);
                    completion_at(db, python_config, &open, cursor.doc, cursor.position)
                },
            )
            .await?;
        Ok(response.flatten())
    }
}
