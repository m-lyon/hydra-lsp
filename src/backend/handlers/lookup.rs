//! What a request is about: the Hydra object under the cursor, and the Python
//! lookups for it, run on the latency pool against a session snapshot.

use std::time::Instant;

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{MessageType, Position, TextDocumentPositionParams};

use crate::backend::HydraLspBackend;
use crate::backend::capabilities::FeatureToggles;
use crate::backend::pools::{PoolOutcome, spawn_on_pool};
use crate::backend::session::SessionSnapshot;
use crate::database::HydraDatabase;
use crate::ide::goto_definition::path_to_open;
use crate::python::definition::{TargetString, resolved_definition};
use crate::python::environment::PythonConfig;
use crate::python::model::{DefinitionInfo, ResolveError, ResolvedDefinition};
use crate::python::modules::module_file_for_config;
use crate::yaml::ParsedContent;
use crate::yaml::document::ParsedYaml;

impl HydraLspBackend {
    /// The Hydra document at the cursor, for a request gated on `feature`.
    /// `None` when `feature` is off or the document is not a Hydra file.
    /// `context` names the request in the session log.
    pub(super) fn cursor(
        &self,
        params: &TextDocumentPositionParams,
        feature: fn(&FeatureToggles) -> bool,
        context: &'static str,
    ) -> Option<Cursor> {
        if !feature(&self.settings.read().features) {
            return None;
        }
        let parsed = self.cached_parsed_yaml(&params.text_document.uri, context)?;
        Some(Cursor {
            parsed,
            position: params.position,
        })
    }

    /// The `DefinitionInfo` for `target_value`, for hover and signature help.
    /// `None` after a failed lookup, which `log_lookup_failure` reports.
    pub(super) async fn lookup_definition_info(
        &self,
        target_value: String,
        context: Option<&str>,
    ) -> Option<DefinitionInfo> {
        self.spawn_definition_lookup(target_value, |_, def| def.definition_info.clone())
            .await
            .inspect_err(|err| self.log_lookup_failure(err, context))
            .ok()
    }

    /// Resolve `target_value` on the latency pool, and return what `project`
    /// takes from the definition while the snapshot is still available. The
    /// lookup holds no locks, so it does not block the async runtime.
    pub(super) async fn spawn_definition_lookup<T: Send + 'static>(
        &self,
        target_value: String,
        project: impl FnOnce(&HydraDatabase, &ResolvedDefinition) -> T + Send + 'static,
    ) -> std::result::Result<T, LookupError> {
        self.spawn_lookup("definition", move |db, python_config| {
            let start = Instant::now();
            let target = TargetString::new(db, target_value);
            let cached = resolved_definition(db, python_config, target);
            let result = cached
                .get()
                .map(|definition| project(db, definition))
                .map_err(|err| LookupError::Resolve(err.clone()));
            tracing::debug!(
                elapsed_us = start.elapsed().as_micros() as u64,
                target = target.value(db),
                ok = result.is_ok(),
                "definition lookup"
            );
            result
        })
        .await
    }

    /// The file to open for the module named `module`, resolved on the latency
    /// pool. `Ok(None)` means no such module.
    pub(super) async fn spawn_module_lookup(
        &self,
        module: String,
    ) -> std::result::Result<Option<SystemPathBuf>, LookupError> {
        self.spawn_lookup("module", move |db, python_config| {
            let start = Instant::now();
            let file = module_file_for_config(db, python_config, &module);
            tracing::debug!(
                elapsed_us = start.elapsed().as_micros() as u64,
                module,
                found = file.is_some(),
                "module lookup"
            );
            Ok(file.and_then(|file| path_to_open(db, file)))
        })
        .await
    }

    /// Run `lookup` on the latency pool against a session snapshot. `kind`
    /// names the lookup in the panic log.
    async fn spawn_lookup<T: Send + 'static>(
        &self,
        kind: &'static str,
        lookup: impl FnOnce(&HydraDatabase, PythonConfig) -> std::result::Result<T, LookupError>
        + Send
        + 'static,
    ) -> std::result::Result<T, LookupError> {
        let Some(SessionSnapshot { db, python_config }) = self.snapshot() else {
            return Err(LookupError::NotInitialized);
        };

        let received =
            spawn_on_pool(&self.latency_pool, db, move |db| lookup(db, python_config)).await;
        // A dropped sender (e.g. pool shutdown) counts as cancellation: the
        // request is stale.
        match PoolOutcome::from_received(received) {
            PoolOutcome::Completed(result) => result,
            PoolOutcome::Cancelled => Err(LookupError::Superseded),
            PoolOutcome::Panicked(msg) => {
                tracing::error!(%msg, kind, "lookup panicked");
                Err(LookupError::Panicked(msg))
            }
        }
    }

    /// Log a failed `spawn_definition_lookup` for hover, signature help or
    /// go-to-definition, which then return no result.
    pub(super) fn log_lookup_failure(&self, err: &LookupError, context: Option<&str>) {
        match (err, context) {
            (LookupError::Resolve(ResolveError::InvalidFormat(_)), _) => {
                self.outbox.log(MessageType::ERROR, err)
            }
            (_, Some(context)) => self
                .outbox
                .log(MessageType::WARNING, format!("{context}: {err}")),
            (_, None) => self.outbox.log(MessageType::WARNING, err),
        }
    }
}

/// A Hydra document and a cursor position in it.
pub(super) struct Cursor {
    parsed: ParsedYaml,
    position: Position,
}

impl Cursor {
    /// What `find` takes from the document at the cursor. `None` when the
    /// document did not parse or `find` finds nothing.
    pub(super) fn find<'a, T>(
        &'a self,
        find: impl FnOnce(&'a ParsedContent, Position) -> Option<T>,
    ) -> Option<T> {
        find(self.parsed.result().ok()?, self.position)
    }
}

/// Why `spawn_definition_lookup` returned no definition.
#[derive(Debug)]
pub(super) enum LookupError {
    /// The target itself did not resolve.
    Resolve(ResolveError),
    /// `initialize` has not built the session yet.
    NotInitialized,
    /// A newer edit cancelled the lookup.
    Superseded,
    Panicked(String),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resolve(err) => err.fmt(f),
            Self::NotInitialized => f.write_str("session not initialized"),
            Self::Superseded => f.write_str("lookup superseded by a newer edit"),
            Self::Panicked(msg) => write!(f, "lookup panicked: {msg}"),
        }
    }
}
