//! The overloads that the arguments of a Hydra object match.

use crate::ide::diagnostics::parameters::accepts_arguments;
use crate::python::model::{DefinitionInfo, FunctionSignature};
use crate::yaml::HydraObject;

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
