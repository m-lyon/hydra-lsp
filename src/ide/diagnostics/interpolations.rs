//! The interpolations of a composed config that name a key it does not have.

use tower_lsp::lsp_types::Range;

use super::composed::Place;
use super::diagnostic_in;
use super::launch::LaunchDiagnostic;
use crate::compose::{ComposedKind, ComposedNode, Composition, NamedKey, Source};
use crate::context::Override;
use crate::rules::DiagnosticRule;
use crate::yaml::interpolations;

pub(super) fn unresolved_interpolations(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    overrides: &[Override],
) -> Vec<LaunchDiagnostic> {
    // A schema that a package stores can have the key.
    if composition.can_change {
        return Vec::new();
    }
    let mut found = Vec::new();
    check_node(
        db,
        composition,
        overrides,
        &composition.root,
        &mut Vec::new(),
        &mut found,
    );
    found
}

fn check_node(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    overrides: &[Override],
    node: &ComposedNode,
    path: &mut Vec<String>,
    found: &mut Vec<LaunchDiagnostic>,
) {
    let mut check_child = |key: String, child| {
        path.push(key);
        check_node(db, composition, overrides, child, path, found);
        path.pop();
    };
    let scalar = match &node.kind {
        ComposedKind::Mapping(mapping) => {
            for entry in &mapping.entries {
                check_child(entry.key.clone(), &entry.value);
            }
            return;
        }
        ComposedKind::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                check_child(index.to_string(), item);
            }
            return;
        }
        ComposedKind::Scalar(scalar) => scalar,
        ComposedKind::Other => return,
    };
    for (index, interpolation) in interpolations(&scalar.text).iter().enumerate() {
        let Some(names) = interpolation.key_path() else {
            continue;
        };
        let named = composition
            .view()
            .named_key(path, names.dots, &names.key_names());
        let written = &scalar.text[interpolation.span.clone()];
        let mut message = match named {
            NamedKey::Absent(key) => format!(
                "Could not resolve '{written}': the composed config has no key '{}'",
                key.join(".")
            ),
            NamedKey::AboveRoot => {
                format!("Could not resolve '{written}': it goes above the root of the config")
            }
            NamedKey::Found(_) | NamedKey::Unknown => continue,
        };
        if let Source::Override(index) = node.source
            && let Some(item) = overrides.get(index)
        {
            message = format!("{message} (in the override '{item}')");
        }
        let range = written_range(db, composition, node.source, index);
        let place = match composition.location(node.source) {
            Some((file, _)) => Place::File {
                path: file.to_path_buf(),
                range,
            },
            None => Place::Launch,
        };
        let rule = DiagnosticRule::UnresolvedInterpolation;
        found.push(LaunchDiagnostic {
            place,
            diagnostic: diagnostic_in(range, rule.default_severity(), Some(rule), message),
            argument: true,
        });
    }
}

/// Where the interpolation at `index` of the scalar from `source` is written.
fn written_range(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    source: Source,
    index: usize,
) -> Range {
    let scalar = source.range().unwrap_or_default();
    let document = composition.document_of(source);
    let parsed = document.map(|document| document.parsed(db));
    let written = parsed.as_ref().and_then(|parsed| {
        let interpolations = parsed.result().ok()?.interpolations.iter();
        interpolations.filter(|it| it.scalar == scalar).nth(index)
    });
    written.map_or(scalar, |written| written.interpolation.span)
}
