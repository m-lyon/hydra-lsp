use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{SignatureHelp, SignatureHelpParams};

use crate::backend::HydraLspBackend;
use crate::ide::signature_help::signature_help;

impl HydraLspBackend {
    pub(super) async fn signature_help_response(
        &self,
        params: SignatureHelpParams,
    ) -> Result<Option<SignatureHelp>> {
        if !self.settings.read().features.signature_help {
            return Ok(None);
        }
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let Some(parsed) = self.cached_parsed_yaml(&uri, "signature_help") else {
            return Ok(None);
        };
        let Ok(content) = parsed.result() else {
            return Ok(None);
        };
        let Some((hydra_object, param_context)) = content
            .parameter_at(position)
            .filter(|(object, _)| !object.has_missing_target())
        else {
            return Ok(None);
        };

        let lookup = self
            .spawn_definition_lookup(hydra_object.target.value.clone(), |_, def| {
                def.definition_info.clone()
            })
            .await;
        match lookup {
            Ok(definition_info) => Ok(Some(signature_help(
                &definition_info,
                hydra_object,
                &param_context,
            ))),
            Err(e) => {
                self.log_lookup_failure(&e, Some("Python analysis failed for signature help"));
                Ok(None)
            }
        }
    }
}
