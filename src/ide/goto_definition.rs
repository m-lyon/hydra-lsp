//! Where go-to-definition lands for a `_target_`.

use ruff_db::files::{File, FilePath};
use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{GotoDefinitionResponse, Location, Position, Range, Url};

use crate::database::HydraDatabase;
use crate::ide::diagnostics::narrow_overloads;
use crate::python::model::ResolvedDefinition;
use crate::python::model::{DefinitionInfo, SourcePosition, SourceRange};
use crate::python::typeshed::cached_vendored_path;
use crate::yaml::HydraObject;

impl From<SourceRange> for Range {
    fn from(range: SourceRange) -> Self {
        let position = |p: SourcePosition| Position::new(p.line, p.column);
        Range::new(position(range.start), position(range.end))
    }
}

/// Where go-to-definition lands for `def`: the runtime implementation when it
/// came from a stub. With `narrow_against`, an overloaded target lands only on
/// the overloads that the object's arguments match.
pub(crate) fn definition_location(
    db: &HydraDatabase,
    def: &ResolvedDefinition,
    narrow_against: Option<&HydraObject>,
) -> (Option<SystemPathBuf>, Vec<SourceRange>) {
    if let Some(source) = &def.source {
        let path = source
            .file
            .path(db)
            .as_system_path()
            .map(|p| p.to_path_buf());
        return (path, source.ranges.clone());
    }
    let mut definition_info = def.definition_info.clone();
    if let Some(hydra_object) = narrow_against {
        narrow_overloads(&mut definition_info, hydra_object);
    }
    (
        path_to_open(db, def.file),
        definition_ranges(&definition_info),
    )
}

/// A vendored typeshed stub opens as its cached copy.
pub(crate) fn path_to_open(db: &HydraDatabase, file: File) -> Option<SystemPathBuf> {
    match file.path(db) {
        FilePath::System(path) => Some(path.to_path_buf()),
        FilePath::Vendored(path) => cached_vendored_path(db, path),
        FilePath::SystemVirtual(_) => None,
    }
}

/// Where go-to-definition lands for a target, as ranges in one file.
///
/// An overloaded function or method lands on each of its (already narrowed)
/// overloads.
fn definition_ranges(definition_info: &DefinitionInfo) -> Vec<SourceRange> {
    let signature = match definition_info {
        DefinitionInfo::Function(sig) => sig,
        DefinitionInfo::Method(method_info) => &method_info.signature,
        DefinitionInfo::Class(_) => return vec![definition_info.range()],
    };
    if signature.overloads.is_empty() {
        return vec![definition_info.range()];
    }
    let mut ranges: Vec<_> = signature.overloads.iter().map(|sig| sig.range).collect();
    if !signature.is_overloaded {
        ranges.push(signature.range);
    }
    ranges
}

/// The response for `ranges` in the file at `uri`.
pub(crate) fn definition_response(uri: &Url, ranges: Vec<SourceRange>) -> GotoDefinitionResponse {
    let mut locations: Vec<Location> = ranges
        .into_iter()
        .map(|range| Location {
            uri: uri.clone(),
            range: range.into(),
        })
        .collect();
    if locations.len() == 1 {
        GotoDefinitionResponse::Scalar(locations.remove(0))
    } else {
        GotoDefinitionResponse::Array(locations)
    }
}
