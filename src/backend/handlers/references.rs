use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    DocumentHighlight, DocumentHighlightParams, Location, MessageType, ReferenceParams,
};

use super::content_modified_error;
use super::documents::python_file;
use super::lookup::Cursor;
use crate::backend::HydraLspBackend;
use crate::backend::pools::PoolOutcome;
use crate::backend::session::open_set;
use crate::database::HydraDatabase;
use crate::ide::references::{References, config_references_at, highlights_at, references_at};
use crate::python::environment::PythonConfig;

impl HydraLspBackend {
    pub(super) async fn references_response(
        &self,
        params: ReferenceParams,
    ) -> Result<Option<Vec<Location>>> {
        let cursor = &params.text_document_position;
        let found = match python_file(&cursor.text_document.uri) {
            Some(path) => self.python_references(path, params).await?,
            None => {
                let docs = self.documents();
                let texts = self.other_files.read().clone();
                let include_declaration = params.context.include_declaration;
                self.cursor_job_on(
                    &self.worker_pool,
                    cursor,
                    |features| features.references,
                    "references",
                    move |db, python, Cursor { doc, position }| {
                        let open = open_set(&docs, db);
                        let is_full = include_declaration;
                        references_at(db, python, &open, &texts, doc, position, is_full)
                    },
                )
                .await?
                .flatten()
            }
        };
        let Some(References { locations, note }) = found else {
            return Ok(None);
        };
        if let Some(note) = note {
            self.outbox.show(MessageType::WARNING, note);
        }
        Ok(Some(locations))
    }

    /// The references in the configs to a name of the Python file `path`.
    async fn python_references(
        &self,
        path: SystemPathBuf,
        params: ReferenceParams,
    ) -> Result<Option<References>> {
        if !self.settings.read().features.references {
            return Ok(None);
        }
        let Some(snapshot) = self.snapshot() else {
            return Ok(None);
        };
        let docs = self.documents();
        let texts = self.other_files.read().clone();
        let position = params.text_document_position.position;
        let job = move |db: &HydraDatabase, python: PythonConfig| {
            let open = open_set(&docs, db);
            config_references_at(db, python, &open, &texts, &path, position)
        };
        // An edit of a Python file is not a write to the database, so each write is for
        // something else.
        let outcome = self.run_job(&self.worker_pool, snapshot, |_| true, job);
        match outcome.await {
            PoolOutcome::Completed(found) => Ok(found),
            PoolOutcome::Cancelled => Err(content_modified_error()),
            PoolOutcome::Panicked(message) => {
                tracing::error!(%message, "references of a Python file panicked");
                Ok(None)
            }
        }
    }

    pub(super) async fn document_highlight_response(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let docs = self.documents();
        let found = self
            .cursor_job(
                &params.text_document_position_params,
                |features| features.references,
                "document_highlight",
                move |db, python, Cursor { doc, position }| {
                    highlights_at(db, python, &open_set(&docs, db), doc, position)
                },
            )
            .await?;
        Ok(found.flatten())
    }
}
