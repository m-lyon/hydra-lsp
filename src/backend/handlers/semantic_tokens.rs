use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    MessageType, SemanticTokens, SemanticTokensParams, SemanticTokensResult,
};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::SessionSnapshot;
use crate::ide::semantic_tokens::{HydraSemanticToken, semantic_tokens};
use crate::yaml::document;

impl HydraLspBackend {
    pub(super) async fn semantic_tokens_full_response(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        if !self.settings.read().features.semantic_tokens {
            return Ok(None);
        }
        let uri = params.text_document.uri;
        let Some(input) = self.document_input(&uri) else {
            return Ok(None);
        };

        self.outbox
            .log(MessageType::INFO, "Generating semantic tokens".to_string());

        let Some(SessionSnapshot { db, python_config }) = self.snapshot() else {
            return Ok(None);
        };

        // Runs on a snapshot rather than inline under `s.db.lock()`. The
        // `semantic_tokens` query depends on `parsed_yaml`, so the first
        // request after an edit needs a full YAML parse — holding the db lock
        // across that would block the next `did_change` write, which would then
        // immediately render the parse result stale.
        let outcome = spawn_on_pool(&self.latency_pool, db, move |db| {
            if !document::is_hydra_file(db, input) {
                return None;
            }
            let tokens = semantic_tokens(db, input, python_config);
            Some(HydraSemanticToken::to_lsp_tokens(tokens))
        })
        .await;

        let data = match PoolOutcome::from_received(outcome) {
            PoolOutcome::Completed(Some(data)) => data,
            // Not a Hydra file.
            PoolOutcome::Completed(None) => return Ok(None),
            // A concurrent edit bumped the revision out from under the query,
            // or (the same situation reached a different way) the pool is not
            // built yet, so the sender was dropped. Both want a re-request.
            PoolOutcome::Cancelled => return Err(content_modified_error()),
            PoolOutcome::Panicked(msg) => {
                tracing::error!(%msg, "semantic_tokens task panicked");
                return Ok(None);
            }
        };

        self.outbox.log(
            MessageType::INFO,
            format!("Generated {} semantic tokens", data.len()),
        );

        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        })))
    }
}
