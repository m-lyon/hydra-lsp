//! Hover for a `_target_` or an interpolation.

use tower_lsp::lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind, Position, Range};

use crate::database::HydraDatabase;
use crate::ide::composed_calls::{DocumentCompositions, by_result};
use crate::ide::interpolations::interpolation_values;
use crate::ide::overloads::narrow_overloads;
use crate::ide::target_definition::{call_definitions, definition};
use crate::python::environment::PythonConfig;
use crate::python::format::{format_class, format_function, format_method};
use crate::python::model::{DefinitionInfo, ResolveError};
use crate::yaml::document::Document;
use crate::yaml::{HydraObject, ParsedContent};

/// The hover at `position` of `doc`: for an interpolation, else for a `_target_`.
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
    let Some(hydra_object) = content
        .target_at_position(position)
        .filter(|object| !object.has_missing_target())
    else {
        return Ok(None);
    };
    tracing::debug!(target = hydra_object.target.value, "hover: found target");
    let entry = content.mapping_entries_at(position).into_iter().next();
    let mut calls = launches
        .zip(entry)
        .map(|(launches, entry)| launches.calls(db, entry.mapping))
        .unwrap_or_default();
    // The hover describes the text under the cursor, also if a launch replaces it.
    calls.retain(|call| call.has_own_target);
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
