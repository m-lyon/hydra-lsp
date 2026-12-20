use tower_lsp::lsp_types::*;

use crate::backend::HydraLspBackend;
use crate::yaml::is_yaml_path;

impl HydraLspBackend {
    pub(super) async fn did_open_notification(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let text = params.text_document.text;
        let version = params.text_document.version;

        if self
            .get_or_create_document(&uri, &text, version, "did_open")
            .is_none()
        {
            return;
        }
        self.outbox
            .log(MessageType::INFO, format!("Document opened: {}", uri));
        self.refresh_after_open_or_close(&uri).await;
    }

    pub(super) async fn did_change_notification(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;

        let Some(change) = params.content_changes.into_iter().next() else {
            return;
        };
        if self
            .get_or_create_document(&uri, &change.text, version, "did_change")
            .is_none()
        {
            return;
        }
        self.outbox
            .log(MessageType::INFO, format!("Document changed: {}", uri));
        self.refresh_after_edit(&uri).await;
    }

    pub(super) async fn did_save_notification(&self, params: DidSaveTextDocumentParams) {
        self.outbox.log(
            MessageType::INFO,
            format!("Document saved: {}", params.text_document.uri),
        );
    }

    pub(super) async fn did_close_notification(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;

        // Soft-close the salsa input: clear the source text so salsa drops
        // the per-document `String` while the input slot is retained for
        // reuse on a subsequent `did_open` for the same URI. Salsa exposes
        // no input-deletion API, so this is the minimum-footprint
        // equivalent (matches `ruff_db::files::VirtualFile::close`).
        if let Some(doc) = self.document(&uri) {
            self.with_session("did_close", |s| {
                let mut db = s.db.lock();
                doc.close(&mut *db);
            });
        }

        // Clear any diagnostics we published while the document was open, so
        // they do not linger in the client after the document is closed.
        if self.settings.read().features.diagnostics {
            self.clear_diagnostics_if_needed(&uri);
        }

        self.outbox
            .log(MessageType::INFO, format!("Document closed: {}", uri));

        // The other open documents now read this file from disk.
        if uri.to_file_path().is_ok_and(|path| is_yaml_path(&path)) {
            self.refresh_after_open_or_close(&uri).await;
        }
    }
}
