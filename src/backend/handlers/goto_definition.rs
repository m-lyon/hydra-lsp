use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{GotoDefinitionParams, GotoDefinitionResponse, MessageType, Url};

use super::lookup::{definition, module_file};
use crate::backend::HydraLspBackend;
use crate::database::HydraDatabase;
use crate::ide::goto_definition::{definition_location, definition_response};
use crate::python::environment::PythonConfig;
use crate::python::model::SourceRange;

impl HydraLspBackend {
    pub(super) async fn goto_definition_response(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let location = self
            .cursor_lookup(
                &params.text_document_position_params,
                |f| f.goto_definition,
                "goto_definition",
                None,
                |db, python_config, content, position| {
                    let Some(object) = content
                        .target_at_position(position)
                        .filter(|object| !object.has_missing_target())
                    else {
                        return Ok(None);
                    };
                    if let Some(prefix) = object.target_prefix_at(position.character)
                        && let Some(location) = segment_location(db, python_config, prefix)
                    {
                        return Ok(Some(location));
                    }
                    let (file_path, ranges) =
                        definition(db, python_config, &object.target.value, |def| {
                            definition_location(db, def, Some(object))
                        })?;
                    if file_path.is_none() {
                        tracing::debug!("goto_definition: the definition has no file to open");
                    }
                    Ok(file_path.map(|path| (path, ranges)))
                },
            )
            .await?;
        let Some((file_path, ranges)) = location else {
            return Ok(None);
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
}

/// The module, or else the definition, that `prefix` (a `_target_` cut before
/// its last segment) names. `None` falls back to the full target.
fn segment_location(
    db: &HydraDatabase,
    python_config: PythonConfig,
    prefix: &str,
) -> Option<(SystemPathBuf, Vec<SourceRange>)> {
    if let Some(module_file) = module_file(db, python_config, prefix) {
        tracing::debug!(path = %module_file, "goto_definition: resolved module segment");
        return Some((module_file, vec![SourceRange::default()]));
    }

    // A definition always lives in a module, so a single segment cannot be
    // one. Resolve failures are not logged: the prefix is a guess, and the
    // full-target lookup reports real problems.
    if !prefix.contains('.') {
        return None;
    }
    let (file, ranges) = definition(db, python_config, prefix, |def| {
        definition_location(db, def, None)
    })
    .ok()?;
    let file = file?;
    tracing::debug!(path = %file, "goto_definition: resolved definition segment");
    Some((file, ranges))
}
