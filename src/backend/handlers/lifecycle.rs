use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use salsa::Setter;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use super::documents::{python_references_registration, sync_registrations};
use super::watched_files::{
    WATCHED_PY_GLOB, WATCHED_YAML_GLOB, ancestor_project_file_glob, watched_project_file_glob,
};
use crate::backend::HydraLspBackend;
use crate::backend::capabilities::{ClientFeatures, server_capabilities};
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::{SessionSnapshot, open_set};
use crate::database::HydraDatabase;
use crate::ide::occurrences::declared_contexts;
use crate::launch::search_python_files;

impl HydraLspBackend {
    pub(super) async fn initialize_response(
        &self,
        params: InitializeParams,
    ) -> Result<InitializeResult> {
        let workspace_root = params
            .root_uri
            .as_ref()
            .and_then(|root_uri| root_uri.to_file_path().ok())
            .map(|path| path.to_string_lossy().to_string());

        self.outbox.log(
            MessageType::INFO,
            format!(
                "Hydrust Server initializing with options: {:?}",
                params.initialization_options
            ),
        );

        let num_threads = self.apply_settings(params.initialization_options.as_ref());
        // Read after the settings, so that a switched-off feature is never
        // advertised as refreshable.
        let client = ClientFeatures::from_capabilities(&params.capabilities)
            .gated_by(self.settings.read().features);
        // `set` cannot fail: `initialize` is the sole writer, once.
        let _ = self.client_features.set(client);
        self.build_pools(num_threads)?;

        let interpreter_path = self.settings.read().python_interpreter.clone();
        self.initialize_session(workspace_root, interpreter_path)?;

        Ok(InitializeResult {
            capabilities: server_capabilities(&client),
            server_info: Some(ServerInfo {
                name: "hydrust".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    pub(super) async fn initialized_notification(&self, _params: InitializedParams) {
        self.register_file_watchers();
        let features = self.settings.read().features;
        let client = self.client_features();
        if (features.rename || features.references) && client.document_registration {
            self.outbox.register_capability(sync_registrations());
        }
        if features.references && client.references_registration {
            self.outbox
                .register_capability(vec![python_references_registration()]);
        }
        self.outbox
            .log(MessageType::INFO, "Hydrust Server initialized");

        if features.diagnostics {
            self.start_python_search().await;
        }
    }

    /// Register file watchers dynamically so the server owns the single
    /// source of truth for which paths trigger `did_change_watched_files`
    /// (see `WATCHED_PY_GLOB`). The client creates the watchers on its side
    /// in response and forwards matching events back to us.
    fn register_file_watchers(&self) {
        if !self.negotiated().watched_files {
            self.outbox.log(
                MessageType::WARNING,
                "Client lacks workspace/didChangeWatchedFiles dynamic registration; \
                     on-disk Python/.pth changes will not invalidate caches",
            );
            return;
        }
        // Workspace folders: the client matches these string globs against
        // them, covering first-party sources and any in-workspace `.venv`.
        let globs = [
            WATCHED_PY_GLOB.to_string(),
            watched_project_file_glob(),
            WATCHED_YAML_GLOB.to_string(),
        ];
        let mut watchers: Vec<_> = globs
            .into_iter()
            .map(|glob| FileSystemWatcher {
                glob_pattern: GlobPattern::String(glob),
                // `None` = watch for create, change, and delete.
                kind: None,
            })
            .collect();
        if self.client_features().relative_patterns {
            watchers.extend(self.outside_watchers());
        } else {
            self.outbox.log(
                MessageType::WARNING,
                "Client lacks relative-pattern watcher support; on-disk changes to \
                         out-of-workspace site-packages/.pth dirs will not invalidate caches",
            );
        }

        let registration = Registration {
            id: "hydra-watched-files".to_string(),
            method: "workspace/didChangeWatchedFiles".to_string(),
            register_options: Some(
                serde_json::to_value(DidChangeWatchedFilesRegistrationOptions { watchers })
                    .expect("watcher registration options serialize"),
            ),
        };
        self.outbox.register_capability(vec![registration]);
    }

    /// The watchers of the directories outside the workspace, each a relative pattern based at
    /// its directory: the string globs never match them. They are the ancestors that can hold
    /// a project file, and the Python search paths (external site-packages, editable `.pth`
    /// targets).
    ///
    /// Symlink model (matches ty / PyCharm: we register the exact
    /// roots the resolver interns under — site-packages roots are already
    /// canonical via ty's environment discovery — and rely on the OS
    /// reporting events under that same path. We keep no real-path to symlink
    /// reverse map, and macOS FSEvents does not fire under symlinked
    /// directories; both are accepted limitations. Do NOT re-canonicalize
    /// roots here, or watched paths would diverge from interned keys.
    fn outside_watchers(&self) -> Vec<FileSystemWatcher> {
        let watcher = |directory, pattern| {
            let base_uri = Url::from_directory_path(&directory).ok()?;
            Some(FileSystemWatcher {
                glob_pattern: GlobPattern::Relative(RelativePattern {
                    base_uri: OneOf::Right(base_uri),
                    pattern,
                }),
                kind: None,
            })
        };
        let ancestors = self.workspace_ancestors().into_iter();
        let roots = self.out_of_workspace_search_roots().into_iter();
        ancestors
            .filter_map(|ancestor| watcher(ancestor, ancestor_project_file_glob()))
            .chain(roots.filter_map(|root| watcher(root, WATCHED_PY_GLOB.to_string())))
            .collect()
    }

    /// Search the Python files of the workspace for Hydra calls before a config is opened, and
    /// the installed packages that they import. Diagnostics that need the first result wait for
    /// it in salsa. Those that need the packages come with the refresh at the end.
    async fn start_python_search(&self) {
        let found_packages = self.search_python_files().await;
        self.with_session("start_python_search", |s| {
            let mut db = s.db.lock();
            if s.python_config.is_searching_packages(&*db) {
                s.python_config
                    .set_is_searching_packages(&mut *db)
                    .to(false);
            }
        });
        if found_packages || self.has_partial_diagnostics.load(Ordering::Relaxed) {
            self.refresh_open_documents("start_python_search").await;
        }
    }

    /// Run the search on a thread of its own, because it can take long and the worker pool can
    /// have one thread. Retries a cancelled search, because opening any document cancels it. The
    /// files that it has read stay in the cache.
    ///
    /// Returns whether it searched installed packages.
    async fn search_python_files(&self) -> bool {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .thread_name(|_| "hydra-search".to_string())
            .build();
        let Ok(pool) = pool.map(OnceLock::from) else {
            return true;
        };
        while let Some(SessionSnapshot { db, python_config }) = self.snapshot() {
            let docs = self.documents();
            let job = move |db: &HydraDatabase| {
                // The first hover needs the `run` directives of every config.
                declared_contexts(db, python_config, &open_set(&docs, db));
                search_python_files(db, python_config)
            };
            match PoolOutcome::from_received(spawn_on_pool(&pool, db, job).await) {
                PoolOutcome::Completed(needs_refresh) => return needs_refresh,
                PoolOutcome::Cancelled => continue,
                PoolOutcome::Panicked(msg) => {
                    tracing::error!(%msg, "the search of the Python files panicked");
                    return true;
                }
            }
        }
        false
    }

    pub(super) async fn shutdown_response(&self) -> Result<()> {
        // The client is still reading at this point, so give whatever is queued
        // a chance to arrive before `exit` tears the runtime down. Bounded, so a
        // client that has stopped reading cannot hold up the exit.
        self.outbox.flush().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tower_lsp::{LanguageServer, LspService};

    use super::*;

    const CONFIG: &str = "db:\n  host: x\n";

    /// The number of diagnostics of a config whose `compose` call was fixed on disk after
    /// `initialized` was handled. The server gets no event for the file, so it reports the
    /// old call only if it had read the file by then.
    async fn diagnostics_after_a_silent_fix() -> usize {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let call = |text: &str| {
            format!(
                "from hydra import compose, initialize\n\nwith initialize(\"conf\"):\n    compose(\"config\", overrides=[\"{text}\"])\n"
            )
        };
        fs::create_dir(root.join("conf")).unwrap();
        fs::write(root.join("conf/config.yaml"), CONFIG).unwrap();
        fs::write(root.join("run.py"), call("db.host")).unwrap();

        let (service, _socket) = LspService::new(HydraLspBackend::new);
        let server = service.inner();
        let params = serde_json::from_value(json!({
            "rootUri": Url::from_file_path(&root).unwrap(),
            "capabilities": { "textDocument": { "diagnostic": {} } },
        }));
        server.initialize(params.unwrap()).await.unwrap();
        server.initialized(InitializedParams {}).await;
        fs::write(root.join("run.py"), call("db.host=y")).unwrap();

        let uri = Url::from_file_path(root.join("conf/config.yaml")).unwrap();
        let opened = json!({
            "textDocument": { "uri": uri, "languageId": "yaml", "version": 0, "text": CONFIG },
        });
        server
            .did_open(serde_json::from_value(opened).unwrap())
            .await;
        let request = json!({ "textDocument": { "uri": uri } });
        let report = server.diagnostic(serde_json::from_value(request).unwrap());
        let report = serde_json::to_value(report.await.unwrap()).unwrap();
        report["items"].as_array().unwrap().len()
    }

    #[tokio::test]
    async fn the_python_files_are_searched_before_a_config_is_opened() {
        assert_eq!(diagnostics_after_a_silent_fix().await, 1);
    }
}
