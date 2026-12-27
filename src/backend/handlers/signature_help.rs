use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{SignatureHelp, SignatureHelpParams};

use crate::backend::HydraLspBackend;
use crate::ide::signature_help::signature_help_at;

impl HydraLspBackend {
    pub(super) async fn signature_help_response(
        &self,
        params: SignatureHelpParams,
    ) -> Result<Option<SignatureHelp>> {
        self.composed_lookup(
            &params.text_document_position_params,
            |f| f.signature_help,
            "signature_help",
            Some("Python analysis failed for signature help"),
            signature_help_at,
        )
        .await
    }
}
