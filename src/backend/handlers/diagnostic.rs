//! Diagnostics for a Hydra document: answered on request for a pull client,
//! or published after each edit for a push client.

use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use crate::backend::HydraLspBackend;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::SessionSnapshot;
use crate::ide::diagnostics::report::{
    build_diagnostic_report, document_diagnostics, empty_full_report,
};
use crate::yaml::document::{self, DocumentInput};

/// What to do with the result of the diagnostics validation task.
#[derive(Debug, PartialEq, Eq)]
enum DiagAction {
    /// Publish these diagnostics to the client.
    Publish(Vec<Diagnostic>),
    /// Do nothing — the round was superseded (cancelled) or the receiver was
    /// dropped. Leaves any previously published diagnostics intact.
    Skip,
    /// The task panicked; log the message and publish nothing.
    LogPanic(String),
}

/// Map a diagnostics task outcome to a [`DiagAction`]. Pure so it can be tested
/// without a live `Client` or rayon pool.
fn classify_diag_outcome(
    outcome: std::result::Result<
        PoolOutcome<Vec<Diagnostic>>,
        tokio::sync::oneshot::error::RecvError,
    >,
) -> DiagAction {
    match PoolOutcome::from_received(outcome) {
        PoolOutcome::Completed(diagnostics) => DiagAction::Publish(diagnostics),
        PoolOutcome::Cancelled => DiagAction::Skip,
        PoolOutcome::Panicked(msg) => DiagAction::LogPanic(msg),
    }
}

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
        let Some(input) = self.document_input(&uri) else {
            return Ok(empty_full_report());
        };

        let Some(SessionSnapshot {
            db: db_snapshot,
            python_config,
        }) = self.snapshot()
        else {
            return Ok(empty_full_report());
        };
        let (rule_levels, defaults) = {
            let settings = self.settings.read();
            (settings.rule_levels.clone(), settings.instantiate_defaults)
        };

        // The push path's parse + validate, but on the worker pool, inside the
        // pool's catch_unwind so a `salsa::Cancelled` unwind is caught rather
        // than aborting the process.
        let join_result = spawn_on_pool(&self.worker_pool, db_snapshot, move |db| {
            if !document::is_hydra_file(db, input) {
                return Vec::new();
            }
            document_diagnostics(db, input, &rule_levels, defaults, python_config)
        })
        .await;

        match classify_diag_outcome(join_result) {
            DiagAction::Publish(diagnostics) => Ok(build_diagnostic_report(
                diagnostics,
                params.previous_result_id.as_deref(),
            )),
            // A newer revision superseded this round. Tell the client to re-pull
            // instead of retrying server-side.
            DiagAction::Skip => Err(server_cancelled_error()),
            DiagAction::LogPanic(msg) => {
                tracing::error!(%msg, "validate_document task panicked (pull)");
                Ok(empty_full_report())
            }
        }
    }

    /// Clear any diagnostics previously published for `uri`.
    ///
    /// Starts a new push round first, so a push still in flight for `uri` cannot
    /// publish over the clear.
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

    /// After a document is opened or edited: publish its diagnostics if it is a
    /// Hydra file, or clear any previously published if it is not. Both only for
    /// a push client, and only while diagnostics are enabled. `context` names
    /// the caller in the no-session warning.
    pub(super) async fn refresh_after_edit(
        &self,
        uri: &Url,
        input: DocumentInput,
        context: &'static str,
    ) {
        // Cached salsa check, so this is cheap on the warm path.
        let is_hydra = self
            .with_session(context, |s| {
                let db = s.db.lock();
                document::is_hydra_file(&*db, input)
            })
            .unwrap_or(false);
        if self.settings.read().features.diagnostics {
            if is_hydra {
                self.publish_diagnostics_if_needed(uri).await;
            } else {
                self.clear_diagnostics_if_needed(uri);
            }
        }
    }

    /// Publish diagnostics for a document (push fallback for non-pull clients).
    ///
    /// Computes on a snapshot on the worker pool, as pull does, so the runtime
    /// thread stays free for other requests meanwhile. Each call starts a new
    /// push round for `uri`, and a result is published only while its round is
    /// still the latest, so a superseded round never publishes over a newer one.
    /// A round cancelled by a write that left it the latest, such as an edit to
    /// another document, is retried; the push client has no retrigger to ask
    /// for it again.
    async fn publish_diagnostics_for_document(&self, uri: &Url) {
        // Start the round before the first await: callers have just written the
        // input, and a later edit must find this round already started.
        let round = self.start_push_round(uri);

        // Callers (`did_open`, `did_change`) always create the input first, so a
        // missing entry is a programmer error rather than a runtime concern.
        let Some(input) = self.document_input(uri) else {
            debug_assert!(
                false,
                "publish_diagnostics_for_document called for {} with no DocumentInput; \
                 did_open/did_change should always create one first",
                uri
            );
            tracing::warn!(%uri, "no DocumentInput for diagnostics; skipping");
            return;
        };
        // An unbuilt pool resolves every job as cancelled, which would retry forever.
        if self.worker_pool.get().is_none() {
            return;
        }

        let (rule_levels, defaults) = {
            let settings = self.settings.read();
            (settings.rule_levels.clone(), settings.instantiate_defaults)
        };
        loop {
            let Some(SessionSnapshot { db, python_config }) = self.snapshot() else {
                return;
            };
            let rule_levels = rule_levels.clone();
            let outcome = spawn_on_pool(&self.worker_pool, db, move |db| {
                if !document::is_hydra_file(db, input) {
                    return Vec::new();
                }
                document_diagnostics(db, input, &rule_levels, defaults, python_config)
            })
            .await;

            if !self.is_latest_push_round(uri, round) {
                return;
            }
            match classify_diag_outcome(outcome) {
                DiagAction::Publish(diagnostics) => {
                    self.outbox
                        .publish_diagnostics(uri.clone(), diagnostics, None);
                    return;
                }
                DiagAction::Skip => continue,
                DiagAction::LogPanic(msg) => {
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
///
/// `retrigger_request: true` asks the client to re-pull, which replaces any
/// server-side retry loop with demand-driven retry.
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
    use super::*;
    use crate::backend::pools::single_thread_pool;
    use crate::database::tests::TestDb;
    use salsa::Setter;
    use std::time::Duration;

    // --- Test B: classify_diag_outcome (pure) ---

    #[test]
    fn classify_publishes_on_completion() {
        let diags: Vec<Diagnostic> = vec![Diagnostic::default()];
        assert_eq!(
            classify_diag_outcome(Ok(PoolOutcome::Completed(diags.clone()))),
            DiagAction::Publish(diags)
        );
    }

    #[test]
    fn classify_skips_on_cancellation() {
        assert_eq!(
            classify_diag_outcome(Ok(PoolOutcome::Cancelled)),
            DiagAction::Skip
        );
    }

    #[test]
    fn classify_skips_on_recv_error() {
        // A dropped sender is the only way to obtain a real RecvError.
        let (tx, rx) = tokio::sync::oneshot::channel::<PoolOutcome<Vec<Diagnostic>>>();
        drop(tx);
        let err = rx.blocking_recv().unwrap_err();
        assert_eq!(classify_diag_outcome(Err(err)), DiagAction::Skip);
    }

    #[test]
    fn classify_logs_on_panic() {
        assert_eq!(
            classify_diag_outcome(Ok(PoolOutcome::Panicked("kaboom".to_string()))),
            DiagAction::LogPanic("kaboom".to_string())
        );
    }

    // --- Test C2: parsed_yaml on the diagnostics route is cancel-safe ---

    /// Fix-guard (not a red-first repro): the diagnostics publisher must run its
    /// `document::parsed_yaml` call *inside* `spawn_on_pool`, so a concurrent
    /// write that cancels it mid-flight surfaces as `PoolOutcome::Cancelled`
    /// (→ `DiagAction::Skip`) instead of an uncaught `salsa::Cancelled` panic on
    /// the task. This drives the exact parse the fix moves onto the pool:
    /// `parsed_yaml` on a cloned snapshot, cancelled by `set_text(&mut db)` on
    /// another thread. Because every salsa `fetch` begins with a cancellation
    /// check, looping `parsed_yaml` reliably observes the pending flag the
    /// blocked writer sets, exactly as the checkpoint loop in
    /// `pools::tests::salsa_cancellation_is_caught_and_classified`.
    #[tokio::test]
    async fn parsed_yaml_cancellation_on_pool_classifies_as_skip() {
        let pool = single_thread_pool();

        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, "# @hydra\nmodel:\n  _target_: a.B\n".to_string(), 1);
        // Snapshot shares storage with `db`; a `&mut db` write cancels queries
        // running on this handle. `DocumentInput` is a `Copy` salsa id, so the
        // move-closure copy below leaves `input` usable by the writer thread.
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
                let _ = document::parsed_yaml(db, input);
                std::thread::yield_now();
            }
            panic!("cancellation flag was never observed");
        });

        started_rx.recv().expect("worker never started");
        // `set_text(&mut db)` blocks in salsa's cancel_others until the snapshot
        // handle is released, so it must run on its own thread.
        let writer = std::thread::spawn(move || {
            input
                .set_text(&mut db)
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
        // The publisher relies on this exact classification to skip (not clear)
        // diagnostics for a superseded round.
        assert_eq!(classify_diag_outcome(Ok(outcome)), DiagAction::Skip);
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
