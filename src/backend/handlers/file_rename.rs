use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{FileRename, MessageType, RenameFilesParams, Url, WorkspaceEdit};

use super::content_modified_error;
use super::rename::unsaved_files;
use crate::backend::HydraLspBackend;
use crate::backend::pools::PoolOutcome;
use crate::backend::session::open_set;
use crate::database::HydraDatabase;
use crate::ide::file_rename::file_rename;
use crate::ide::occurrences::moves::Moves;
use crate::ide::rename::OpenFiles;

impl HydraLspBackend {
    pub(super) async fn will_rename_files_response(
        &self,
        params: RenameFilesParams,
    ) -> Result<Option<WorkspaceEdit>> {
        if !self.settings.read().features.rename {
            return Ok(None);
        }
        let Some(snapshot) = self.snapshot() else {
            return Ok(None);
        };
        let moves = Moves::new(params.files.iter().filter_map(paths));
        let docs = self.documents();
        let others = self.other_files.read().clone();
        let client = self.client_features().edits;
        let job = move |db: &HydraDatabase, python| {
            let configs = open_set(&docs, db);
            let unsaved = unsaved_files(&others);
            let open = OpenFiles {
                configs: &configs,
                unsaved: &unsaved,
            };
            file_rename(db, python, open, &moves, client)
        };
        // It composes many launches, so it does not hold up hover and completion.
        let outcome = self
            .run_job(&self.worker_pool, snapshot, |_| true, job)
            .await;
        match outcome {
            PoolOutcome::Completed(Ok(rename)) => {
                if let Some(note) = rename.note {
                    self.outbox.show(MessageType::WARNING, note);
                }
                Ok(Some(rename.edit))
            }
            // The client moves the files after an error too, so this is not a failed request.
            PoolOutcome::Completed(Err(error)) => {
                let message = format!("hydrust did not change the configs. {error}");
                self.outbox.show(MessageType::WARNING, message);
                Ok(None)
            }
            PoolOutcome::Cancelled => Err(content_modified_error()),
            PoolOutcome::Panicked(message) => {
                tracing::error!(%message, "will_rename_files panicked");
                let message = format!("will_rename_files panicked: {message}");
                self.outbox.log(MessageType::WARNING, message);
                Ok(None)
            }
        }
    }
}

fn paths(file: &FileRename) -> Option<(SystemPathBuf, SystemPathBuf)> {
    let path = |uri: &str| {
        let path = Url::parse(uri).ok()?.to_file_path().ok()?;
        SystemPathBuf::from_path_buf(path).ok()
    };
    Some((path(&file.old_uri)?, path(&file.new_uri)?))
}
