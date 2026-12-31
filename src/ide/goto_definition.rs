//! Where go-to-definition lands.

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{GotoDefinitionResponse, Location, Position, Range};

use crate::database::HydraDatabase;
use crate::ide::composed_calls::{DocumentCompositions, default_files_without_launch};
use crate::ide::interpolations::definition_places;
use crate::ide::overloads::narrow_overloads;
use crate::ide::target_definition::{definition, module_file, path_to_open};
use crate::python::environment::PythonConfig;
use crate::python::model::{
    DefinitionInfo, ResolveError, ResolvedDefinition, SourcePosition, SourceRange,
};
use crate::yaml::document::Document;
use crate::yaml::{HydraObject, ParsedContent};

/// Ranges in one file.
type FileRanges = (SystemPathBuf, Vec<Range>);

/// The files and ranges where go-to-definition lands from `position`: for an entry of the
/// defaults list, else for an interpolation, else for a `_target_`.
pub(crate) fn places_at(
    db: &HydraDatabase,
    python_config: PythonConfig,
    doc: Document,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Result<Option<Vec<FileRanges>>, ResolveError> {
    let mut places = match (&content.defaults, launches) {
        (Some(defaults), Some(launches)) => {
            launches.default_locations(db, python_config, defaults, position)
        }
        (Some(defaults), None) => {
            default_files_without_launch(db, python_config, doc, defaults, position)
        }
        (None, _) => Vec::new(),
    };
    if places.is_empty() {
        places = definition_places(db, doc, content, position, launches);
    }
    if !places.is_empty() {
        let places = places.into_iter();
        let places = places.map(|(path, range)| (path, vec![range]));
        return Ok(Some(places.collect()));
    }
    let Some(object) = content
        .target_at_position(position)
        .filter(|object| !object.has_missing_target())
    else {
        return Ok(None);
    };
    if let Some(prefix) = object.target_prefix_at(position.character)
        && let Some(location) = segment_location(db, python_config, prefix)
    {
        return Ok(Some(vec![in_file(location)]));
    }
    let location = definition(db, python_config, &object.target.value, |def| {
        definition_location(db, def, Some(object))
    })?;
    let Some((file_path, ranges)) = location else {
        return Ok(None);
    };
    if file_path.is_none() {
        tracing::debug!("goto_definition: the definition has no file to open");
    }
    Ok(file_path.map(|path| vec![in_file((path, ranges))]))
}

fn in_file((path, ranges): (SystemPathBuf, Vec<SourceRange>)) -> FileRanges {
    (path, ranges.into_iter().map(Range::from).collect())
}

/// The module, or else the definition, that `prefix` (a `_target_` cut before
/// its last segment) names. `None` falls back to the full target.
fn segment_location(
    db: &HydraDatabase,
    python_config: PythonConfig,
    prefix: &str,
) -> Option<(SystemPathBuf, Vec<SourceRange>)> {
    if let Some(module_file) = module_file(db, python_config, prefix) {
        tracing::debug!(path = %module_file, "goto_definition: resolved module segment");
        return Some((module_file, vec![SourceRange::default()]));
    }

    if !prefix.contains('.') {
        return None;
    }
    let (file, ranges) = definition(db, python_config, prefix, |def| {
        definition_location(db, def, None)
    })
    .ok()??;
    let file = file?;
    tracing::debug!(path = %file, "goto_definition: resolved definition segment");
    Some((file, ranges))
}

impl From<SourceRange> for Range {
    fn from(range: SourceRange) -> Self {
        let position = |p: SourcePosition| Position::new(p.line, p.column);
        Range::new(position(range.start), position(range.end))
    }
}

/// Where go-to-definition lands for `def`: the runtime implementation when it
/// came from a stub. With `narrow_against`, an overloaded target lands only on
/// the overloads that the object's arguments match.
fn definition_location(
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

pub(crate) fn definition_response(mut locations: Vec<Location>) -> GotoDefinitionResponse {
    if locations.len() == 1 {
        GotoDefinitionResponse::Scalar(locations.remove(0))
    } else {
        GotoDefinitionResponse::Array(locations)
    }
}
