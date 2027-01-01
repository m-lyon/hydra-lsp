//! Where go-to-definition lands.

use ruff_db::source::{line_index, source_text};
use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{GotoDefinitionResponse, Location, Position, Range};

use crate::context::{dangling_entry_flag, inline_entry_flag};
use crate::database::HydraDatabase;
use crate::ide::argument_parameter::{FoundParameter, argument_parameters};
use crate::ide::composed_calls::{
    ConfigPlace, DocumentCompositions, default_files_without_launch, without_repeats,
};
use crate::ide::interpolations::definition_places;
use crate::ide::overloads::narrow_overloads;
use crate::ide::replaced::Replacement;
use crate::ide::target_definition::{definition, module_file, path_to_open};
use crate::python::environment::PythonConfig;
use crate::python::location::lsp_range;
use crate::python::model::{
    DefinitionInfo, ResolveError, ResolvedDefinition, SourcePosition, SourceRange,
};
use crate::python::names::{NameFinder, Named, Symbol};
use crate::yaml::document::Document;
use crate::yaml::{CommentPlace, EntryArgument, HydraObject, ParsedContent, RunText, contains};

/// Ranges in one file.
type FileRanges = (SystemPathBuf, Vec<Range>);

/// The files and ranges where go-to-definition lands from `position`: for an entry of the
/// defaults list, an interpolation, the code of a `run` directive, a key or a `_target_`.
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
            let found = launches.default_locations(db, python_config, defaults, position);
            without_repeats(found.into_iter().flat_map(|(_, places)| places).collect())
        }
        (Some(defaults), None) => {
            default_files_without_launch(db, python_config, doc, defaults, position)
        }
        (None, _) => Vec::new(),
    };
    if places.is_empty() {
        places = definition_places(db, doc, content, position, launches);
    }
    if places.is_empty() {
        places = launch_code(db, python_config, doc.text(db), position);
    }
    if places.is_empty() && content.target_at_position(position).is_none() {
        places = key_places(db, python_config, content, position, launches)?;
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

/// The function or the module that the flag at `position` of a `run` directive names.
fn launch_code(
    db: &HydraDatabase,
    python_config: PythonConfig,
    text: &str,
    position: Position,
) -> Vec<ConfigPlace> {
    let Some(CommentPlace::Run(run)) = CommentPlace::at(text, position) else {
        return Vec::new();
    };
    let Some(code) = entry_code_at(&run) else {
        return Vec::new();
    };
    let Some((module, function)) = code.split_once(':') else {
        let file = module_file(db, python_config, code);
        return file
            .map(|path| (path, Range::default()))
            .into_iter()
            .collect();
    };
    let named = NameFinder::new(db, python_config).named(&format!("{module}.{function}"));
    let Named::Symbols(symbols) = named else {
        return Vec::new();
    };
    // Python uses the last definition.
    let symbol = symbols.last();
    symbol
        .and_then(|symbol| place(db, *symbol))
        .into_iter()
        .collect()
}

/// The value of the `--main` or `--compose` flag at the cursor of `run`.
fn entry_code_at(run: &RunText) -> Option<&str> {
    let argument = run.argument_at_cursor()?;
    let written = &run.text[argument.clone()];
    match dangling_entry_flag(&run.text[..argument.start]) {
        Some(_) => Some(written),
        None => inline_entry_flag(written).map(|(_, code)| code),
    }
}

/// The Python parameter that takes the key at `position`, else the key whose value it replaces.
fn key_places(
    db: &HydraDatabase,
    python_config: PythonConfig,
    content: &ParsedContent,
    position: Position,
    launches: Option<&DocumentCompositions>,
) -> Result<Vec<ConfigPlace>, ResolveError> {
    let mut interpolations = content.interpolations.iter();
    if interpolations.any(|found| contains(found.interpolation.span, position)) {
        return Ok(Vec::new());
    }
    for argument in content.arguments_at(position) {
        if argument.entry.argument == EntryArgument::HydraKeyword {
            break;
        }
        let parameters =
            argument_parameters(db, python_config, content, &argument, launches, |found| {
                parameter_place(db, python_config, &found)
            });
        if let Ok(Some(parameters)) = &parameters {
            let places = parameters.iter().filter_map(|(_, place)| place.clone()?);
            let places = without_repeats(places.collect());
            if !places.is_empty() {
                return Ok(places);
            }
        }
        if let (EntryArgument::Keyword(key), Some(launches)) = (&argument.entry.argument, launches)
        {
            let mapping = argument.entry.mapping;
            let replaced = Replacement::of(db, python_config, launches, content, mapping, key);
            if let Some(replaced) = replaced {
                return Ok(replaced.places());
            }
        }
        if parameters?.is_some() {
            break;
        }
    }
    Ok(Vec::new())
}

fn parameter_place(
    db: &HydraDatabase,
    python_config: PythonConfig,
    found: &FoundParameter<'_>,
) -> Option<ConfigPlace> {
    let finder = NameFinder::new(db, python_config);
    let symbols = finder.written_parameters(found.definition, &found.parameter.name);
    let places: Vec<_> = symbols.iter().filter_map(|it| place(db, *it)).collect();
    // The other places are in other overloads, or in the base classes of a dataclass.
    let called = Range::from(found.called.range);
    let is_called =
        |(_, range): &&ConfigPlace| called.start <= range.start && range.end <= called.end;
    places.iter().find(is_called).or(places.first()).cloned()
}

fn place(db: &HydraDatabase, symbol: Symbol) -> Option<ConfigPlace> {
    let range = lsp_range(
        symbol.range,
        &line_index(db, symbol.file),
        source_text(db, symbol.file).as_str(),
    );
    Some((path_to_open(db, symbol.file)?, range))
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
