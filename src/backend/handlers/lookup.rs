//! Requests about the cursor position: hover, signature help, go to definition
//! and completion. Each runs as one job on the latency pool, against one
//! session snapshot, from the YAML parse to the Python lookup.

use std::time::Instant;

use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{MessageType, Position, TextDocumentPositionParams};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::capabilities::FeatureToggles;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::SessionSnapshot;
use crate::database::HydraDatabase;
use crate::ide::goto_definition::path_to_open;
use crate::python::definition::{TargetString, resolved_definition};
use crate::python::environment::PythonConfig;
use crate::python::model::{ResolveError, ResolvedDefinition};
use crate::python::modules::module_file_for_config;
use crate::yaml::ParsedContent;
use crate::yaml::document::{self, DocumentInput};

impl HydraLspBackend {
    /// Run `job` on the latency pool for the cursor in `params`, on a snapshot
    /// taken now. `job` gets the parsed document; a document that did not parse
    /// gives `None`. A resolve error that `job` returns is logged, after
    /// `failure_context` if given, and gives `None`.
    pub(super) async fn cursor_lookup<T: Send + 'static>(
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
        ) -> std::result::Result<Option<T>, ResolveError>
        + Send
        + 'static,
    ) -> Result<Option<T>> {
        let outcome = self
            .cursor_job(
                params,
                feature,
                request,
                move |db, python_config, cursor| {
                    let parsed = document::parsed_yaml(db, cursor.input);
                    let Ok(content) = parsed.result() else {
                        return Ok(None);
                    };
                    job(db, python_config, content, cursor.position)
                },
            )
            .await?;
        match outcome {
            Some(Err(err)) => {
                self.log_resolve_failure(&err, failure_context);
                Ok(None)
            }
            Some(Ok(answer)) => Ok(answer),
            None => Ok(None),
        }
    }

    /// Run `job` on the latency pool for the cursor in `params`, on a snapshot
    /// taken now. `Ok(None)` when `feature` is off, the document is not a Hydra
    /// file, or the job panicked. An edit that cancels the job gives
    /// `ContentModified`, so the client asks again.
    pub(super) async fn cursor_job<T: Send + 'static>(
        &self,
        params: &TextDocumentPositionParams,
        feature: fn(&FeatureToggles) -> bool,
        request: &'static str,
        job: impl FnOnce(&HydraDatabase, PythonConfig, Cursor) -> T + Send + 'static,
    ) -> Result<Option<T>> {
        if !feature(&self.settings.read().features) {
            return Ok(None);
        }
        let Some(input) = self.document_input(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(SessionSnapshot { db, python_config }) = self.hydra_snapshot(input, request)
        else {
            return Ok(None);
        };
        let cursor = Cursor {
            input,
            position: params.position,
        };

        let received = spawn_on_pool(&self.latency_pool, db, move |db| {
            job(db, python_config, cursor)
        })
        .await;
        // A dropped sender (the pool is not built, or has shut down) counts as
        // cancellation: the request is stale.
        match PoolOutcome::from_received(received) {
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
    pub(super) input: DocumentInput,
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
