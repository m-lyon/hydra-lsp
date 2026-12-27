//! Diagnostics for a Hydra document: answered on request for a pull client,
//! or published after each edit for a push client.

use std::sync::atomic::Ordering;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::jsonrpc::Result;

use crate::backend::HydraLspBackend;
use crate::backend::capabilities::DiagnosticDelivery;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::{SessionSnapshot, open_set};
use crate::config::path_key;
use crate::database::HydraDatabase;
use crate::ide::diagnostics::report::{
    build_diagnostic_report, document_diagnostics, empty_full_report,
};
use crate::ide::launches::OpenLaunches;
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;
use crate::yaml::is_yaml_path;
use tower_lsp::lsp_types::*;

impl HydraLspBackend {
    /// Pull diagnostics: answer a `textDocument/diagnostic` request.
    ///
    /// Runs the same parse + validate closure the push path uses, but on a
    /// detached snapshot on the worker pool so latency-sensitive requests keep
    /// their thread capacity. When a concurrent write bumps the salsa revision
    /// mid-compute the round is cancelled; we surface that as an LSP
    /// `ServerCancelled` error with `retrigger_request: true` so the client
    /// re-pulls — demand-driven retry, no server-side attempt counter.
    pub(super) async fn diagnostic_response(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        let uri = params.text_document.uri;

        // Diagnostics disabled, unknown document, or no session: report an empty
        // full report rather than an error (the client shows nothing).
        if !self.settings.read().features.diagnostics {
            return Ok(empty_full_report());
        }
        let Some(doc) = self.document(&uri) else {
            return Ok(empty_full_report());
        };

        let Some(snapshot) = self.snapshot() else {
            return Ok(empty_full_report());
        };
        // The push path's parse + validate, but on the worker pool, inside the
        // pool's catch_unwind so a `salsa::Cancelled` unwind is caught rather
        // than aborting the process.
        let job = self.diagnostics_job(doc);
        let outcome = self
            .run_document_job(&self.worker_pool, snapshot, doc, job)
            .await;

        match outcome {
            PoolOutcome::Completed(diagnostics) => Ok(build_diagnostic_report(
                diagnostics,
                params.previous_result_id.as_deref(),
            )),
            // A newer revision superseded this round. Tell the client to re-pull
            // instead of retrying server-side.
            PoolOutcome::Cancelled => Err(server_cancelled_error()),
            PoolOutcome::Panicked(msg) => {
                tracing::error!(%msg, "validate_document task panicked (pull)");
                Ok(empty_full_report())
            }
        }
    }

    /// The job that computes the diagnostics of `doc`.
    fn diagnostics_job(
        &self,
        doc: Document,
    ) -> impl FnOnce(&HydraDatabase, PythonConfig) -> Vec<Diagnostic> + Clone + Send + 'static {
        let (rule_levels, defaults) = {
            let settings = self.settings.read();
            (settings.rule_levels.clone(), settings.instantiate_defaults)
        };
        let docs = self.documents();
        let related_information = self.client_features().related_information;
        let launch_files = self.launch_files.clone();
        let has_partial_diagnostics = self.has_partial_diagnostics.clone();
        move |db, python_config| {
            let open = open_set(&docs, db);
            let known = OpenLaunches::new(db, python_config, &open);
            let diagnostics = document_diagnostics(
                db,
                doc,
                &rule_levels,
                defaults,
                python_config,
                &known,
                related_information,
            );
            launch_files.insert(doc, known.launch_files(db, python_config, doc));
            if known.can_change(db, python_config) {
                has_partial_diagnostics.store(true, Ordering::Relaxed);
            }
            diagnostics
        }
    }

    fn clear_diagnostics(&self, uri: &Url) {
        self.start_push_round(uri);
        self.outbox
            .publish_diagnostics(uri.clone(), Vec::new(), None);
    }

    /// Clear diagnostics only when the client relies on push.
    ///
    /// Pull clients own their diagnostic state (they stop requesting a closed
    /// document), so there is nothing for the server to clear.
    pub(super) fn clear_diagnostics_if_needed(&self, uri: &Url) {
        if self.negotiated().pull_diagnostics {
            return;
        }
        self.clear_diagnostics(uri);
    }

    /// Publish diagnostics only when the client relies on push.
    ///
    /// Pull clients fetch diagnostics via `textDocument/diagnostic`; pushing to
    /// them would be redundant, so this is a no-op for them.
    pub(super) async fn publish_diagnostics_if_needed(&self, uri: &Url) {
        if self.negotiated().pull_diagnostics {
            return;
        }
        self.publish_diagnostics_for_document(uri).await;
    }

    /// After a document is opened or edited: publish its diagnostics, for a push client and while
    /// diagnostics are enabled, and refresh the open documents that depend on it. A document
    /// that is not a Hydra file gets an empty list, which clears what was published before.
    pub(super) async fn publish_and_refresh_dependents(&self, uri: &Url) {
        if self.settings.read().features.diagnostics {
            self.publish_diagnostics_if_needed(uri).await;
        }
        self.refresh_dependents(uri).await;
    }

    /// Refresh the diagnostics and semantic tokens of the other open documents that can
    /// depend on the config `uri`. A pull client re-pulls all of them.
    pub(super) async fn refresh_dependents(&self, uri: &Url) {
        let path = uri
            .to_file_path()
            .ok()
            .and_then(|path| SystemPathBuf::from_path_buf(path).ok())
            .filter(|path| is_yaml_path(path.as_std_path()));
        let Some(path) = path else {
            return;
        };
        let negotiated = self.negotiated();
        let delivery = negotiated.diagnostic_delivery();
        let refresh_diagnostics =
            self.settings.read().features.diagnostics && delivery != DiagnosticDelivery::PullOnly;
        if !refresh_diagnostics && !negotiated.semantic_tokens_refresh {
            return;
        }
        let dependents = self.find_dependents(uri, &path).await.unwrap_or_default();
        if dependents.is_empty() {
            return;
        }
        if negotiated.semantic_tokens_refresh {
            self.outbox.semantic_tokens_refresh();
        }
        if !refresh_diagnostics {
            return;
        }
        match delivery {
            DiagnosticDelivery::Push => self.publish_documents(&dependents).await,
            DiagnosticDelivery::PullWithRefresh => self.outbox.workspace_diagnostic_refresh(),
            DiagnosticDelivery::PullOnly => {}
        }
    }

    /// The open documents to refresh after a change to the config `uri`, which is at `path`.
    /// Retries a cancelled search, because an edit to any document cancels it. `None` when there
    /// is no result, or when a newer edit of `uri` runs its own search.
    async fn find_dependents(&self, uri: &Url, path: &SystemPath) -> Option<Vec<Url>> {
        self.worker_pool.get()?;
        let mut searched_version = None;
        loop {
            let SessionSnapshot { db, python_config } = self.snapshot()?;
            let version = self.document(uri).map(|doc| doc.version(&db));
            if *searched_version.get_or_insert(version) != version {
                return None;
            }
            let job = self.dependents_job(uri.clone(), path.to_path_buf(), python_config);
            let outcome = spawn_on_pool(&self.worker_pool, db, job).await;
            match PoolOutcome::from_received(outcome) {
                PoolOutcome::Completed(dependents) => return Some(dependents),
                PoolOutcome::Cancelled => continue,
                PoolOutcome::Panicked(msg) => {
                    tracing::error!(%msg, "dependents task panicked");
                    return None;
                }
            }
        }
    }

    /// The job that finds the open documents to refresh after a change to `changed`, the
    /// config at `path`.
    fn dependents_job(
        &self,
        changed: Url,
        path: SystemPathBuf,
        python_config: PythonConfig,
    ) -> impl FnOnce(&HydraDatabase) -> Vec<Url> + Send + 'static {
        let docs = self.documents();
        let launch_files = self.launch_files.clone();
        move |db| {
            let open = open_set(&docs, db);
            let known = OpenLaunches::new(db, python_config, &open);
            let dependents = known.dependents(db, python_config, &path);
            let changed_key = path_key(&path);
            let depended_before = |doc: &Document| {
                launch_files
                    .get(doc)
                    .is_some_and(|files| files.contains(&changed_key))
            };
            docs.iter()
                .filter(|(uri, doc)| **uri != changed && !doc.text(db).is_empty())
                .filter(|(_, doc)| dependents.contains(doc) || depended_before(doc))
                .map(|(uri, _)| uri.clone())
                .collect()
        }
    }

    /// Publish the diagnostics of every open document. For a push client only.
    pub(super) async fn publish_open_documents(&self, caller: &'static str) {
        debug_assert!(!self.negotiated().pull_diagnostics);
        let docs = self.documents();
        let open_uris: Vec<Url> = self
            .with_session(caller, |s| {
                let db = s.db.lock();
                docs.iter()
                    // Soft-closed docs have empty text.
                    .filter(|(_, doc)| !doc.text(&*db).is_empty())
                    .map(|(uri, _)| uri.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.publish_documents(&open_uris).await;
    }

    async fn publish_documents(&self, uris: &[Url]) {
        let published = uris
            .iter()
            .map(|uri| self.publish_diagnostics_for_document(uri));
        futures::future::join_all(published).await;
    }

    /// Publish diagnostics for a document (push fallback for non-pull clients).
    ///
    /// Computes on the worker pool. Publishes only while its push round is the latest,
    /// and retries a cancelled round.
    async fn publish_diagnostics_for_document(&self, uri: &Url) {
        let round = self.start_push_round(uri);

        let Some(doc) = self.document(uri) else {
            debug_assert!(
                false,
                "publish_diagnostics_for_document called for {} with no Document; \
                 did_open/did_change should always create one first",
                uri
            );
            tracing::warn!(%uri, "no Document for diagnostics; skipping");
            return;
        };
        if self.worker_pool.get().is_none() {
            return;
        }

        loop {
            let Some(SessionSnapshot { db, python_config }) = self.snapshot() else {
                return;
            };
            let job = self.diagnostics_job(doc);
            let outcome =
                spawn_on_pool(&self.worker_pool, db, move |db| job(db, python_config)).await;
            let outcome = PoolOutcome::from_received(outcome);

            if !self.is_latest_push_round(uri, round) {
                return;
            }
            match outcome {
                PoolOutcome::Completed(diagnostics) => {
                    self.outbox
                        .publish_diagnostics(uri.clone(), diagnostics, None);
                    return;
                }
                PoolOutcome::Cancelled => continue,
                PoolOutcome::Panicked(msg) => {
                    tracing::error!(%msg, "validate_document task panicked (push)");
                    return;
                }
            }
        }
    }

    /// Start a new push round for `uri`, superseding any still in flight, and
    /// return its number.
    fn start_push_round(&self, uri: &Url) -> u64 {
        let mut round = self.push_rounds.entry(uri.clone()).or_insert(0);
        *round += 1;
        *round
    }

    fn is_latest_push_round(&self, uri: &Url, round: u64) -> bool {
        self.push_rounds
            .get(uri)
            .is_some_and(|latest| *latest == round)
    }
}

/// The LSP `ServerCancelled` error for a superseded pull-diagnostic round.
fn server_cancelled_error() -> tower_lsp::jsonrpc::Error {
    tower_lsp::jsonrpc::Error {
        code: tower_lsp::jsonrpc::ErrorCode::ServerError(-32802), // LSP ServerCancelled
        message: "diagnostics superseded by a newer revision".into(),
        data: serde_json::to_value(DiagnosticServerCancellationData {
            retrigger_request: true,
        })
        .ok(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use salsa::Setter;

    use super::*;
    use crate::backend::pools::single_thread_pool;
    use crate::database::tests::TestDb;
    use crate::yaml::document;

    #[test]
    fn a_dropped_sender_is_a_cancelled_round() {
        // A dropped sender is the only way to obtain a real RecvError.
        let (tx, rx) = tokio::sync::oneshot::channel::<PoolOutcome<Vec<Diagnostic>>>();
        drop(tx);
        let err = rx.blocking_recv().unwrap_err();
        let outcome: PoolOutcome<Vec<Diagnostic>> = PoolOutcome::from_received(Err(err));
        assert!(matches!(outcome, PoolOutcome::Cancelled));
    }

    /// Fix-guard (not a red-first repro): the diagnostics publisher must run its
    /// `document::parsed_yaml` call *inside* `spawn_on_pool`, so a concurrent
    /// write that cancels it mid-flight surfaces as `PoolOutcome::Cancelled`
    /// instead of an uncaught `salsa::Cancelled` panic on
    /// the task. This drives the exact parse the fix moves onto the pool:
    /// `parsed_yaml` on a cloned snapshot, cancelled by `set_text(&mut db)` on
    /// another thread. Because every salsa `fetch` begins with a cancellation
    /// check, looping `parsed_yaml` reliably observes the pending flag the
    /// blocked writer sets, exactly as the checkpoint loop in
    /// `pools::tests::salsa_cancellation_is_caught_and_classified`.
    #[tokio::test]
    async fn parsed_yaml_cancellation_on_pool_is_a_cancelled_outcome() {
        let pool = single_thread_pool();

        let mut db = TestDb::new();
        let doc = Document::new(
            &db,
            "# @hydra\nmodel:\n  _target_: a.B\n".to_string(),
            1,
            None,
        );
        // Snapshot shares storage with `db`; a `&mut db` write cancels queries
        // running on this handle. `Document` is a `Copy` salsa id, so the
        // move-closure copy below leaves `doc` usable by the writer thread.
        let snapshot = db.clone();

        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel::<()>();

        let rx = spawn_on_pool(&pool, snapshot, move |db| {
            started_tx.send(()).expect("main receiver dropped");
            proceed_rx.recv().expect("main sender dropped");
            // Re-run the diagnostics-route parse until the concurrent writer
            // sets the cancellation flag; the next `fetch` then unwinds with
            // `salsa::Cancelled`. The bound + outer timeout keep a
            // mis-choreographed race from hanging.
            for _ in 0..100_000_000_u64 {
                let _ = document::parsed_yaml(db, doc);
                std::thread::yield_now();
            }
            panic!("cancellation flag was never observed");
        });

        started_rx.recv().expect("worker never started");
        // `set_text(&mut db)` blocks in salsa's cancel_others until the snapshot
        // handle is released, so it must run on its own thread.
        let writer = std::thread::spawn(move || {
            doc.set_text(&mut db)
                .to("# @hydra\nmodel:\n  _target_: c.D\n".to_string());
        });
        proceed_tx.send(()).expect("worker receiver dropped");

        let outcome = tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .expect("timed out waiting for cancellation")
            .expect("sender dropped");
        assert!(
            matches!(outcome, PoolOutcome::Cancelled),
            "expected Cancelled, got {outcome:?}"
        );
        writer.join().expect("writer thread panicked");
    }

    #[test]
    fn server_cancelled_error_uses_lsp_code_and_retrigger() {
        let err = server_cancelled_error();
        assert!(matches!(
            err.code,
            tower_lsp::jsonrpc::ErrorCode::ServerError(-32802)
        ));
        let data = err.data.expect("cancellation carries data");
        let cancellation: DiagnosticServerCancellationData =
            serde_json::from_value(data).expect("valid cancellation data");
        assert!(cancellation.retrigger_request);
    }
}
