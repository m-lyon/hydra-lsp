use ruff_db::system::SystemPathBuf;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    GotoDefinitionParams, GotoDefinitionResponse, Location, MessageType, Range, Url,
};

use super::lookup::{definition, module_file};
use crate::backend::HydraLspBackend;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::default_files_without_launch;
use crate::ide::goto_definition::{definition_location, definition_response};
use crate::ide::interpolations::definition_places;
use crate::python::environment::PythonConfig;
use crate::python::model::SourceRange;

impl HydraLspBackend {
    pub(super) async fn goto_definition_response(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let Some(doc) = self.document(uri) else {
            return Ok(None);
        };
        let places = self
            .composed_lookup(
                &params.text_document_position_params,
                |f| f.goto_definition,
                "goto_definition",
                None,
                move |db, python_config, content, position, launches| {
                    let mut places = match (&content.defaults, launches) {
                        (Some(defaults), Some(launches)) => {
                            launches.default_locations(db, python_config, defaults, position)
                        }
                        (Some(defaults), None) => {
                            default_files_without_launch(db, python_config, doc, defaults, position)
                        }
                        (None, _) => Vec::new(),
                    };
                    if places.is_empty() {
                        places = definition_places(db, doc, content, position, launches);
                    }
                    if !places.is_empty() {
                        let places = places.into_iter();
                        let places = places.map(|(path, range)| (path, vec![range]));
                        return Ok(Some(places.collect()));
                    }
                    let Some(object) = content
                        .target_at_position(position)
                        .filter(|object| !object.has_missing_target())
                    else {
                        return Ok(None);
                    };
                    if let Some(prefix) = object.target_prefix_at(position.character)
                        && let Some(location) = segment_location(db, python_config, prefix)
                    {
                        return Ok(Some(vec![in_file(location)]));
                    }
                    let (file_path, ranges) =
                        definition(db, python_config, &object.target.value, |def| {
                            definition_location(db, def, Some(object))
                        })?;
                    if file_path.is_none() {
                        tracing::debug!("goto_definition: the definition has no file to open");
                    }
                    Ok(file_path.map(|path| vec![in_file((path, ranges))]))
                },
            )
            .await?;
        let Some(places) = places else {
            return Ok(None);
        };

        let mut locations = Vec::new();
        for (file_path, ranges) in places {
            let Ok(uri) = Url::from_file_path(file_path.as_std_path()) else {
                self.outbox.log(
                    MessageType::ERROR,
                    format!("Could not convert path to URI: {file_path}"),
                );
                return Ok(None);
            };
            locations.extend(ranges.into_iter().map(|range| Location {
                uri: uri.clone(),
                range,
            }));
        }
        Ok(Some(definition_response(locations)))
    }
}

fn in_file((path, ranges): (SystemPathBuf, Vec<SourceRange>)) -> (SystemPathBuf, Vec<Range>) {
    (path, ranges.into_iter().map(Range::from).collect())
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
