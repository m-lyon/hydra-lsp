//! Hover for a `_target_`.

use tower_lsp::lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind};

use crate::ide::diagnostics::narrow_overloads;
use crate::python::format::{format_class, format_function, format_method};
use crate::python::model::DefinitionInfo;
use crate::yaml::HydraObject;

/// The hover for `hydra_object`, whose `_target_` resolved to
/// `definition_info`. An overloaded target shows only the overloads that the
/// object's arguments match.
pub(crate) fn hover(mut definition_info: DefinitionInfo, hydra_object: &HydraObject) -> Hover {
    narrow_overloads(&mut definition_info, hydra_object);
    let value = match definition_info {
        DefinitionInfo::Function(sig) => format_function(&sig),
        DefinitionInfo::Class(class_info) => format_class(&class_info),
        DefinitionInfo::Method(method_info) => format_method(&method_info),
    };
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: Some(hydra_object.target_range()),
    }
}
