//! Hover in a config.

use tower_lsp::lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind, Position, Range};

use crate::database::HydraDatabase;
use crate::ide::argument_parameter::{FoundParameter, argument_parameters};
use crate::ide::composed_calls::{
    DocumentCompositions, TargetPlace, by_result, default_files_without_launch,
};
use crate::ide::hydra_names::description_at;
use crate::ide::interpolations::interpolation_values;
use crate::ide::launches::place_link;
use crate::ide::overloads::narrow_overloads;
use crate::ide::replaced::Replacement;
use crate::ide::target_definition::{call_definitions, definition};
use crate::python::docstring::parameter_docs;
use crate::python::environment::PythonConfig;
use crate::python::format::{format_class, format_function, format_method, format_parameter};
use crate::python::model::{DefinitionInfo, FunctionSignature, ParameterKind, ResolveError};
use crate::yaml::document::Document;
use crate::yaml::{EntryArgument, HydraObject, ParsedContent};

/// The hover at `position` of `doc`: for an interpolation, else for a name of Hydra, else for an
/// entry of the defaults list, else for a `_target_`, else for another key.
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
    if let Some((text, range)) = description_at(doc.text(db), content, position) {
        return Ok(Some(markdown_hover(text.to_string(), range)));
    }
    if let Some(hover) = default_hover(db, python_config, doc, content, position, launches) {
        return Ok(Some(hover));
    }
    let Some(hydra_object) = content.target_at_position(position) else {
        return key_hover(db, python_config, content, position, launches);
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
        if texts.is_empty() {
            return Ok(None);
        }
        return Ok(Some(launches_hover(texts, hydra_object.target_range())));
    }
    definition(db, python_config, &hydra_object.target.value, |def| {
        target_hover(def.definition_info.clone(), hydra_object)
    })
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

/// The files that the entry of the defaults list at `position` selects.
fn default_hover(
    db: &HydraDatabase,
    python_config: PythonConfig,
    doc: Document,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Option<Hover> {
    let defaults = content.defaults.as_ref()?;
    let range = defaults.entry_at(position)?.selection_at(position)?;
    let places = match launches {
        Some(launches) => launches.default_locations(db, python_config, defaults, position),
        None => {
            let places = default_files_without_launch(db, python_config, doc, defaults, position);
            vec![(String::new(), places)]
        }
    };
    let found = places.into_iter().filter(|(_, places)| !places.is_empty());
    let texts = found.map(|(launch, places)| {
        let links = places.iter().map(|(path, range)| {
            // The place of a file is its start.
            let line = (*range != Range::default()).then_some(range.start.line);
            place_link(db, python_config, path, line)
        });
        (launch, links.collect::<Vec<_>>().join("\n\n"))
    });
    let texts: Vec<_> = texts.collect();
    (!texts.is_empty()).then(|| launches_hover(texts, range))
}

/// The hover for the key at `position`: the parameter that takes it, and the value that it
/// replaces.
fn key_hover(
    db: &HydraDatabase,
    python_config: PythonConfig,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Result<Option<Hover>, ResolveError> {
    for argument in content.arguments_at(position) {
        let replacement = match &argument.entry.argument {
            EntryArgument::HydraKeyword => return Ok(None),
            EntryArgument::Keyword(key) => launches.and_then(|launches| {
                let mapping = argument.entry.mapping;
                Replacement::of(db, python_config, launches, content, mapping, key)
            }),
            EntryArgument::Positional(_) => None,
        };
        let found = argument_parameters(db, python_config, content, &argument, launches, |found| {
            let text = parameter_text(&found, &argument.entry.argument);
            match target_link(db, python_config, found.target_place) {
                Some(link) => format!("{text}\n\n`_target_` from {link}"),
                None => text,
            }
        });
        let parameters = match (found, &replacement) {
            (Err(error), None) => return Err(error),
            (Ok(Some(found)), _) if found.iter().any(|(_, text)| text.is_some()) => found,
            (Ok(Some(_)), None) => return Ok(None),
            (Ok(None), None) => continue,
            _ => Vec::new(),
        };
        let texts = parameters.into_iter().map(|(launch, text)| {
            let text = text.unwrap_or_else(|| "The `_target_` does not take this argument".into());
            (launch, text)
        });
        let sections = launch_sections(texts.collect());
        let text = match replacement {
            None => sections.join(SEPARATOR),
            Some(found) => {
                let lines = found.lines(db, python_config);
                match sections.as_slice() {
                    [] => format!("{}\n\n{lines}", found.written()),
                    [text] => format!("{text}\n\n{lines}"),
                    _ => format!("{}{SEPARATOR}{lines}", sections.join(SEPARATOR)),
                }
            }
        };
        return Ok(Some(markdown_hover(text, argument.range)));
    }
    Ok(None)
}

/// The parameter `found` of `argument`, with its description.
fn parameter_text(found: &FoundParameter<'_>, argument: &EntryArgument) -> String {
    let FoundParameter {
        definition,
        called,
        parameter,
        ..
    } = found;
    let info = &definition.definition_info;
    let key = match argument {
        EntryArgument::Keyword(key) if parameter.kind == ParameterKind::VarKeyword => Some(key),
        _ => None,
    };
    let key = key.map(String::as_str);
    let name = key.unwrap_or(&parameter.name);
    let signature = info.call_signature().unwrap_or(called);
    let doc = docstrings(info, signature, called)
        .find_map(|docstring| parameter_docs(docstring).remove(name));
    format_parameter(parameter, key, doc.as_ref())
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
            Some(place_link(db, python_config, path, Some(*line)))
        }
    }
}

const SEPARATOR: &str = "\n\n---\n\n";

/// The hover at `range` for the text that each launch gives, with the launches named if they
/// disagree.
fn launches_hover(texts: Vec<(String, String)>, range: Range) -> Hover {
    markdown_hover(launch_sections(texts).join(SEPARATOR), range)
}

fn launch_sections(texts: Vec<(String, String)>) -> Vec<String> {
    by_result(texts)
        .into_iter()
        .map(|(launches, text)| match launches {
            Some(launches) => format!("Runtime context: {launches}\n\n{text}"),
            None => text,
        })
        .collect()
}

/// The signature of `hydra_object`, with the overloads that its arguments match.
fn signature_text(mut definition_info: DefinitionInfo, hydra_object: &HydraObject) -> String {
    narrow_overloads(&mut definition_info, hydra_object);
    match definition_info {
        DefinitionInfo::Function(sig) => format_function(&sig),
        DefinitionInfo::Class(class_info) => format_class(&class_info),
        DefinitionInfo::Method(method_info) => format_method(&method_info),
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
