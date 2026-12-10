use ruff_db::files::File;
use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{DidChangeWatchedFilesParams, FileChangeType, Url};

use crate::backend::HydraLspBackend;
use crate::yaml::document::{self, DocumentInput};

/// Glob applied to every watched root — the workspace folders (via a plain
/// string pattern) and each out-of-workspace Python search path (via relative
/// patterns; see `initialized`). Single source of truth for on-disk change
/// notifications; the extension filter in `did_change_watched_files` must stay
/// aligned with the extensions here.
pub(super) const WATCHED_PY_GLOB: &str = "**/*.{py,pyi,pth}";

impl HydraLspBackend {
    pub(super) async fn did_change_watched_files_notification(
        &self,
        params: DidChangeWatchedFilesParams,
    ) {
        // The client tells us when files in the workspace change on disk
        // (typically Python sources outside the editor). For each changed
        // path we call `File::sync_path`, which bumps the per-file revision
        // inside ruff_db so that any salsa query reading that file's
        // `source_text` is invalidated on the next request. A created or
        // deleted file also bumps its ancestor directories, whose listings
        // module resolution and the `.pth` scan read.
        //
        // We filter to Python analysis inputs before locking: `.py`, `.pyi`,
        // and watched `.pth` files all participate in analysis. These extensions
        // must stay aligned with `WATCHED_PY_GLOB`.
        if params.changes.is_empty() {
            return;
        }
        let tracked_paths: Vec<(std::path::PathBuf, FileChangeType)> = params
            .changes
            .iter()
            .filter_map(|change| {
                let path = change.uri.to_file_path().ok()?;
                match path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("py") | Some("pyi") | Some("pth") => Some((path, change.typ)),
                    _ => None,
                }
            })
            .collect();
        if tracked_paths.is_empty() {
            tracing::debug!(
                changed = params.changes.len(),
                "watched files changed; no python analysis inputs to sync"
            );
            return;
        }
        let synced = self
            .with_session("did_change_watched_files", |s| {
                let mut synced = 0usize;
                let mut db = s.db.lock();
                // The reported path is synced as is. ty canonicalizes
                // site-packages roots, so a `.pth` change reported through a
                // symlink (e.g. a symlinked `.venv`) does not invalidate the
                // editable scan. Known gap, left unfixed as niche.
                for (std_path, typ) in &tracked_paths {
                    let Some(sys_path) = SystemPath::from_std_path(std_path) else {
                        continue;
                    };
                    sync_watched_path(&mut *db, sys_path, *typ != FileChangeType::CHANGED);
                    synced += 1;
                }
                synced
            })
            .unwrap_or(0);
        tracing::debug!(
            changed = params.changes.len(),
            synced,
            "watched files changed; synced python analysis inputs"
        );

        // The sync above invalidated Python-dependent salsa queries but did not
        // refresh tokens or diagnostics, so refresh them now, unless none changed.
        if synced == 0 {
            return;
        }
        let negotiated = self.negotiated();
        if negotiated.semantic_tokens_refresh {
            self.outbox.semantic_tokens_refresh();
        }
        if !self.settings.read().features.diagnostics {
            return;
        }

        // Pull clients with refresh support: a single `workspace/diagnostic/refresh`
        // nudges the client to re-pull every open document — no per-doc work here.
        if negotiated.pull_diagnostics && negotiated.diagnostic_refresh {
            self.outbox.workspace_diagnostic_refresh();
            return;
        }

        // A pull client without `workspace/diagnostic/refresh` has no
        // server-driven refresh channel: we cannot nudge it to re-pull, and
        // pushing would duplicate diagnostics into a second client-side
        // collection. Diagnostics derived from the changed Python file stay
        // stale until the client re-pulls on its own (next edit, open, or
        // focus change).
        if negotiated.pull_diagnostics {
            tracing::warn!(
                "python inputs changed but client supports pull diagnostics without \
                 workspace/diagnostic/refresh; diagnostics may be stale until the \
                 client re-pulls"
            );
            return;
        }

        // Otherwise fall back to refreshing each open Hydra doc.
        //
        // Snapshot the map first so every shard guard is released before we
        // take the db lock. Filtering inside `iter()` would run
        // `is_hydra_file` — which needs the db lock — while a shard read
        // guard is held, i.e. db → shard, the reverse of the order
        // `get_or_create_input` uses (see the `document_inputs` field docs).
        let candidates: Vec<(Url, DocumentInput)> = self
            .document_inputs
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();
        let hydra_uris: Vec<Url> = self
            .with_session("did_change_watched_files", |s| {
                let db = s.db.lock();
                candidates
                    .into_iter()
                    // Soft-closed docs have empty text, and `is_hydra_file`
                    // returns false on empty text, so they self-exclude.
                    .filter(|(_, input)| document::is_hydra_file(&*db, *input))
                    .map(|(uri, _)| uri)
                    .collect()
            })
            .unwrap_or_default();
        for uri in hydra_uris {
            self.publish_diagnostics_if_needed(&uri);
            // Nothing in the loop body awaits any more, and `compute_diagnostics`
            // holds the db lock on the runtime thread, so without this the whole
            // refresh runs before stdin is read again.
            tokio::task::yield_now().await;
        }
    }
}

fn sync_watched_path(db: &mut dyn ruff_db::Db, path: &SystemPath, created_or_deleted: bool) {
    File::sync_path(db, path);
    if created_or_deleted {
        let absolute = SystemPath::absolute(path, db.system().current_directory());
        for ancestor in absolute.ancestors().skip(1) {
            File::sync_path_only(db, ancestor);
        }
    }
}
