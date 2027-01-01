//! The `LanguageServer` implementation. Each method only dispatches: a request
//! `foo` goes to `foo_response`, and a notification `foo` goes to
//! `foo_notification`, each in its own file. The answer itself comes from
//! `crate::ide`.

mod code_action;
mod completion;
mod composed_config;
mod diagnostic;
mod documents;
mod file_rename;
mod goto_definition;
mod hover;
mod lifecycle;
mod lookup;
mod references;
mod rename;
mod semantic_tokens;
mod signature_help;
mod watched_files;

use std::time::Instant;
use tower_lsp::LanguageServer;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use super::HydraLspBackend;
pub(crate) use composed_config::COMPOSED_CONFIG;

#[tower_lsp::async_trait]
impl LanguageServer for HydraLspBackend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        timed("initialize", self.initialize_response(params)).await
    }

    async fn shutdown(&self) -> Result<()> {
        timed("shutdown", self.shutdown_response()).await
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        timed("hover", self.hover_response(params)).await
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        timed("completion", self.completion_response(params)).await
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        timed("signature_help", self.signature_help_response(params)).await
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        timed("goto_definition", self.goto_definition_response(params)).await
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        timed("references", self.references_response(params)).await
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        timed(
            "document_highlight",
            self.document_highlight_response(params),
        )
        .await
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        timed("prepare_rename", self.prepare_rename_response(params)).await
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        timed("rename", self.rename_response(params)).await
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        timed("code_action", self.code_action_response(params)).await
    }

    async fn will_rename_files(&self, params: RenameFilesParams) -> Result<Option<WorkspaceEdit>> {
        timed("will_rename_files", self.will_rename_files_response(params)).await
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        timed(
            "semantic_tokens_full",
            self.semantic_tokens_full_response(params),
        )
        .await
    }

    async fn diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        timed("diagnostic", self.diagnostic_response(params)).await
    }

    async fn initialized(&self, params: InitializedParams) {
        self.initialized_notification(params).await;
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.did_open_notification(params).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        self.did_change_notification(params).await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.did_save_notification(params).await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        self.did_change_watched_files_notification(params).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.did_close_notification(params).await;
    }
}

/// Await `work`, then log at debug level how long it took under `name`.
async fn timed<T>(name: &'static str, work: impl std::future::Future<Output = T>) -> T {
    let start = Instant::now();
    let result = work.await;
    tracing::debug!(elapsed_ms = start.elapsed().as_millis() as u64, "{name}");
    result
}

/// LSP `ContentModified`: the revision this request was answered against has
/// been superseded by an edit.
///
/// Distinct from [`server_cancelled_error`], which is diagnostics-specific — it
/// carries `DiagnosticServerCancellationData` and only `textDocument/diagnostic`
/// knows how to read it. For every other pull-based request `ContentModified` is
/// the spec's answer, and clients re-request against the new revision.
pub(super) fn content_modified_error() -> tower_lsp::jsonrpc::Error {
    tower_lsp::jsonrpc::Error {
        code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32801), // LSP ContentModified
        message: "document changed while the request was in flight".into(),
        data: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_modified_error_uses_lsp_code() {
        let err = content_modified_error();
        assert!(matches!(
            err.code,
            tower_lsp::jsonrpc::ErrorCode::ServerError(-32801)
        ));
        // Unlike `server_cancelled_error`, this one is generic: no
        // diagnostics-specific payload rides along.
        assert!(err.data.is_none());
    }
}
