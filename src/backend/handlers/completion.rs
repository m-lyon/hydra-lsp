use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{CompletionParams, CompletionResponse};

use crate::backend::HydraLspBackend;
use crate::backend::session::open_set;
use crate::ide::completion::{completion_context, completion_items};
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::interpolations::{key_completions, unfinished_interpolation};
use crate::yaml::document::is_hydra_file;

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
                    let line = cursor.position.line as usize;
                    let line = cursor.doc.text(db).lines().nth(line).unwrap_or_default();
                    let Some(unfinished) = unfinished_interpolation(line, cursor.position) else {
                        return completion_context(db, cursor.doc, cursor.position)
                            .and_then(completion_items);
                    };
                    let open = open_set(&docs, db);
                    let launches = DocumentCompositions::find(db, python_config, &open, cursor.doc);
                    if launches.is_none() && !is_hydra_file(db, cursor.doc) {
                        return None;
                    }
                    key_completions(db, cursor.doc, &unfinished, launches.as_ref())
                },
            )
            .await?;
        Ok(response.flatten())
    }
}
