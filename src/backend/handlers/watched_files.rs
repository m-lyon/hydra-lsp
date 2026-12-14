use ruff_db::files::File;
use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{DidChangeWatchedFilesParams, FileChangeType, Url};

use crate::backend::HydraLspBackend;
use crate::context::{PROJECT_FILE_NAMES, is_project_file_name};
use crate::yaml::document::DocumentInput;

/// Glob applied to every watched root — the workspace folders (via a plain
/// string pattern) and each out-of-workspace Python search path (via relative
/// patterns; see `initialized`). Single source of truth for on-disk change
/// notifications; the extension filter in `did_change_watched_files` must stay
/// aligned with the extensions here.
pub(super) const WATCHED_PY_GLOB: &str = "**/*.{py,pyi,pth}";

/// Glob for the config files in the workspace folders. A config that is not open is
/// read from disk, to resolve a defaults list in a context. An open config is not
/// affected: its text comes from document sync. The extensions must stay aligned
/// with `WatchedKind::of`.
pub(super) const WATCHED_YAML_GLOB: &str = "**/*.{yaml,yml}";

/// What a watched file is to the analysis.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchedKind {
    Python,
    ProjectFile,
    Config,
}

impl WatchedKind {
    fn of(path: &std::path::Path) -> Option<Self> {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_project_file_name)
        {
            return Some(Self::ProjectFile);
        }
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("py") | Some("pyi") | Some("pth") => Some(Self::Python),
            Some("yaml") | Some("yml") => Some(Self::Config),
            _ => None,
        }
    }
}

/// The glob for the project file at the root of each workspace folder.
pub(super) fn watched_project_file_glob() -> String {
    format!("{{{}}}", PROJECT_FILE_NAMES.join(","))
}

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
        // We filter to analysis inputs before locking: `.py`, `.pyi`, and watched
        // `.pth` files, which must stay aligned with `WATCHED_PY_GLOB`; the
        // project file, which declares the contexts; and config files, which a
        // context reads from disk when they are not open. The sync is the whole
        // reload: the next diagnostics job reads the file again.
        if params.changes.is_empty() {
            return;
        }
        let tracked_paths: Vec<(std::path::PathBuf, FileChangeType)> = params
            .changes
            .iter()
            .filter_map(|change| {
                let path = change.uri.to_file_path().ok()?;
                WatchedKind::of(&path)?;
                Some((path, change.typ))
            })
            .collect();
        // Tokens depend on Python definitions, and not on another config.
        let python_changed = tracked_paths
            .iter()
            .any(|(path, _)| WatchedKind::of(path) == Some(WatchedKind::Python));
        if tracked_paths.is_empty() {
            tracing::debug!(
                changed = params.changes.len(),
                "watched files changed; no analysis inputs to sync"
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
            "watched files changed; synced analysis inputs"
        );

        // The sync above invalidated the salsa queries that read the files but did
        // not refresh tokens or diagnostics, so refresh them now, unless none changed.
        if synced == 0 {
            return;
        }
        let negotiated = self.negotiated();
        if python_changed && negotiated.semantic_tokens_refresh {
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
                "analysis inputs changed but client supports pull diagnostics without \
                 workspace/diagnostic/refresh; diagnostics may be stale until the \
                 client re-pulls"
            );
            return;
        }

        // Otherwise fall back to refreshing each open doc. The diagnostics job
        // decides whether a doc is a Hydra file, because a changed project
        // file can make it one.
        //
        // Snapshot the map first so every shard guard is released before we
        // take the db lock. Filtering inside `iter()` would read the text —
        // which needs the db lock — while a shard read guard is held, i.e.
        // db → shard, the reverse of the order `get_or_create_input` uses
        // (see the `document_inputs` field docs).
        let candidates: Vec<(Url, DocumentInput)> = self
            .document_inputs
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();
        let open_uris: Vec<Url> = self
            .with_session("did_change_watched_files", |s| {
                let db = s.db.lock();
                candidates
                    .into_iter()
                    // Soft-closed docs have empty text.
                    .filter(|(_, input)| !input.text(&*db).is_empty())
                    .map(|(uri, _)| uri)
                    .collect()
            })
            .unwrap_or_default();
        futures::future::join_all(
            open_uris
                .iter()
                .map(|uri| self.publish_diagnostics_if_needed(uri)),
        )
        .await;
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
