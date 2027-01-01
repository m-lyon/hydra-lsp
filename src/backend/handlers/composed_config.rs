use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{MessageType, TextDocumentIdentifier};

use super::content_modified_error;
use crate::backend::HydraLspBackend;
use crate::backend::pools::PoolOutcome;
use crate::backend::session::open_set;
use crate::database::HydraDatabase;
use crate::ide::composed_config::{composed_config, launches_of};

/// The method of [`HydraLspBackend::composed_config`].
pub(crate) const COMPOSED_CONFIG: &str = "hydrust/composedConfig";

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ComposedConfigParams {
    text_document: TextDocumentIdentifier,
    /// One of the `launches` of an earlier answer.
    launch: Option<String>,
}

#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ComposedConfigAnswer {
    /// The launches that load the document.
    launches: Vec<String>,
    /// The launch of `text`. `None` if the user has to choose one.
    launch: Option<String>,
    text: Option<String>,
}

impl HydraLspBackend {
    /// The composed config of a launch that loads an open document, as YAML.
    pub(crate) async fn composed_config(
        &self,
        params: ComposedConfigParams,
    ) -> Result<ComposedConfigAnswer> {
        let Some(doc) = self.document(&params.text_document.uri) else {
            return Ok(ComposedConfigAnswer::default());
        };
        let Some(snapshot) = self.snapshot() else {
            return Ok(ComposedConfigAnswer::default());
        };
        let docs = self.documents();
        let job = move |db: &HydraDatabase, python| {
            let open = open_set(&docs, db);
            let launches = launches_of(db, python, &open, doc);
            let chosen = match (&params.launch, launches.as_slice()) {
                (None, [only]) => Some(only),
                (None, _) => None,
                (Some(label), launches) => launches.iter().find(|it| it.label == *label),
            };
            ComposedConfigAnswer {
                launch: chosen.map(|launch| launch.label.clone()),
                text: chosen.map(|launch| composed_config(db, python, launch)),
                launches: launches.into_iter().map(|launch| launch.label).collect(),
            }
        };
        let outcome = self.run_document_job(&self.worker_pool, snapshot, doc, job);
        match outcome.await {
            PoolOutcome::Completed(answer) => Ok(answer),
            PoolOutcome::Cancelled => Err(content_modified_error()),
            PoolOutcome::Panicked(message) => {
                tracing::error!(%message, "composed_config panicked");
                let message = format!("composed_config panicked: {message}");
                self.outbox.log(MessageType::WARNING, message);
                Ok(ComposedConfigAnswer::default())
            }
        }
    }
}
