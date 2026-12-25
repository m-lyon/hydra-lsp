use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{Position, SignatureHelp, SignatureHelpParams};

use super::lookup::{call_definitions, definition};
use crate::backend::HydraLspBackend;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::signature_help::{launches_signature_help, signature_help};
use crate::python::environment::PythonConfig;
use crate::python::model::ResolveError;
use crate::yaml::{EntryArgument, ParsedContent, ResolvedParameterContext};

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

fn signature_help_at(
    db: &HydraDatabase,
    python_config: PythonConfig,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> std::result::Result<Option<SignatureHelp>, ResolveError> {
    if let Some(launches) = launches {
        for entry in content.mapping_entries_at(position) {
            if entry.argument == EntryArgument::HydraKeyword {
                return Ok(None);
            }
            let calls = launches.calls(db, entry.mapping);
            if calls.is_empty() {
                continue;
            }
            let helps = call_definitions(db, python_config, &calls, |def, call| {
                let param_context = match &entry.argument {
                    EntryArgument::Positional(index) => {
                        ResolvedParameterContext::positional(*index, &call.object.parameters)
                    }
                    EntryArgument::Keyword(key) => ResolvedParameterContext::Keyword(key.clone()),
                    EntryArgument::HydraKeyword => unreachable!("returned above"),
                };
                signature_help(&def.definition_info, &call.object, &param_context)
            })?;
            return Ok(launches_signature_help(helps));
        }
    }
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
}
