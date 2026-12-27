//! The overloads that the arguments of a Hydra object match.

use std::collections::HashSet;

use crate::ide::diagnostics::parameters::validate_parameters;
use crate::python::model::{DefinitionInfo, FunctionSignature};
use crate::rules::DiagnosticRule;
use crate::yaml::HydraObject;

/// Whether `signature` accepts the arguments `hydra_obj` passes: its keys,
/// its `_args_` count and, unless it is `_partial_`, every required parameter.
fn accepts_arguments(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    implicit_param: Option<&str>,
) -> bool {
    validate_parameters(hydra_obj, signature, "", implicit_param, &HashSet::new())
        .iter()
        .all(|found| DiagnosticRule::of(found) == Some(DiagnosticRule::KwargsArgument))
}

/// The indices into `signature.overloads` of the overloads `hydra_obj`'s
/// arguments match, in source order.
pub(crate) fn matching_overloads(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    implicit_param: Option<&str>,
) -> Vec<usize> {
    signature
        .overloads
        .iter()
        .enumerate()
        .filter(|(_, overload)| accepts_arguments(hydra_obj, overload, implicit_param))
        .map(|(i, _)| i)
        .collect()
}

/// Narrow the overloads of `definition`'s call signature to those matching
/// `hydra_obj`.
pub(crate) fn narrow_overloads(definition: &mut DefinitionInfo, hydra_obj: &HydraObject) {
    let implicit_param = definition.implicit_param().map(str::to_owned);
    let Some(signature) = definition.call_signature_mut() else {
        return;
    };
    let matching = matching_overloads(hydra_obj, signature, implicit_param.as_deref());
    if matching.is_empty() {
        return;
    }
    let mut index = 0;
    signature.overloads.retain(|_| {
        let keep = matching.contains(&index);
        index += 1;
        keep
    });
}
