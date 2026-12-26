//! Requests about the cursor position: hover, signature help, go to definition
//! and completion. Each runs as one job on the latency pool, against one
//! session snapshot, from the YAML parse to the Python lookup.

use std::sync::OnceLock;
use std::time::Instant;

use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{MessageType, Position, TextDocumentPositionParams};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::capabilities::FeatureToggles;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::{SessionSnapshot, open_set};
use crate::database::HydraDatabase;
use crate::ide::composed_calls::{ComposedCall, DocumentCompositions};
use crate::ide::goto_definition::path_to_open;
use crate::python::definition::{TargetString, resolved_definition};
use crate::python::environment::PythonConfig;
use crate::python::model::{ResolveError, ResolvedDefinition};
use crate::python::modules::module_file_for_config;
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
        if !feature(&self.settings.read().features) {
            return Ok(None);
        }
        let Some(doc) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(snapshot) = self.snapshot() else {
            return Ok(None);
        };
        let docs = self.documents();
        let position = params.position;
        let cursor = Cursor { doc, position };
        let outcome = self
            .run_cursor_job(snapshot, cursor, request, move |db, python_config, _| {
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
            })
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
        if !feature(&self.settings.read().features) {
            return Ok(None);
        }
        let Some(doc) = self.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(snapshot) = self.hydra_snapshot(doc, request) else {
            return Ok(None);
        };
        let cursor = Cursor {
            doc,
            position: params.position,
        };
        self.run_cursor_job(snapshot, cursor, request, job).await
    }

    async fn run_cursor_job<T: Send + 'static>(
        &self,
        snapshot: SessionSnapshot,
        cursor: Cursor,
        request: &'static str,
        job: impl FnOnce(&HydraDatabase, PythonConfig, Cursor) -> T + Clone + Send + 'static,
    ) -> Result<Option<T>> {
        let job = move |db: &HydraDatabase, python_config| job(db, python_config, cursor);
        match self
            .run_document_job(&self.latency_pool, snapshot, cursor.doc, job)
            .await
        {
            PoolOutcome::Completed(answer) => Ok(Some(answer)),
            PoolOutcome::Cancelled => Err(content_modified_error()),
            PoolOutcome::Panicked(msg) => {
                tracing::error!(%msg, request, "cursor request panicked");
                self.outbox
                    .log(MessageType::WARNING, format!("{request} panicked: {msg}"));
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
        let run = async |SessionSnapshot { db, python_config }| {
            let job = job.clone();
            let job = spawn_on_pool(pool, db, move |db| job(db, python_config));
            // A dropped sender (the pool is not built, or has shut down) counts as
            // cancellation: the request is stale.
            PoolOutcome::from_received(job.await)
        };
        let version = doc.version(&snapshot.db);
        let outcome = run(snapshot).await;
        match (outcome, self.snapshot()) {
            (PoolOutcome::Cancelled, Some(snapshot)) if doc.version(&snapshot.db) == version => {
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

/// Resolve `target_value`, and return what `project` takes from the
/// definition.
pub(super) fn definition<T>(
    db: &HydraDatabase,
    python_config: PythonConfig,
    target_value: &str,
    project: impl FnOnce(&ResolvedDefinition) -> T,
) -> std::result::Result<T, ResolveError> {
    let start = Instant::now();
    let target = TargetString::new(db, target_value.to_owned());
    let cached = resolved_definition(db, python_config, target);
    let result = cached.get().map(project).map_err(Clone::clone);
    tracing::debug!(
        elapsed_us = start.elapsed().as_micros() as u64,
        target = target_value,
        ok = result.is_ok(),
        "definition lookup"
    );
    result
}

/// What `project` takes from the definition of each call, with the launch that gives it. A
/// target that does not resolve is an error only if no other target resolves.
pub(super) fn call_definitions<T>(
    db: &HydraDatabase,
    python_config: PythonConfig,
    calls: &[ComposedCall],
    project: impl Fn(&ResolvedDefinition, &ComposedCall) -> T,
) -> std::result::Result<Vec<(String, T)>, ResolveError> {
    let mut found = Vec::new();
    let mut failure = None;
    for call in calls {
        let target = &call.object.target.value;
        match definition(db, python_config, target, |def| project(def, call)) {
            Ok(result) => found.push((call.label.clone(), result)),
            Err(err) => failure = failure.or(Some(err)),
        }
    }
    match failure {
        Some(err) if found.is_empty() => Err(err),
        _ => Ok(found),
    }
}

/// The file to open for the module named `module`, or `None` when there is no
/// such module.
pub(super) fn module_file(
    db: &HydraDatabase,
    python_config: PythonConfig,
    module: &str,
) -> Option<SystemPathBuf> {
    let start = Instant::now();
    let file = module_file_for_config(db, python_config, module);
    tracing::debug!(
        elapsed_us = start.elapsed().as_micros() as u64,
        module,
        found = file.is_some(),
        "module lookup"
    );
    file.and_then(|file| path_to_open(db, file))
}
