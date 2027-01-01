use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{FileRename, MessageType, RenameFilesParams, Url, WorkspaceEdit};

use super::rename::{system_path, unsaved_files};
use crate::backend::HydraLspBackend;
use crate::backend::pools::PoolOutcome;
use crate::backend::session::open_set;
use crate::config::normalize;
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
        let moves: Vec<_> = params.files.iter().filter_map(paths).collect();
        if self.are_own_moves(&moves) {
            return Ok(None);
        }
        let Some(snapshot) = self.snapshot() else {
            return Ok(None);
        };
        let moves = Moves::new(moves);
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
        // The client moves the files after an error too, so no arm gives a failed request.
        let reason = match outcome {
            PoolOutcome::Completed(Ok(rename)) => {
                if let Some(note) = rename.note {
                    self.outbox.show(MessageType::WARNING, note);
                }
                return Ok(Some(rename.edit));
            }
            PoolOutcome::Completed(Err(error)) => error.to_string(),
            PoolOutcome::Cancelled => "A file changed during the search".to_string(),
            PoolOutcome::Panicked(message) => {
                tracing::error!(%message, "will_rename_files panicked");
                let message = format!("will_rename_files panicked: {message}");
                self.outbox.log(MessageType::WARNING, message);
                "The search failed".to_string()
            }
        };
        let message = format!("hydrust did not change the configs. {reason}");
        self.outbox.show(MessageType::WARNING, message);
        Ok(None)
    }

    /// Whether the last rename asked for all of `moves`. It forgets them, because the user can
    /// make the same move later.
    fn are_own_moves(&self, moves: &[(SystemPathBuf, SystemPathBuf)]) -> bool {
        let mut own = self.own_moves.write();
        let are_own = !moves.is_empty() && moves.iter().all(|moved| own.contains(moved));
        // The client can send one request for each file.
        own.retain(|moved| are_own && !moves.contains(moved));
        are_own
    }
}

fn paths(file: &FileRename) -> Option<(SystemPathBuf, SystemPathBuf)> {
    // The URI of a directory can end with a `/`.
    let path = |uri: &str| Some(normalize(&system_path(&Url::parse(uri).ok()?)?));
    Some((path(&file.old_uri)?, path(&file.new_uri)?))
}
