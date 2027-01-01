use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::{Error, ErrorCode, Result};
use tower_lsp::lsp_types::{
    DocumentChangeOperation, DocumentChanges, MessageType, Position, PrepareRenameResponse,
    RenameParams, ResourceOp, TextDocumentPositionParams, Url, WorkspaceEdit,
};

use super::lookup::Cursor;
use crate::backend::HydraLspBackend;
use crate::backend::session::open_set;
use crate::config::OpenSet;
use crate::database::HydraDatabase;
use crate::ide::rename::{
    ClientEdits, OpenFiles, RenameError, is_same_text, prepare_rename_at, rename_at,
};
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;

impl HydraLspBackend {
    pub(super) async fn prepare_rename_response(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let job = |db: &HydraDatabase, python, configs: &OpenSet, doc, position, client| {
            let open = OpenFiles {
                configs,
                unsaved: &BTreeSet::new(),
            };
            prepare_rename_at(db, python, open, doc, position, client)
        };
        self.rename_job(&params, "prepare_rename", job).await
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
        let others = self.other_files.read().clone();
        let job = move |db: &HydraDatabase, python, configs: &OpenSet, doc, position, client| {
            let unsaved = unsaved_files(&others);
            let open = OpenFiles {
                configs,
                unsaved: &unsaved,
            };
            rename_at(db, python, open, doc, position, &new_name, client)
        };
        let Some(rename) = self.rename_job(&cursor, "rename", job).await? else {
            return Ok(None);
        };
        if let Some(note) = rename.note {
            self.outbox.show(MessageType::WARNING, note);
        }
        *self.own_moves.write() = file_moves(&rename.edit);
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

/// The old and the new path of each file that `edit` moves.
fn file_moves(edit: &WorkspaceEdit) -> Vec<(SystemPathBuf, SystemPathBuf)> {
    let Some(DocumentChanges::Operations(operations)) = &edit.document_changes else {
        return Vec::new();
    };
    operations
        .iter()
        .filter_map(|operation| match operation {
            DocumentChangeOperation::Op(ResourceOp::Rename(file)) => {
                Some((system_path(&file.old_uri)?, system_path(&file.new_uri)?))
            }
            _ => None,
        })
        .collect()
}

pub(super) fn system_path(uri: &Url) -> Option<SystemPathBuf> {
    SystemPathBuf::from_path_buf(uri.to_file_path().ok()?).ok()
}

/// The files of `texts`, the open files, whose text is not on disk.
pub(super) fn unsaved_files(texts: &HashMap<PathBuf, String>) -> BTreeSet<SystemPathBuf> {
    texts
        .iter()
        .filter(|(path, text)| {
            let saved = std::fs::read_to_string(path);
            !saved.is_ok_and(|saved| is_same_text(&saved, text))
        })
        .filter_map(|(path, _)| SystemPathBuf::from_path_buf(path.clone()).ok())
        .collect()
}

/// LSP `RequestFailed`: the client shows the message to the user.
fn request_failed(error: &RenameError) -> Error {
    Error {
        code: ErrorCode::ServerError(-32803),
        message: error.to_string().into(),
        data: None,
    }
}
