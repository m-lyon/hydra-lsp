use std::path::PathBuf;
use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::*;

use super::watched_files::watched_project_file_glob;
use crate::backend::HydraLspBackend;
use crate::context::is_project_file_name;

const SYNC_METHODS: [&str; 3] = [
    "textDocument/didOpen",
    "textDocument/didChange",
    "textDocument/didClose",
];

const PYTHON_GLOB: &str = "**/*.{py,pyi}";

/// The path of `uri` if it is a Python file.
pub(super) fn python_file(uri: &Url) -> Option<SystemPathBuf> {
    let path = SystemPathBuf::from_path_buf(uri.to_file_path().ok()?).ok()?;
    matches!(path.extension(), Some("py" | "pyi")).then_some(path)
}

/// The path of `uri` if it is a Python file or a project file.
fn other_file(uri: &Url) -> Option<PathBuf> {
    if let Some(path) = python_file(uri) {
        return Some(path.into_std_path_buf());
    }
    let path = uri.to_file_path().ok()?;
    is_project_file_name(path.file_name()?.to_str()?).then_some(path)
}

/// The local files that match one of `patterns`.
fn files_matching(patterns: &[&str]) -> DocumentSelector {
    let filter = |pattern: &&str| DocumentFilter {
        language: None,
        scheme: Some("file".to_string()),
        pattern: Some(pattern.to_string()),
    };
    patterns.iter().map(filter).collect()
}

/// What asks the client for references in Python files. The capability that `initialize` gives is
/// only for configs.
pub(super) fn python_references_registration() -> Registration {
    let options = TextDocumentRegistrationOptions {
        document_selector: Some(files_matching(&[PYTHON_GLOB])),
    };
    Registration {
        id: "hydrust-references".to_string(),
        method: "textDocument/references".to_string(),
        register_options: Some(serde_json::to_value(options).expect("the options serialize")),
    }
}

/// What asks the client for the text of the files of [`other_file`].
pub(super) fn sync_registrations() -> Vec<Registration> {
    let options = TextDocumentChangeRegistrationOptions {
        document_selector: Some(files_matching(&[PYTHON_GLOB, &watched_project_file_glob()])),
        // `TextDocumentSyncKind::FULL`
        sync_kind: 1,
    };
    let options = serde_json::to_value(options).expect("the options serialize");
    let registration = |method: &str| Registration {
        id: format!("hydrust-{method}"),
        method: method.to_string(),
        register_options: Some(options.clone()),
    };
    SYNC_METHODS.map(registration).to_vec()
}

impl HydraLspBackend {
    pub(super) async fn did_open_notification(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let text = params.text_document.text;
        let version = params.text_document.version;

        if let Some(path) = other_file(&uri) {
            Arc::make_mut(&mut *self.other_files.write()).insert(path, text);
            return;
        }
        if self
            .get_or_create_document(&uri, &text, version, "did_open")
            .is_none()
        {
            return;
        }
        self.outbox
            .log(MessageType::INFO, format!("Document opened: {}", uri));
        self.publish_and_refresh_dependents(&uri).await;
    }

    pub(super) async fn did_change_notification(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;

        let Some(change) = params.content_changes.into_iter().next() else {
            return;
        };
        if let Some(path) = other_file(&uri) {
            Arc::make_mut(&mut *self.other_files.write()).insert(path, change.text);
            return;
        }
        if self
            .get_or_create_document(&uri, &change.text, version, "did_change")
            .is_none()
        {
            return;
        }
        self.outbox
            .log(MessageType::INFO, format!("Document changed: {}", uri));
        self.publish_and_refresh_dependents(&uri).await;
    }

    pub(super) async fn did_save_notification(&self, params: DidSaveTextDocumentParams) {
        self.outbox.log(
            MessageType::INFO,
            format!("Document saved: {}", params.text_document.uri),
        );
    }

    pub(super) async fn did_close_notification(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        if let Some(path) = other_file(&uri) {
            Arc::make_mut(&mut *self.other_files.write()).remove(&path);
            return;
        }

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
        self.refresh_dependents(&uri).await;
    }
}
