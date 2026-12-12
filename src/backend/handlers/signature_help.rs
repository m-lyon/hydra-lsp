use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{SignatureHelp, SignatureHelpParams};

use crate::backend::HydraLspBackend;
use crate::ide::signature_help::signature_help;

impl HydraLspBackend {
    pub(super) async fn signature_help_response(
        &self,
        params: SignatureHelpParams,
    ) -> Result<Option<SignatureHelp>> {
        let Some(cursor) = self.cursor(
            &params.text_document_position_params,
            |f| f.signature_help,
            "signature_help",
        ) else {
            return Ok(None);
        };
        let Some((hydra_object, param_context)) = cursor.find(|content, position| {
            content
                .parameter_at(position)
                .filter(|(object, _)| !object.has_missing_target())
        }) else {
            return Ok(None);
        };

        let definition_info = self
            .lookup_definition_info(
                hydra_object.target.value.clone(),
                Some("Python analysis failed for signature help"),
            )
            .await;
        Ok(definition_info.map(|info| signature_help(&info, hydra_object, &param_context)))
    }
}
