//! Requests about the cursor position: hover, signature help, go to definition
//! and completion. Each runs as one job on the latency pool, against one
//! session snapshot, from the YAML parse to the Python lookup.

use std::sync::OnceLock;

use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{MessageType, Position, TextDocumentPositionParams};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::capabilities::FeatureToggles;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::{SessionSnapshot, open_set};
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::python::environment::PythonConfig;
use crate::python::model::ResolveError;
use crate::yaml::ParsedContent;
use crate::yaml::document::{self, Document};

impl HydraLspBackend {
    /// Run `job` on the latency pool for the cursor in `params`, on a snapshot, with the
    /// launches that load the document. The document must be a Hydra file, or a file that a
    /// launch loads.
    pub(super) async fn composed_lookup<T: Send + 'static>(
        &self,
        params: &TextDocumentPositionParams,
        feature: fn(&FeatureToggles) -> bool,
        request: &'static str,
        failure_context: Option<&'static str>,
        job: impl FnOnce(
            &HydraDatabase,
            PythonConfig,
            &ParsedContent,
            Position,
            Option<&DocumentCompositions>,
        ) -> std::result::Result<Option<T>, ResolveError>
        + Clone
        + Send
        + 'static,
    ) -> Result<Option<T>> {
        let docs = self.documents();
        let outcome = self
            .cursor_job(
                params,
                feature,
                request,
                move |db, python_config, cursor| {
                    let Cursor { doc, position } = cursor;
                    let open = open_set(&docs, db);
                    let launches = DocumentCompositions::find(db, python_config, &open, doc);
                    if launches.is_none() && !document::is_hydra_file(db, doc) {
                        return Ok(None);
                    }
                    let parsed = document::parsed_yaml(db, doc);
                    let Ok(content) = parsed.result() else {
                        return Ok(None);
                    };
                    job(db, python_config, content, position, launches.as_ref())
                },
            )
            .await?;
        Ok(self.resolved_answer(outcome, failure_context))
    }

    fn resolved_answer<T>(
        &self,
        outcome: Option<std::result::Result<Option<T>, ResolveError>>,
        failure_context: Option<&str>,
    ) -> Option<T> {
        match outcome? {
            Ok(answer) => answer,
            Err(err) => {
                self.log_resolve_failure(&err, failure_context);
                None
            }
        }
    }

    /// Run `job` on the latency pool for the cursor in `params`, on a snapshot.
    ///
    /// An edit of the document that cancels the job gives `ContentModified`, so the client asks
    /// again.
    pub(super) async fn cursor_job<T: Send + 'static>(
        &self,
        params: &TextDocumentPositionParams,
        feature: fn(&FeatureToggles) -> bool,
        request: &'static str,
        job: impl FnOnce(&HydraDatabase, PythonConfig, Cursor) -> T + Clone + Send + 'static,
    ) -> Result<Option<T>> {
        self.cursor_job_on(&self.latency_pool, params, feature, request, job)
            .await
    }

    /// [`Self::cursor_job`] on `pool`.
    pub(super) async fn cursor_job_on<T: Send + 'static>(
        &self,
        pool: &OnceLock<rayon::ThreadPool>,
        params: &TextDocumentPositionParams,
        feature: fn(&FeatureToggles) -> bool,
        request: &'static str,
        job: impl FnOnce(&HydraDatabase, PythonConfig, Cursor) -> T + Clone + Send + 'static,
    ) -> Result<Option<T>> {
        if !feature(&self.settings.read().features) {
            return Ok(None);
        }
        let Some(doc) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(snapshot) = self.snapshot() else {
            return Ok(None);
        };
        let cursor = Cursor {
            doc,
            position: params.position,
        };
        let job = move |db: &HydraDatabase, python_config| job(db, python_config, cursor);
        let outcome = self.run_document_job(pool, snapshot, cursor.doc, job);
        self.answer(outcome.await, request)
    }

    /// The answer of `outcome` to `request`. `None` if the job panicked. An error if a write
    /// cancelled it, so the client asks again.
    pub(super) fn answer<T>(
        &self,
        outcome: PoolOutcome<T>,
        request: &'static str,
    ) -> Result<Option<T>> {
        match outcome {
            PoolOutcome::Completed(answer) => Ok(Some(answer)),
            PoolOutcome::Cancelled => Err(content_modified_error()),
            PoolOutcome::Panicked(message) => {
                tracing::error!(%message, request, "request panicked");
                let message = format!("{request} panicked: {message}");
                self.outbox.log(MessageType::WARNING, message);
                Ok(None)
            }
        }
    }

    /// Run `job` for `doc` on `pool`. A write that is not an edit of `doc`, such as the
    /// one at the end of the Python search, can cancel the job: it then runs once more.
    pub(super) async fn run_document_job<T: Send + 'static>(
        &self,
        pool: &OnceLock<rayon::ThreadPool>,
        snapshot: SessionSnapshot,
        doc: Document,
        job: impl FnOnce(&HydraDatabase, PythonConfig) -> T + Clone + Send + 'static,
    ) -> PoolOutcome<T> {
        let version = doc.version(&snapshot.db);
        self.run_job(pool, snapshot, |db| doc.version(db) == version, job)
            .await
    }

    /// Run `job` on `pool`. If a write cancels it, it runs once more if `is_current` is then
    /// true.
    pub(super) async fn run_job<T: Send + 'static>(
        &self,
        pool: &OnceLock<rayon::ThreadPool>,
        snapshot: SessionSnapshot,
        is_current: impl Fn(&HydraDatabase) -> bool,
        job: impl FnOnce(&HydraDatabase, PythonConfig) -> T + Clone + Send + 'static,
    ) -> PoolOutcome<T> {
        let run = async |SessionSnapshot { db, python_config }| {
            let job = job.clone();
            let job = spawn_on_pool(pool, db, move |db| job(db, python_config));
            // A dropped sender (the pool is not built, or has shut down) counts as
            // cancellation: the request is stale.
            PoolOutcome::from_received(job.await)
        };
        let outcome = run(snapshot).await;
        match (outcome, self.snapshot()) {
            (PoolOutcome::Cancelled, Some(snapshot)) if is_current(&snapshot.db) => {
                run(snapshot).await
            }
            (outcome, _) => outcome,
        }
    }

    /// Log a target that did not resolve for hover, signature help or go to
    /// definition, which then return no result.
    fn log_resolve_failure(&self, err: &ResolveError, context: Option<&str>) {
        match (err, context) {
            (ResolveError::InvalidFormat(_), _) => self.outbox.log(MessageType::ERROR, err),
            (_, Some(context)) => self
                .outbox
                .log(MessageType::WARNING, format!("{context}: {err}")),
            (_, None) => self.outbox.log(MessageType::WARNING, err),
        }
    }
}

/// A Hydra document and a cursor position in it.
#[derive(Clone, Copy)]
pub(super) struct Cursor {
    pub(super) doc: Document,
    pub(super) position: Position,
}
