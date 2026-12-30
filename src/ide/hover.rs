//! Hover for a `_target_`, an argument or an interpolation.

use tower_lsp::lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind, Position, Range, Url};

use crate::database::HydraDatabase;
use crate::ide::composed_calls::{DocumentCompositions, TargetPlace, by_result};
use crate::ide::interpolations::interpolation_values;
use crate::ide::launches::shown_path;
use crate::ide::overloads::{matching_overloads, narrow_overloads};
use crate::ide::signature_help::{keyword_parameter, positional_parameter};
use crate::ide::target_definition::{call_definitions, definition};
use crate::python::docstring::parameter_docs;
use crate::python::environment::PythonConfig;
use crate::python::format::{format_class, format_function, format_method, format_parameter};
use crate::python::model::{DefinitionInfo, FunctionSignature, ParameterKind, ResolveError};
use crate::yaml::document::Document;
use crate::yaml::{ArgumentAtCursor, EntryArgument, HydraObject, ParsedContent};

/// The hover at `position` of `doc`: for an interpolation, else for a `_target_`, else for an
/// argument.
pub(crate) fn hover_at(
    db: &HydraDatabase,
    python_config: PythonConfig,
    doc: Document,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Result<Option<Hover>, ResolveError> {
    if let Some((values, range)) =
        interpolation_values(db, python_config, doc, content, position, launches)
    {
        return Ok(Some(launches_hover(values, range)));
    }
    let Some(hydra_object) = content.target_at_position(position) else {
        return argument_hover(db, python_config, content, position, launches);
    };
    if hydra_object.has_missing_target() {
        return Ok(None);
    }
    tracing::debug!(target = hydra_object.target.value, "hover: found target");
    let entry = content.mapping_entries_at(position).into_iter().next();
    let mut calls = launches
        .zip(entry)
        .map(|(launches, entry)| launches.calls(db, entry.mapping))
        .unwrap_or_default();
    // The hover describes the text under the cursor, also if a launch replaces it.
    calls.retain(|call| call.target_place == TargetPlace::Here);
    if !calls.is_empty() {
        let texts = call_definitions(db, python_config, &calls, |def, call| {
            signature_text(def.definition_info.clone(), &call.object)
        })?;
        return Ok(Some(launches_hover(texts, hydra_object.target_range())));
    }
    definition(db, python_config, &hydra_object.target.value, |def| {
        target_hover(def.definition_info.clone(), hydra_object)
    })
    .map(Some)
}

/// The hover for `hydra_object`, whose `_target_` resolved to
/// `definition_info`. An overloaded target shows only the overloads that the
/// object's arguments match.
fn target_hover(definition_info: DefinitionInfo, hydra_object: &HydraObject) -> Hover {
    markdown_hover(
        signature_text(definition_info, hydra_object),
        hydra_object.target_range(),
    )
}

/// The hover for the argument at `position`: for the calls of the launches, else for the call
/// that the document describes on its own.
fn argument_hover(
    db: &HydraDatabase,
    python_config: PythonConfig,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Result<Option<Hover>, ResolveError> {
    for ArgumentAtCursor {
        entry,
        range,
        target_key,
    } in content.arguments_at(position)
    {
        let argument = &entry.argument;
        if *argument == EntryArgument::HydraKeyword {
            return Ok(None);
        }
        let calls = launches.map(|launches| launches.calls(db, entry.mapping));
        let calls = calls.unwrap_or_default();
        if !calls.is_empty() {
            let texts = call_definitions(db, python_config, &calls, |def, call| {
                let info = &def.definition_info;
                let text = argument_text(info, &call.object, argument)?;
                Some(match target_link(db, python_config, &call.target_place) {
                    Some(link) => format!("{text}\n\n`_target_` from {link}"),
                    None => text,
                })
            })?;
            if texts.iter().all(|(_, text)| text.is_none()) {
                return Ok(None);
            }
            let texts = texts.into_iter().map(|(launch, text)| {
                let text =
                    text.unwrap_or_else(|| "The `_target_` does not take this argument".into());
                (launch, text)
            });
            return Ok(Some(launches_hover(texts.collect(), range)));
        }
        if let Some(object) = target_key.and_then(|key| content.object_with_target_at(key)) {
            if object.has_missing_target() || object.has_interpolated_target() {
                return Ok(None);
            }
            let text = definition(db, python_config, &object.target.value, |def| {
                argument_text(&def.definition_info, object, argument)
            })?;
            return Ok(text.map(|text| markdown_hover(text, range)));
        }
    }
    Ok(None)
}

/// The parameter that takes `argument` in the call of `hydra_object`, with its description.
/// `None` if no parameter takes it.
fn argument_text(
    definition_info: &DefinitionInfo,
    hydra_object: &HydraObject,
    argument: &EntryArgument,
) -> Option<String> {
    let signature = definition_info.call_signature()?;
    let implicit_param = definition_info.implicit_param();
    let matching = matching_overloads(hydra_object, signature, implicit_param);
    let overloads = &signature.overloads;
    let (called, param) = matching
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
        })?;
    let key = match argument {
        EntryArgument::Keyword(key) if param.kind == ParameterKind::VarKeyword => Some(key),
        _ => None,
    };
    let key = key.map(String::as_str);
    let name = key.unwrap_or(&param.name);
    let doc = docstrings(definition_info, signature, called)
        .find_map(|docstring| parameter_docs(docstring).remove(name));
    Some(format_parameter(param, key, doc.as_ref()))
}

/// The docstrings that can describe the parameters of `called`, `signature` or one of its
/// overloads, the best one first.
pub(super) fn docstrings<'a>(
    definition_info: &'a DefinitionInfo,
    signature: &'a FunctionSignature,
    called: &'a FunctionSignature,
) -> impl Iterator<Item = &'a str> {
    let class = match definition_info {
        DefinitionInfo::Class(class_info) => class_info.docstring.as_deref(),
        DefinitionInfo::Function(_) | DefinitionInfo::Method(_) => None,
    };
    let overloads = signature.overloads.iter();
    [called, signature]
        .into_iter()
        .chain(overloads)
        .filter_map(|signature| signature.docstring.as_deref())
        .chain(class)
}

/// Where the `_target_` of a call is, unless it is beside its arguments.
fn target_link(
    db: &HydraDatabase,
    python_config: PythonConfig,
    place: &TargetPlace,
) -> Option<String> {
    match place {
        TargetPlace::Here | TargetPlace::Unknown => None,
        TargetPlace::Override(text) => Some(format!("the override `{text}`")),
        TargetPlace::Elsewhere(path, line) => {
            let shown = format!("{}:{}", shown_path(db, python_config, path), line + 1);
            Some(match Url::from_file_path(path.as_std_path()) {
                Ok(url) => format!("[{shown}]({url}#L{})", line + 1),
                Err(()) => shown,
            })
        }
    }
}

/// The hover at `range` for the text that each launch gives, with the launches named if they
/// disagree.
fn launches_hover(texts: Vec<(String, String)>, range: Range) -> Hover {
    let sections: Vec<String> = by_result(texts)
        .into_iter()
        .map(|(launches, text)| match launches {
            Some(launches) => format!("Runtime context: {launches}\n\n{text}"),
            None => text,
        })
        .collect();
    markdown_hover(sections.join("\n\n---\n\n"), range)
}

/// The signature of `hydra_object`, with the overloads that its arguments match.
fn signature_text(mut definition_info: DefinitionInfo, hydra_object: &HydraObject) -> String {
    narrow_overloads(&mut definition_info, hydra_object);
    let is_uncertain = definition_info.is_uncertain();
    let text = match definition_info {
        DefinitionInfo::Function(sig) => format_function(&sig),
        DefinitionInfo::Class(class_info) => format_class(&class_info),
        DefinitionInfo::Method(method_info) => format_method(&method_info),
    };
    match is_uncertain {
        true => format!("{text}\n\nPython can also use another definition."),
        false => text,
    }
}

fn markdown_hover(value: String, range: Range) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: Some(range),
    }
}
