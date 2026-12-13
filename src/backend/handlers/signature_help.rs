use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{SignatureHelp, SignatureHelpParams};

use super::lookup::definition;
use crate::backend::HydraLspBackend;
use crate::ide::signature_help::signature_help;

impl HydraLspBackend {
    pub(super) async fn signature_help_response(
        &self,
        params: SignatureHelpParams,
    ) -> Result<Option<SignatureHelp>> {
        self.cursor_lookup(
            &params.text_document_position_params,
            |f| f.signature_help,
            "signature_help",
            Some("Python analysis failed for signature help"),
            |db, python_config, content, position| {
                let Some((hydra_object, param_context)) = content
                    .parameter_at(position)
                    .filter(|(object, _)| !object.has_missing_target())
                else {
                    return Ok(None);
                };
                definition(db, python_config, &hydra_object.target.value, |def| {
                    signature_help(&def.definition_info, hydra_object, &param_context)
                })
                .map(Some)
            },
        )
        .await
    }
}
