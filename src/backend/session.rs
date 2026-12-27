//! The analysis session: the salsa database behind its lock, snapshots of it for
//! the pools, and the per-document inputs.

use std::collections::HashMap;
use std::sync::Arc;

use ruff_db::system::{SystemPath, SystemPathBuf};
use salsa::Setter;
use tower_lsp::jsonrpc::{Error, Result};
use tower_lsp::lsp_types::Url;

use super::HydraLspBackend;
use crate::compose::OpenDocuments;
use crate::database::HydraDatabase;
use crate::python::environment::{PythonConfig, resolver_environment};
use crate::yaml::document::{self, Document};

/// Initialized analysis state owned by `HydraLspBackend`.
///
/// `db` lives behind a `Mutex` rather than an `RwLock` because `HydraDatabase`
/// (via `salsa::Storage`) is `Send` but not `Sync` — salsa's storage uses
/// interior mutability that is not safe to share by `&T` across threads.
/// The Mutex is taken only briefly: read handlers acquire it long enough to
/// clone a snapshot (an Arc-share of cached data, microseconds), and writers
/// acquire it long enough to mutate a salsa input. The expensive work runs
/// on independent snapshots outside the lock — see `Session::snapshot`.
///
pub(super) struct Session {
    pub(super) db: parking_lot::Mutex<HydraDatabase>,
    pub(super) python_config: PythonConfig,
}

impl Session {
    /// Cheap, read-only snapshot of the database for concurrent worker use.
    ///
    /// Holds the db lock only long enough to clone the salsa storage (an
    /// Arc-share of cached data — `HydraDatabase: Clone` via
    /// `salsa::Storage`). The returned `SessionSnapshot` is `Send` and
    /// survives independently of the write side; if a writer modifies an
    /// input after the snapshot is taken, salsa cancels in-flight reads on
    /// the snapshot at the next query boundary.
    fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            db: self.db.lock().clone(),
            python_config: self.python_config,
        }
    }
}

/// Cheap, send-safe view of the analysis state. Produced by
/// `Session::snapshot`; consumed by handlers that hand the database to
/// `spawn_on_pool`.
#[derive(Clone)]
pub(super) struct SessionSnapshot {
    pub(super) db: HydraDatabase,
    pub(super) python_config: PythonConfig,
}

/// Each document the editor has opened, by URI. A closed document
/// keeps its entry.
pub(super) type Documents = HashMap<Url, Document>;

/// The documents open in the editor, by path, for a job that runs on a snapshot.
pub(super) struct OpenBuffers {
    by_path: HashMap<String, Document>,
}

impl OpenBuffers {
    /// Index the open documents of `docs`, the map as it was when the protocol thread
    /// made the job. A closed document keeps its input, with no text: it is left out.
    pub(super) fn new(docs: &Documents, db: &HydraDatabase) -> Self {
        let by_path = docs
            .values()
            .filter(|doc| !doc.text(db).is_empty())
            .filter_map(|doc| Some((path_key(doc.path(db)?.as_str(), cfg!(windows)), *doc)))
            .collect();
        Self { by_path }
    }
}

impl OpenDocuments for OpenBuffers {
    fn open_document(&self, path: &SystemPath) -> Option<Document> {
        self.by_path
            .get(&path_key(path.as_str(), cfg!(windows)))
            .copied()
    }
}

fn path_key(path: &str, windows: bool) -> String {
    if !windows {
        return path.to_string();
    }
    let mut key = path.replace('/', "\\");
    if key.as_bytes().get(1) == Some(&b':') {
        key[..1].make_ascii_uppercase();
    }
    key
}

impl HydraLspBackend {
    fn fallback_workspace_root() -> Result<String> {
        let failed = |reason: String| Error {
            code: Error::internal_error().code,
            message: format!("failed to determine workspace root from current directory: {reason}")
                .into(),
            data: None,
        };
        std::env::current_dir()
            .map_err(|error| failed(error.to_string()))?
            .into_os_string()
            .into_string()
            .map_err(|path| {
                failed(format!(
                    "non-utf8 path {}",
                    std::path::PathBuf::from(path).display()
                ))
            })
    }

    pub(super) fn initialize_session(
        &self,
        workspace_root: Option<String>,
        interpreter: Option<String>,
    ) -> Result<()> {
        let workspace_root = match workspace_root {
            Some(workspace_root) => workspace_root,
            None => Self::fallback_workspace_root()?,
        };
        let workspace_root = SystemPathBuf::from(workspace_root);
        let mut db = HydraDatabase::new(&workspace_root);
        let python_config =
            PythonConfig::frozen(&db, workspace_root, interpreter.map(SystemPathBuf::from));
        db.set_python_config(python_config);
        *self.session.write() = Some(Session {
            db: parking_lot::Mutex::new(db),
            python_config,
        });
        Ok(())
    }

    /// Take a cheap snapshot of the analysis state for use on a worker thread.
    ///
    /// Returns `None` (and logs) when the session has not yet been built by
    /// `initialize`. Holds the session read lock and the inner db lock only
    /// long enough to clone the salsa storage; the returned snapshot is
    /// `Send` and can be passed to `spawn_on_pool` without
    /// forcing other handlers to wait and run sequentially.
    pub(super) fn snapshot(&self) -> Option<SessionSnapshot> {
        self.with_session("snapshot", Session::snapshot)
    }

    /// Run `f` with a borrow of the initialized session, returning `None`
    /// (and logging a warning that names `context`) when the session has
    /// not yet been built by `initialize`.
    ///
    /// The outer `RwLock` guard is held for the duration of `f`, but `f`
    /// only sees `&Session` — the inner db lock is acquired by `f` itself, so
    /// concurrent callers with different access patterns do not serialize on the
    /// outer lock.
    pub(super) fn with_session<T>(
        &self,
        context: &'static str,
        f: impl FnOnce(&Session) -> T,
    ) -> Option<T> {
        let session = self.session.read();
        if session.is_none() {
            // Drop the guard before logging so a slow tracing subscriber
            // (file write, stderr lock contention) does not stall every
            // other handler that needs the session.
            drop(session);
            tracing::warn!(context, "session not initialized; ignoring");
            return None;
        }
        Some(f(session.as_ref().expect("checked Some above")))
    }

    /// Python search-path roots that live outside the workspace folder(s).
    ///
    /// These are the site-packages and `.pth`-target directories the resolver
    /// reads from but that a workspace-relative watcher glob would miss (see
    /// `initialized`). Taken from the resolver's own search paths, so each
    /// watched root equals the path the resolver interns under. Nested paths
    /// are collapsed so a parent `**` watcher isn't duplicated by one of its
    /// children.
    pub(super) fn out_of_workspace_search_roots(&self) -> Vec<std::path::PathBuf> {
        self.with_session("out_of_workspace_search_roots", |s| {
            let db = s.db.lock();
            let workspace = s
                .python_config
                .workspace_root(&*db)
                .as_std_path()
                .to_path_buf();
            let environment = resolver_environment(&*db, s.python_config);
            let roots: Vec<ruff_db::system::SystemPathBuf> =
                ty_module_resolver::system_module_search_paths(&*db, environment)
                    // Drop anything under the workspace (already covered by
                    // the workspace-relative glob).
                    .filter(|path| !path.as_std_path().starts_with(&workspace))
                    .map(ToOwned::to_owned)
                    .collect();
            ruff_db::system::deduplicate_nested_paths(roots)
                .map(|path| path.as_std_path().to_path_buf())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    }

    /// The ancestors of the workspace root, closest first. The project file search
    /// goes up through them (see `load_project_file`), and the workspace glob does not
    /// reach them. The workspace root itself is covered by the workspace glob
    /// (`watched_project_file_glob`).
    pub(super) fn workspace_ancestors(&self) -> Vec<std::path::PathBuf> {
        self.with_session("workspace_ancestors", |s| {
            let db = s.db.lock();
            s.python_config
                .workspace_root(&*db)
                .ancestors()
                .skip(1)
                .map(|path| path.as_std_path().to_path_buf())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    }

    /// A snapshot for a request on `doc`, or `None` when the document is
    /// not a Hydra file or the session is not built yet. `context` names the
    /// request in the no-session warning.
    pub(super) fn hydra_snapshot(
        &self,
        doc: Document,
        context: &'static str,
    ) -> Option<SessionSnapshot> {
        self.with_session(context, |s| {
            let db = s.db.lock();
            document::is_hydra_file(&*db, doc).then(|| SessionSnapshot {
                db: db.clone(),
                python_config: s.python_config,
            })
        })
        .flatten()
    }

    /// All documents, to read with no lock. A pool job must get this
    /// from the protocol thread before it starts.
    pub(super) fn documents(&self) -> Arc<Documents> {
        self.documents.read().clone()
    }

    /// The `Document` for `uri`. The map lock is released before this
    /// returns, so a caller can take the db lock next.
    pub(super) fn document(&self, uri: &Url) -> Option<Document> {
        self.documents.read().get(uri).copied()
    }

    /// Get or create a `Document` for a given URI.
    ///
    /// The lookup and the insert are separate steps. No other call can run between
    /// them, because only the protocol thread calls this and it has no `.await`.
    /// Two threads here could create distinct inputs for one URI, which would
    /// orphan one in salsa storage and let stale text leak through.
    ///
    /// Returns `None` when the session is not yet initialized; callers
    /// (notification handlers) should treat that as a no-op. `context` names
    /// the caller in the no-session warning.
    pub(super) fn get_or_create_document(
        &self,
        uri: &Url,
        text: &str,
        version: i32,
        context: &'static str,
    ) -> Option<Document> {
        self.with_session(context, |s| match self.document(uri) {
            Some(doc) => {
                let mut db = s.db.lock();
                doc.set_text(&mut *db).to(text.to_string());
                doc.set_version(&mut *db).to(version);
                doc
            }
            None => {
                let path = uri
                    .to_file_path()
                    .ok()
                    .and_then(|path| SystemPathBuf::from_path_buf(path).ok());
                let doc = Document::new(&*s.db.lock(), text.to_string(), version, path);
                Arc::make_mut(&mut *self.documents.write()).insert(uri.clone(), doc);
                doc
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_db::system::SystemPath;

    /// Build a minimal on-disk venv so `discover_python_environment` returns a
    /// real site-packages directory. Discovery uses a real `OsSystem`, not the
    /// db's system, so this must be an actual filesystem layout. The returned
    /// `TempDir` must be kept alive for the venv to persist.
    fn session_with_real_venv() -> (Session, std::path::PathBuf, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let venv = tmp.path().to_path_buf();
        let site_packages = crate::python::test_support::write_venv(&venv, "3.11");

        let mut db = HydraDatabase::new(SystemPath::new(venv.to_str().unwrap()));
        let venv_path = SystemPathBuf::from(venv.to_string_lossy().into_owned());
        let python_config = PythonConfig::frozen(&db, venv_path.clone(), Some(venv_path));
        db.set_python_config(python_config);
        // Discovery canonicalizes the sys.prefix (e.g. macOS `/var` →
        // `/private/var`), so return the canonical path: simulated watch
        // events then name the same directory the resolver listed, exactly as
        // real events do.
        let site_packages = crate::python::test_support::canonicalize(&site_packages);
        let session = Session {
            db: parking_lot::Mutex::new(db),
            python_config,
        };
        (session, site_packages, tmp)
    }

    #[test]
    fn open_buffers_skip_closed_and_unknown_documents() {
        let root = crate::python::test_support::filesystem_root();
        let mut db = HydraDatabase::new(&root);
        let path = |name: &str| root.join(name);
        let uri = |name: &str| Url::from_file_path(path(name).as_std_path()).unwrap();
        let open = Document::new(&db, "a: 1\n".to_string(), 1, Some(path("open.yaml")));
        let closed = Document::new(&db, "b: 2\n".to_string(), 1, Some(path("closed.yaml")));
        let docs = Documents::from([(uri("open.yaml"), open), (uri("closed.yaml"), closed)]);
        closed.close(&mut db);

        let buffers = OpenBuffers::new(&docs, &db);

        assert_eq!(buffers.open_document(&path("open.yaml")), Some(open));
        assert_eq!(buffers.open_document(&path("closed.yaml")), None);
        assert_eq!(buffers.open_document(&path("other.yaml")), None);
    }

    /// A client can encode a path in a URI that `Url::from_file_path` does not give,
    /// such as `c%3A` from VS Code on Windows. The lookup goes by path, so it still
    /// finds the document.
    #[test]
    fn open_buffers_find_a_document_whose_uri_has_another_encoding() {
        let root = crate::python::test_support::filesystem_root();
        let db = HydraDatabase::new(&root);
        let path = root.join("db").join("new-db.yaml");
        let rebuilt = Url::from_file_path(path.as_std_path()).unwrap();
        let sent = Url::parse(&rebuilt.as_str().replace("new-db", "new%2Ddb")).unwrap();
        assert_ne!(sent, rebuilt);
        let from_uri = SystemPathBuf::from_path_buf(sent.to_file_path().unwrap()).unwrap();
        assert_eq!(from_uri, path);
        let doc = Document::new(&db, "a: 1\n".to_string(), 1, Some(from_uri));
        let docs = Documents::from([(sent, doc)]);

        assert_eq!(OpenBuffers::new(&docs, &db).open_document(&path), Some(doc));
    }

    #[test]
    fn path_key_joins_the_windows_forms_of_one_path() {
        let key = |path: &str| path_key(path, true);
        assert_eq!(
            key(r"c:\Users\me\conf\db\new.yaml"),
            r"C:\Users\me\conf\db\new.yaml"
        );
        assert_eq!(
            key(r"C:\Users\me\conf\db/new.yaml"),
            r"C:\Users\me\conf\db\new.yaml"
        );
        assert_eq!(key(r"\\server\share\a.yaml"), r"\\server\share\a.yaml");
        // Elsewhere a `\` is a file name character, and the case of a name counts.
        assert_eq!(path_key(r"/c:/a\b.yaml", false), r"/c:/a\b.yaml");
    }

    /// The salsa write of an edit waits for every snapshot to drop. A job that holds
    /// one must still be able to read an open document, or neither finishes.
    #[test]
    fn a_job_reads_open_documents_while_an_edit_waits_for_its_snapshot() {
        use std::sync::mpsc;
        use std::time::Duration;

        let mut db = HydraDatabase::new(&crate::python::test_support::filesystem_root());
        let path = crate::python::test_support::filesystem_root().join("config.yaml");
        let doc = Document::new(&db, "a: 1\n".to_string(), 1, Some(path.clone()));
        let uri = Url::from_file_path(path.as_std_path()).unwrap();
        // What `documents` gives a job, before the edit.
        let docs = Arc::new(Documents::from([(uri, doc)]));
        let snapshot = db.clone();
        let (edit_started, wait_for_edit) = mpsc::channel::<()>();
        let (done, finished) = mpsc::channel::<&'static str>();

        std::thread::scope(|scope| {
            let edit_done = done.clone();
            scope.spawn(move || {
                edit_started.send(()).unwrap();
                doc.set_text(&mut db).to("a: 2\n".to_string());
                edit_done.send("edit").unwrap();
            });
            scope.spawn(move || {
                wait_for_edit.recv().unwrap();
                // Let the write start to wait for this snapshot.
                std::thread::sleep(Duration::from_millis(300));
                let open = OpenBuffers::new(&docs, &snapshot);
                assert_eq!(open.open_document(&path), Some(doc));
                drop(snapshot);
                done.send("job").unwrap();
            });

            for _ in 0..2 {
                if finished.recv_timeout(Duration::from_secs(8)).is_err() {
                    // The threads cannot be joined: they wait for each other.
                    eprintln!("deadlock: the edit and the job wait for each other");
                    std::process::abort();
                }
            }
        });
    }

    /// Syncing a created or deleted `.pth`, as `did_change_watched_files`
    /// does, is enough for the search paths to pick up the change.
    #[test]
    fn syncing_a_pth_file_refreshes_search_paths() {
        use ruff_db::files::File;

        let (session, site_packages, tmp) = session_with_real_venv();
        let editable = crate::python::test_support::canonicalize(tmp.path()).join("editable_src");
        std::fs::create_dir_all(&editable).unwrap();
        let pth = site_packages.join("editable.pth");
        let pth_sys = SystemPath::from_std_path(&pth).unwrap();

        let has_editable = |session: &Session| {
            let db = session.db.lock();
            let environment = resolver_environment(&*db, session.python_config);
            ty_module_resolver::editable_search_paths(&*db, environment)
                .any(|path| path.as_std_path() == editable)
        };
        assert!(!has_editable(&session));

        std::fs::write(&pth, format!("{}\n", editable.display())).unwrap();
        File::sync_path(&mut *session.db.lock(), pth_sys);
        assert!(has_editable(&session), "a created .pth must be picked up");

        std::fs::remove_file(&pth).unwrap();
        File::sync_path(&mut *session.db.lock(), pth_sys);
        assert!(!has_editable(&session), "a deleted .pth must be dropped");
    }
}
