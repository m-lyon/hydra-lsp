use dashmap::DashMap;
use parking_lot::RwLock;
use ruff_db::system::SystemPathBuf;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use tower_lsp::Client;
use tower_lsp::lsp_types::Url;

mod capabilities;
mod handlers;
mod outbox;
mod pools;
mod server;
mod session;

pub use capabilities::{HydrustCapabilities, NegotiatedFeatures};
pub use server::{lsp_service, serve};

use capabilities::{ClientFeatures, Settings};
use outbox::ClientOutbox;
use session::{Documents, Session};

use crate::yaml::document::Document;

pub struct HydraLspBackend {
    /// Everything the server sends to the client goes through here.
    ///
    /// There is deliberately no `Client` on this struct. Awaiting the client
    /// from a handler can wedge the whole server once the client's pipe
    /// closes — see the [`outbox`](outbox) module docs — so the only
    /// `Client` in the process lives in the outbox's drain task.
    outbox: ClientOutbox,
    settings: Arc<RwLock<Settings>>,
    /// Initialized lazily on `initialize`. `None` means a notification
    /// arrived before `initialize` (LSP protocol violation) — handlers log
    /// a warning and ignore the event. The outer `RwLock` only guards the
    /// `Option`; once set, concurrent reads share the inner `Session`'s
    /// db lock so unrelated operations do not all have to proceed sequentially
    /// through a single backend-wide mutex.
    session: Arc<parking_lot::RwLock<Option<Session>>>,
    /// Map from document URI to its salsa input handle.
    ///
    /// Only the protocol thread uses this field. A pool job gets a clone of the
    /// `Arc` before it starts ([`documents`](Self::documents)), and
    /// reads it with no lock. A diagnostics job uses it to read another open
    /// document in place of its file on disk. `get_or_create_document` changes the
    /// map only when it adds a document: it then copies the map if a job still
    /// holds the old one.
    ///
    /// Never hold the guard of this lock while taking `Session::db.lock()` or
    /// writing to salsa: a salsa write waits for every snapshot to drop. Copy the
    /// (`Copy`) `Document` or clone the `Arc`, and let the guard drop first.
    ///
    /// This map retains one entry per unique URI ever opened — salsa
    /// exposes no API to remove an `#[salsa::input]` from storage. On `did_close` we soft-close
    /// the input via `Document::close`, which clears the source
    /// `String` (the dominant per-document cost); the input slot itself
    /// remains so a subsequent `did_open` for the same URI reuses it.
    /// Per-URI overhead is therefore O(slot header), independent of file
    /// size. Per-query LRUs (`lru = 512`) bound cached computation memory.
    documents: RwLock<Arc<Documents>>,
    /// The text of each open file that is not a config, from its last edit. A rename does not
    /// change a file with text that is not on disk, and references give places in this text.
    ///
    /// Only the protocol thread uses this field, like `documents`.
    other_files: RwLock<Arc<HashMap<PathBuf, String>>>,
    /// The old and the new path of each file move in the edit of the last rename. The client can
    /// send `workspace/willRenameFiles` for them, but the edit already has all the changes.
    own_moves: RwLock<Vec<(SystemPathBuf, SystemPathBuf)>>,
    /// The latest push-diagnostics round started for each document; only that
    /// round may publish. See `docs/threading-model.md`.
    push_rounds: DashMap<Url, u64>,
    /// The files that the latest diagnostics of each document depend on through a launch,
    /// so that a document is refreshed when a launch stops loading it. With diagnostics off,
    /// those of its latest semantic tokens.
    ///
    /// The job writes its entry while it holds its snapshot. An edit waits for
    /// that snapshot, so the search after the edit sees the entry.
    launch_files: Arc<DashMap<Document, HashSet<String>>>,
    /// Whether a diagnostics job left out what the search of the installed packages can change.
    /// The job sets it while it holds its snapshot, so the end of the search sees it.
    has_partial_diagnostics: Arc<AtomicBool>,
    /// Rayon pool for requests on the interactive path: hover,
    /// signature_help, goto_definition and semantic_tokens.
    ///
    /// Separate from the worker pool so a diagnostics run cannot occupy every
    /// thread and leave a hover waiting. Note the isolation is over threads,
    /// not over work: both pools reach `resolved_definition`, and when two
    /// requests want the same key salsa blocks one until the other finishes,
    /// whichever pools they came from.
    ///
    /// Defaults to 2 threads — see [`pool_sizes`](pools::pool_sizes) for why.
    /// Built exactly once, in `initialize` (`build_pools`), where the user's
    /// `numThreads` setting is available.
    latency_pool: OnceLock<rayon::ThreadPool>,
    /// Rayon pool for background work (diagnostics validation, future
    /// workspace-wide analysis).
    ///
    /// Defaults to 3 threads — see [`pool_sizes`](pools::pool_sizes). Built
    /// alongside `latency_pool`, and overridable through `numThreads`.
    worker_pool: OnceLock<rayon::ThreadPool>,
    /// What the client advertised in its `initialize` capabilities. Set exactly
    /// once, in `initialize`, like the pools, and read through
    /// [`Self::client_features`] and [`Self::negotiated`], which report
    /// everything off until then.
    client_features: OnceLock<ClientFeatures>,
}

impl std::fmt::Debug for HydraLspBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HydraLspBackend")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl HydraLspBackend {
    /// # Panics
    ///
    /// Panics if called outside a tokio runtime: the outbox spawns a task.
    pub fn new(client: Client) -> Self {
        Self {
            outbox: ClientOutbox::spawn(client),
            settings: Arc::new(RwLock::new(Settings::default())),
            session: Arc::new(parking_lot::RwLock::new(None)),
            documents: RwLock::new(Arc::default()),
            other_files: RwLock::default(),
            own_moves: RwLock::default(),
            push_rounds: DashMap::new(),
            launch_files: Arc::default(),
            has_partial_diagnostics: Arc::default(),
            latency_pool: OnceLock::new(),
            worker_pool: OnceLock::new(),
            client_features: OnceLock::new(),
        }
    }

    fn client_features(&self) -> ClientFeatures {
        self.client_features.get().copied().unwrap_or_default()
    }

    /// The optional behaviours on for this session: the same flags the
    /// `experimental.hydrust` block advertised.
    ///
    /// - `pull_diagnostics`: answer `textDocument/diagnostic` and stop pushing
    ///   diagnostics proactively; without it, push via `publish_diagnostics`.
    /// - `watched_files`: register our own file watchers on `initialized`, so
    ///   the client does not need to configure any.
    /// - `diagnostic_refresh`: nudge the client to re-pull with
    ///   `workspace/diagnostic/refresh` instead of re-publishing each open
    ///   document ourselves. Off when the user switched off diagnostics.
    /// - `semantic_tokens_refresh`: ask the client to re-request tokens with
    ///   `workspace/semanticTokens/refresh` after a watched file, or an
    ///   open config that another one depends on, changes. Off when the user switched off semantic tokens.
    fn negotiated(&self) -> NegotiatedFeatures {
        self.client_features().negotiated
    }
}
