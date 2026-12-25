//! Hover for a `_target_`, and for an argument whose `_target_` is in another config.

use tower_lsp::lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind, Range, Url};

use crate::ide::composed_calls::{ComposedCall, TargetOrigin, by_result};
use crate::ide::diagnostics::{narrow_overloads, shown_path};
use crate::python::environment::PythonConfig;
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

/// The text for `hydra_object` as a launch composes it, with the place of a `_target_` that
/// is not in the mapping under the cursor.
pub(crate) fn composed_text(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    definition_info: DefinitionInfo,
    call: &ComposedCall,
) -> String {
    let text = signature_text(definition_info, &call.object);
    match &call.target_origin {
        TargetOrigin::Mapping => text,
        TargetOrigin::Override(written) => {
            format!("{text}\n\n`_target_` from the override `{written}`")
        }
        TargetOrigin::Elsewhere { path, line } => {
            let line = line + 1;
            let shown = format!("{}:{line}", shown_path(db, python, path));
            match Url::from_file_path(path.as_std_path()) {
                Ok(uri) => format!("{text}\n\n`_target_` from [{shown}]({uri}#L{line})"),
                Err(()) => format!("{text}\n\n`_target_` from {shown}"),
            }
        }
    }
}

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
