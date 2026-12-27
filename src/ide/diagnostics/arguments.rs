//! The argument rules on one node: types, keys and positional arguments.

use std::collections::HashSet;

use tower_lsp::lsp_types::Diagnostic;

use super::argument_types::argument_type_diagnostics;
use super::parameters::validate_parameters;
use crate::ide::overloads::matching_overloads;
use crate::python::call_check::DocumentCallChecks;
use crate::python::model::DefinitionInfo;
use crate::rules::DiagnosticRule;
use crate::yaml::HydraObject;

/// The argument type, key and positional diagnostics of the node at `index` of `objects`.
pub(crate) fn argument_diagnostics(
    objects: &[HydraObject],
    index: usize,
    definition_info: Option<&DefinitionInfo>,
    call_checks: Option<&DocumentCallChecks>,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let target = &objects[index];
    let mut diagnostics = Vec::new();
    if let Some(check) = call_checks.and_then(|checks| checks.get(index)) {
        let keys_match_an_overload = definition_info.is_some_and(|info| {
            info.call_signature().is_some_and(|signature| {
                !matching_overloads(target, signature, info.implicit_param()).is_empty()
            })
        });
        diagnostics.extend(argument_type_diagnostics(
            target,
            objects,
            check,
            keys_match_an_overload,
            suppressions,
        ));
    }
    if let Some(info) = definition_info
        && let Some((signature, display_name)) = info.checked_call()
    {
        diagnostics.extend(validate_parameters(
            target,
            signature,
            &display_name,
            info.implicit_param(),
            suppressions,
        ));
    }
    diagnostics
}
