use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    CodeActionKind, CodeActionOrCommand, CodeActionParams, CodeActionResponse, MessageType,
};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::pools::PoolOutcome;
use crate::backend::session::open_set;
use crate::database::HydraDatabase;
use crate::ide::quick_fixes::quick_fixes;

impl HydraLspBackend {
    pub(super) async fn code_action_response(
        &self,
        params: CodeActionParams,
    ) -> Result<Option<CodeActionResponse>> {
        let CodeActionParams {
            text_document,
            context,
            ..
        } = params;
        let wants_fixes = context
            .only
            .is_none_or(|kinds| kinds.contains(&CodeActionKind::QUICKFIX));
        if !self.settings.read().features.code_actions
            || !wants_fixes
            || context.diagnostics.is_empty()
        {
            return Ok(None);
        }
        let Some(doc) = self.document(&text_document.uri) else {
            return Ok(None);
        };
        let Some(snapshot) = self.snapshot() else {
            return Ok(None);
        };
        let docs = self.documents();
        let job = move |db: &HydraDatabase, python| {
            let open = open_set(&docs, db);
            let uri = &text_document.uri;
            quick_fixes(db, python, &open, doc, uri, &context.diagnostics)
        };
        let outcome = self.run_document_job(&self.worker_pool, snapshot, doc, job);
        match outcome.await {
            PoolOutcome::Completed(actions) => {
                let actions = actions.into_iter().map(CodeActionOrCommand::CodeAction);
                Ok(Some(actions.collect()))
            }
            PoolOutcome::Cancelled => Err(content_modified_error()),
            PoolOutcome::Panicked(message) => {
                tracing::error!(%message, "code_action panicked");
                let message = format!("code_action panicked: {message}");
                self.outbox.log(MessageType::WARNING, message);
                Ok(None)
            }
        }
    }
}
