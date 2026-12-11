use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{GotoDefinitionParams, GotoDefinitionResponse, MessageType, Url};

use super::lookup::LookupError;
use crate::backend::HydraLspBackend;
use crate::ide::goto_definition::{definition_location, definition_response};
use crate::python::model::SourceRange;

impl HydraLspBackend {
    pub(super) async fn goto_definition_response(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        if !self.settings.read().features.goto_definition {
            return Ok(None);
        }
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let Some(parsed) = self.cached_parsed_yaml(&uri, "goto_definition") else {
            return Ok(None);
        };
        let Ok(content) = parsed.result() else {
            return Ok(None);
        };
        let Some(target_info) = content
            .target_at_position(position)
            .filter(|object| !object.has_missing_target())
            .cloned()
        else {
            return Ok(None);
        };
        let segment_prefix = target_info
            .target_prefix_at(position.character)
            .map(str::to_owned);

        let segment_location = match segment_prefix {
            Some(prefix) => match self.segment_location(prefix).await {
                Ok(location) => location,
                Err(e) => {
                    self.log_lookup_failure(&e, None);
                    return Ok(None);
                }
            },
            None => None,
        };

        let (file_path, ranges) = if let Some(location) = segment_location {
            location
        } else {
            let narrow_against = target_info.clone();
            let extract_result = self
                .spawn_definition_lookup(target_info.target.value.clone(), move |db, def| {
                    definition_location(db, def, Some(&narrow_against))
                })
                .await;
            match extract_result {
                Ok((Some(file_path), ranges)) => (file_path, ranges),
                Ok((None, _)) => {
                    tracing::debug!("goto_definition: the definition has no file to open");
                    return Ok(None);
                }
                Err(e) => {
                    self.log_lookup_failure(&e, None);
                    return Ok(None);
                }
            }
        };

        let Ok(target_uri) = Url::from_file_path(file_path.as_std_path()) else {
            self.outbox.log(
                MessageType::ERROR,
                format!("Could not convert path to URI: {file_path}"),
            );
            return Ok(None);
        };
        Ok(Some(definition_response(&target_uri, ranges)))
    }

    /// The module, or else the definition, that `prefix` (a `_target_` cut
    /// before its last segment) names. `Ok(None)` falls back to the full
    /// target; an error means the request should give up.
    async fn segment_location(
        &self,
        prefix: String,
    ) -> std::result::Result<Option<(SystemPathBuf, Vec<SourceRange>)>, LookupError> {
        if let Some(module_file) = self.spawn_module_lookup(prefix.clone()).await? {
            tracing::debug!(path = %module_file, "goto_definition: resolved module segment");
            return Ok(Some((module_file, vec![SourceRange::default()])));
        }

        // A definition always lives in a module, so a single segment cannot be
        // one. Resolve failures are not logged: the prefix is a guess, and the
        // full-target lookup reports real problems.
        if !prefix.contains('.') {
            return Ok(None);
        }
        let location = self
            .spawn_definition_lookup(prefix, |db, def| definition_location(db, def, None))
            .await;
        match location {
            Ok((Some(file), ranges)) => {
                tracing::debug!(path = %file, "goto_definition: resolved definition segment");
                Ok(Some((file, ranges)))
            }
            Ok((None, _)) | Err(LookupError::Resolve(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }
}
