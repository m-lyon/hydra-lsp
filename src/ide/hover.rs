//! Hover for a `_target_`.

use tower_lsp::lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind, Range};

use crate::ide::composed_calls::by_result;
use crate::ide::diagnostics::narrow_overloads;
use crate::python::format::{format_class, format_function, format_method};
use crate::python::model::DefinitionInfo;
use crate::yaml::HydraObject;

/// The hover for `hydra_object`, whose `_target_` resolved to
/// `definition_info`. An overloaded target shows only the overloads that the
/// object's arguments match.
pub(crate) fn hover(definition_info: DefinitionInfo, hydra_object: &HydraObject) -> Hover {
    markdown_hover(
        signature_text(definition_info, hydra_object),
        hydra_object.target_range(),
    )
}

/// The hover at `range` for the text that each launch gives, with the launches named if they
/// disagree.
pub(crate) fn launches_hover(texts: Vec<(String, String)>, range: Range) -> Hover {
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
pub(crate) fn signature_text(
    mut definition_info: DefinitionInfo,
    hydra_object: &HydraObject,
) -> String {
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
