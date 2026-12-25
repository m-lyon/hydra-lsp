use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    MessageType, SemanticTokens, SemanticTokensParams, SemanticTokensResult,
};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::{SessionSnapshot, open_set};
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::semantic_tokens::{HydraSemanticToken, semantic_tokens, with_composed_calls};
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
        let Some(doc) = self.document(&uri) else {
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
        let docs = self.documents();
        let outcome = spawn_on_pool(&self.latency_pool, db, move |db| {
            let open = open_set(&docs, db);
            let launches = DocumentCompositions::find(db, python_config, &open, doc);
            let own = semantic_tokens(db, doc, python_config);
            let parsed = document::parsed_yaml(db, doc);
            match (launches, parsed.result()) {
                (Some(launches), Ok(content)) => {
                    let tokens = with_composed_calls(own, content, &launches.call_mappings());
                    Some(HydraSemanticToken::to_lsp_tokens(&tokens))
                }
                _ => {
                    document::is_hydra_file(db, doc).then(|| HydraSemanticToken::to_lsp_tokens(own))
                }
            }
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
