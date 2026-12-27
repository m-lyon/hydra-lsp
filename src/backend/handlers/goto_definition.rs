use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    GotoDefinitionParams, GotoDefinitionResponse, Location, MessageType, Url,
};

use crate::backend::HydraLspBackend;
use crate::ide::goto_definition::{definition_response, places_at};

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
                    places_at(db, python_config, doc, content, position, launches)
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
