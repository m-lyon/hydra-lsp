//! The Python parameter that takes an argument of a config.

use tower_lsp::lsp_types::Position;

use crate::database::HydraDatabase;
use crate::ide::composed_calls::{DocumentCompositions, TargetPlace};
use crate::ide::overloads::matching_overloads;
use crate::ide::signature_help::{keyword_parameter, positional_parameter};
use crate::ide::target_definition::{call_definitions, definition};
use crate::python::environment::PythonConfig;
use crate::python::model::{
    DefinitionInfo, FunctionSignature, ParameterInfo, ResolveError, ResolvedDefinition,
};
use crate::yaml::{ArgumentAtCursor, EntryArgument, HydraObject, ParsedContent};

/// The parameter that takes an argument, in the signature that the call matches.
pub(super) struct FoundParameter<'a> {
    pub(super) definition: &'a ResolvedDefinition,
    /// The signature, or one of its overloads.
    pub(super) called: &'a FunctionSignature,
    pub(super) parameter: &'a ParameterInfo,
    pub(super) target_place: &'a TargetPlace,
}

/// What each launch gives, if anything, with the label of the launch.
pub(super) type ByLaunch<T> = Vec<(String, Option<T>)>;

/// What `project` takes from the parameter of `argument`, for each call of the launches, else for
/// the call that the document describes on its own. The label names the launch. An item is `None`
/// if no parameter takes the argument, and a call whose definition is not known has no item.
///
/// `None` if the mapping of `argument` describes no call.
pub(super) fn argument_parameters<T>(
    db: &HydraDatabase,
    python: PythonConfig,
    content: &ParsedContent,
    argument: &ArgumentAtCursor,
    launches: Option<&DocumentCompositions>,
    project: impl Fn(FoundParameter<'_>) -> T,
) -> Result<Option<ByLaunch<T>>, ResolveError> {
    let ArgumentAtCursor {
        entry, target_key, ..
    } = argument;
    let find = |definition: &ResolvedDefinition, object: &HydraObject, place: &TargetPlace| {
        let (called, parameter) = parameter(&definition.definition_info, object, &entry.argument)?;
        Some(project(FoundParameter {
            definition,
            called,
            parameter,
            target_place: place,
        }))
    };
    let calls = launches.map(|launches| launches.calls(db, entry.mapping));
    let calls = calls.unwrap_or_default();
    if !calls.is_empty() {
        let found = call_definitions(db, python, &calls, |definition, call| {
            find(definition, &call.object, &call.target_place)
        })?;
        return Ok(Some(found));
    }
    let Some(object) = target_key.and_then(|key: Position| content.object_with_target_at(key))
    else {
        return Ok(None);
    };
    if object.has_missing_target() || object.has_interpolated_target() {
        return Ok(Some(Vec::new()));
    }
    let found = definition(db, python, &object.target.value, |definition| {
        find(definition, object, &TargetPlace::Here)
    })?;
    Ok(Some(
        found
            .map(|found| (String::new(), found))
            .into_iter()
            .collect(),
    ))
}

/// The parameter that takes `argument` in the call of `object`, with its signature. `None` if no
/// parameter takes it.
fn parameter<'a>(
    info: &'a DefinitionInfo,
    object: &HydraObject,
    argument: &EntryArgument,
) -> Option<(&'a FunctionSignature, &'a ParameterInfo)> {
    let signature = info.call_signature()?;
    let implicit_param = info.implicit_param();
    let matching = matching_overloads(object, signature, implicit_param);
    let overloads = &signature.overloads;
    matching
        .into_iter()
        .map(|index| &overloads[index])
        .chain(overloads)
        .chain([signature])
        .find_map(|called| {
            let skipped = usize::from(implicit_param.is_some());
            let params: Vec<_> = called.parameters.iter().skip(skipped).collect();
            let index = match argument {
                EntryArgument::Keyword(key) => keyword_parameter(&params, key),
                EntryArgument::Positional(index) => positional_parameter(&params, *index),
                EntryArgument::HydraKeyword => None,
            };
            Some((called, params[index?]))
        })
}
