use tower_lsp::jsonrpc::{Error, ErrorCode, Result};
use tower_lsp::lsp_types::{
    MessageType, Position, PrepareRenameResponse, RenameParams, TextDocumentPositionParams,
    WorkspaceEdit,
};

use super::lookup::Cursor;
use crate::backend::HydraLspBackend;
use crate::backend::session::open_set;
use crate::config::OpenSet;
use crate::database::HydraDatabase;
use crate::ide::rename::{ClientEdits, RenameError, prepare_rename_at, rename_at};
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;

impl HydraLspBackend {
    pub(super) async fn prepare_rename_response(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        self.rename_job(&params, "prepare_rename", prepare_rename_at)
            .await
    }

    pub(super) async fn rename_response(
        &self,
        params: RenameParams,
    ) -> Result<Option<WorkspaceEdit>> {
        let RenameParams {
            text_document_position: cursor,
            new_name,
            ..
        } = params;
        let job = move |db: &HydraDatabase, python, open: &OpenSet, doc, position, client| {
            rename_at(db, python, open, doc, position, &new_name, client)
        };
        let Some(rename) = self.rename_job(&cursor, "rename", job).await? else {
            return Ok(None);
        };
        if let Some(note) = rename.note {
            self.outbox.show(MessageType::WARNING, note);
        }
        Ok(Some(rename.edit))
    }

    async fn rename_job<T: Send + 'static>(
        &self,
        params: &TextDocumentPositionParams,
        request: &'static str,
        job: impl FnOnce(
            &HydraDatabase,
            PythonConfig,
            &OpenSet,
            Document,
            Position,
            ClientEdits,
        ) -> std::result::Result<Option<T>, RenameError>
        + Clone
        + Send
        + 'static,
    ) -> Result<Option<T>> {
        let docs = self.documents();
        let client = self.client_features().edits;
        let answer = self
            // It composes many launches, so it does not hold up hover and completion.
            .cursor_job_on(
                &self.worker_pool,
                params,
                |features| features.rename,
                request,
                move |db, python, Cursor { doc, position }| {
                    let open = open_set(&docs, db);
                    job(db, python, &open, doc, position, client)
                },
            )
            .await?;
        match answer {
            Some(Ok(answer)) => Ok(answer),
            Some(Err(error)) => Err(request_failed(&error)),
            None => Ok(None),
        }
    }
}

/// LSP `RequestFailed`: the client shows the message to the user.
fn request_failed(error: &RenameError) -> Error {
    Error {
        code: ErrorCode::ServerError(-32803),
        message: error.to_string().into(),
        data: None,
    }
}
