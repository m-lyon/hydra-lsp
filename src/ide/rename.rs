//! Rename of the keys, the groups and the options of a Hydra config, in every file that names them.

mod mentions;
mod scopes;
mod written;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{
    DocumentChangeOperation, DocumentChanges, OneOf, OptionalVersionedTextDocumentIdentifier,
    Position, PrepareRenameResponse, Range, RenameFile, ResourceOp, TextDocumentEdit, TextEdit,
    Url, WorkspaceEdit,
};

use self::mentions::{Mentions, Name};
use self::scopes::{document_scope, loads, visit_scopes};
use self::written::Site;
use crate::config::{ConfigDocument, HYDRA_KEY, OpenDocuments, OpenSet, YML_EXTENSION};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::python::environment::{PythonConfig, site_packages};
use crate::yaml::document::{Document, is_hydra_file, parsed_yaml};
use crate::yaml::{
    ConfigScalar, DEFAULTS_KEY, HYDRA_KEYWORDS, Scalar, contains, utf16_col_to_byte_offset,
};

/// The names that Hydra reads in a config, a package or a defaults list.
const HYDRA_NAMES: [&str; 7] = [
    HYDRA_KEY,
    DEFAULTS_KEY,
    "_self_",
    "_global_",
    "_group_",
    "_here_",
    "_name_",
];

/// Why hydrust does not rename a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenameError(String);

impl fmt::Display for RenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The changes of a rename that the client can make.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClientEdits {
    /// It takes the version of a document with its changes.
    pub(crate) document_changes: bool,
    pub(crate) rename_files: bool,
}

#[derive(Debug)]
pub(crate) struct Rename {
    pub(crate) edit: WorkspaceEdit,
    /// What the user has to change by hand.
    pub(crate) note: Option<String>,
}

/// The name at the cursor, and every place that has it.
struct Occurrences {
    range: Range,
    name: String,
    names: HashSet<Name>,
    sites: BTreeSet<Place>,
    calls: BTreeSet<String>,
    dependents: BTreeSet<String>,
    is_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Text(SystemPathBuf, (u32, u32, u32)),
    File(SystemPathBuf),
    Directory(SystemPathBuf),
}

/// The range of the name at `position`. `Ok(None)` if there is no name.
pub(crate) fn prepare_rename_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    position: Position,
    client: ClientEdits,
) -> Result<Option<PrepareRenameResponse>, RenameError> {
    let Some(found) = occurrences(db, python, open, doc, position, None)? else {
        return Ok(None);
    };
    check_files(db, python, &found, client)?;
    Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
        range: found.range,
        placeholder: found.name,
    }))
}

/// The changes that give the name at `position` the name `new_name`.
pub(crate) fn rename_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    position: Position,
    new_name: &str,
    client: ClientEdits,
) -> Result<Option<Rename>, RenameError> {
    let new_name = new_name.trim();
    let Some(found) = occurrences(db, python, open, doc, position, Some(new_name))? else {
        return Ok(None);
    };
    if found.name == new_name {
        let edit = WorkspaceEdit::default();
        return Ok(Some(Rename { edit, note: None }));
    }
    check_files(db, python, &found, client)?;
    check_name(new_name, &found.names)?;
    let edit = workspace_edit(db, open, &found, new_name, client)?;
    let mut note = Vec::new();
    if !found.calls.is_empty() {
        let calls: Vec<&str> = found.calls.iter().map(String::as_str).collect();
        note.push(format!(
            "hydrust does not change Python code. Change `{}` to `{new_name}` in the Hydra calls at {}.",
            found.name,
            calls.join(", ")
        ));
    }
    if !found.dependents.is_empty() {
        let places: Vec<&str> = found.dependents.iter().map(String::as_str).collect();
        note.push(format!(
            "The defaults-list entries at {} use `{}` in the name of a config. Check the files that they select.",
            places.join(", "),
            found.name
        ));
    }
    if !found.is_complete {
        note.push(format!(
            "The workspace has too many launches to check. Search for other uses of `{}`.",
            found.name
        ));
    }
    let note = (!note.is_empty()).then(|| note.join(" "));
    Ok(Some(Rename { edit, note }))
}

fn error<T>(message: impl Into<String>) -> Result<T, RenameError> {
    Err(RenameError(message.into()))
}

fn occurrences(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    position: Position,
    new_name: Option<&str>,
) -> Result<Option<Occurrences>, RenameError> {
    let parsed = parsed_yaml(db, doc);
    let (Some(path), Ok(content)) = (doc.path(db), parsed.result()) else {
        return Ok(None);
    };
    let is_hydra = is_hydra_file(db, doc)
        || content.defaults.is_some()
        || content.package.is_some()
        || !content.context_directives.runs.is_empty();
    let Some(document) = document_scope(db, python, doc) else {
        return Ok(None);
    };
    let mut in_document = Mentions::new(db, python, None, None);
    in_document.add_scope(&document);
    let at_cursor = in_document.found.into_iter().find_map(|mention| {
        let range = text_range(&mention.site)?;
        contains(range, position).then_some((mention.site, range))
    });
    let Some((cursor, range)) = at_cursor else {
        let defaults = content.defaults.as_ref();
        if defaults.is_some_and(|defaults| contains(defaults.key_range, position)) {
            return error("Hydra defines `defaults`");
        }
        if is_hydra && content.target_at_position(position).is_some() {
            return error("`_target_` names Python code, and hydrust does not change Python code");
        }
        return Ok(None);
    };
    let Some(name) = text_in(doc.text(db), range) else {
        return Ok(None);
    };
    if is_hydra && is_hydra_name(name) {
        return error(format!("Hydra defines `{name}`"));
    }

    let mut mentions = Mentions::new(db, python, Some(name), new_name);
    let mut is_loaded = false;
    let mut waits = false;
    let visited = visit_scopes(db, python, open, doc, name, &mut |scope| {
        is_loaded |= loads(scope, path);
        waits |= scope.composition.waits_for_packages();
        mentions.add_scope(scope);
    });
    if waits && python.is_searching_packages(db) {
        return error("hydrust still searches the installed packages. Try again soon");
    }
    if !is_loaded {
        if !is_hydra {
            return Ok(None);
        }
        mentions.add_scope(&document);
    }

    let mut found = Occurrences {
        range,
        name: name.to_string(),
        names: HashSet::new(),
        sites: BTreeSet::new(),
        calls: BTreeSet::new(),
        dependents: BTreeSet::new(),
        is_complete: visited.is_continue(),
    };
    let mut blocked = BTreeSet::new();
    for (name, site) in connected(&mentions, &cursor) {
        found.names.extend(name.cloned());
        match site {
            Site::Text {
                path,
                line,
                start,
                end,
            } => {
                let place = (*line, *start, *end);
                found.sites.insert(Place::Text(path.clone(), place));
            }
            Site::Directory(path) => {
                found.sites.insert(Place::Directory(path.clone()));
            }
            Site::File(path) => {
                found.sites.insert(Place::File(path.clone()));
            }
            Site::Blocked(reason) => {
                blocked.insert(reason.clone());
            }
            Site::Call(call) => {
                found.calls.insert(call.clone());
            }
            Site::Dependent(place) => {
                found.dependents.insert(place.clone());
            }
            Site::Link(..) => {}
        }
    }
    if let Some(reason) = blocked.first() {
        return error(format!("Cannot rename `{name}`. {reason}"));
    }
    if found.names.is_empty() {
        return error(format!("hydrust does not know what `{name}` names here"));
    }
    for place in &found.sites {
        if let Place::Directory(directory) = place
            && let Some(root) = mentions
                .roots
                .iter()
                .find(|root| root.starts_with(directory))
        {
            return error(format!(
                "Cannot rename `{name}`. `{}` holds the config directory `{}`",
                shown_path(db, python, directory),
                shown_path(db, python, root)
            ));
        }
    }
    Ok(Some(found))
}

/// The mentions that change together with the text at `start`: a place joins the names that it
/// has in all launches, and a name joins its places.
fn connected<'a>(mentions: &'a Mentions<'_>, start: &'a Site) -> Vec<(Option<&'a Name>, &'a Site)> {
    let mut by_name: HashMap<(usize, &Name), Vec<usize>> = HashMap::new();
    let mut by_site: HashMap<&Site, Vec<usize>> = HashMap::new();
    for (index, mention) in mentions.found.iter().enumerate() {
        by_site.entry(&mention.site).or_default().push(index);
        if let Some(name) = &mention.name {
            by_name.entry((mention.app, name)).or_default().push(index);
        }
    }
    let mut seen_sites: HashSet<&Site> = HashSet::from([start]);
    let mut seen_names: HashSet<(usize, &Name)> = HashSet::new();
    let mut pending = vec![start];
    let mut found = vec![(None, start)];
    while let Some(site) = pending.pop() {
        for index in by_site.get(site).into_iter().flatten() {
            let mention = &mentions.found[*index];
            let Some(name) = &mention.name else {
                continue;
            };
            let name = (mention.app, name);
            if !seen_names.insert(name) {
                continue;
            }
            for index in &by_name[&name] {
                let site = &mentions.found[*index].site;
                found.push((Some(name.1), site));
                // The same reason, call and entry can be about other names.
                let is_place =
                    !matches!(site, Site::Blocked(_) | Site::Call(_) | Site::Dependent(_));
                if seen_sites.insert(site) && is_place {
                    pending.push(site);
                }
            }
        }
    }
    found
}

fn text_range(site: &Site) -> Option<Range> {
    match site {
        Site::Text {
            line, start, end, ..
        } => Some(Range::new(
            Position::new(*line, *start),
            Position::new(*line, *end),
        )),
        _ => None,
    }
}

fn text_in(text: &str, range: Range) -> Option<&str> {
    let line = text.lines().nth(range.start.line as usize)?;
    let byte = |column: u32| utf16_col_to_byte_offset(line, column as usize);
    line.get(byte(range.start.character)..byte(range.end.character))
}

fn is_hydra_name(name: &str) -> bool {
    HYDRA_KEYWORDS.contains(&name) || HYDRA_NAMES.contains(&name)
}

/// Check that hydrust can change every place of `found`.
fn check_files(
    db: &HydraDatabase,
    python: PythonConfig,
    found: &Occurrences,
    client: ClientEdits,
) -> Result<(), RenameError> {
    let workspace = python.workspace_root(db);
    let packages = site_packages(db, python);
    for place in &found.sites {
        let (Place::Text(path, _) | Place::File(path) | Place::Directory(path)) = place;
        let is_installed = packages.iter().any(|root| path.starts_with(root));
        if !path.starts_with(workspace) || is_installed {
            return error(format!(
                "Cannot rename `{}`. `{path}` is not a file of the workspace",
                found.name
            ));
        }
        if !matches!(place, Place::Text(..)) && !client.rename_files {
            return error(format!(
                "Your editor does not support file renames. Rename `{}` first",
                shown_path(db, python, path)
            ));
        }
    }
    Ok(())
}

/// Check that the files can write `new_name` for each of `names`.
fn check_name(new_name: &str, names: &HashSet<Name>) -> Result<(), RenameError> {
    if is_hydra_name(new_name) {
        return error(format!("Hydra defines `{new_name}`"));
    }
    let has_dot = !names.iter().any(|name| !matches!(name, Name::Option(_)));
    let is_character = |character: char| {
        character.is_alphanumeric() || "_-".contains(character) || has_dot && character == '.'
    };
    let is_valid = new_name
        .starts_with(|character: char| character.is_alphanumeric() || character == '_')
        && new_name.chars().all(is_character)
        && !new_name.ends_with(".yaml")
        && !new_name.ends_with(YML_EXTENSION);
    if !is_valid {
        let others = if has_dot {
            "`_`, `-` and `.`"
        } else {
            "`_` and `-`"
        };
        return error(format!(
            "`{new_name}` is not a valid name. Use letters, digits, {others}"
        ));
    }
    if !matches!(Scalar::plain(new_name).config_value(), ConfigScalar::Str(_)) {
        return error(format!("YAML does not read `{new_name}` as a string"));
    }
    Ok(())
}

fn workspace_edit(
    db: &HydraDatabase,
    open: &OpenSet,
    found: &Occurrences,
    new_name: &str,
    client: ClientEdits,
) -> Result<WorkspaceEdit, RenameError> {
    let mut texts: BTreeMap<&SystemPath, Vec<Range>> = BTreeMap::new();
    let mut files = Vec::new();
    for place in &found.sites {
        match place {
            Place::Text(path, (line, start, end)) => {
                let range = Range::new(Position::new(*line, *start), Position::new(*line, *end));
                texts.entry(path).or_default().push(range);
            }
            Place::File(path) | Place::Directory(path) => files.push(path.as_path()),
        }
    }

    let mut edits: Vec<(Url, Option<i32>, Vec<TextEdit>)> = Vec::new();
    for (path, ranges) in texts {
        let doc = open.open_document(path);
        let document = match doc {
            Some(doc) => ConfigDocument::Open(doc),
            None => match ruff_db::files::system_path_to_file(db, path) {
                Ok(file) => ConfigDocument::Disk(file),
                Err(_) => return error(format!("hydrust cannot read `{path}`")),
            },
        };
        let text = document.text(db);
        if ranges
            .iter()
            .any(|range| text_in(&text, *range) != Some(found.name.as_str()))
        {
            return error(format!("`{path}` changed. Try again"));
        }
        let edit = |range| TextEdit::new(range, new_name.to_string());
        let edits_here = ranges.into_iter().map(edit).collect();
        edits.push((url(path)?, doc.map(|doc| doc.version(db)), edits_here));
    }
    if !client.document_changes {
        let changes = edits.into_iter().map(|(url, _, edits)| (url, edits));
        return Ok(WorkspaceEdit::new(changes.collect()));
    }

    let edits = edits.into_iter().map(|(uri, version, edits)| {
        DocumentChangeOperation::Edit(TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier { uri, version },
            edits: edits.into_iter().map(OneOf::Left).collect(),
        })
    });
    let mut operations: Vec<DocumentChangeOperation> = edits.collect();
    // A path is not valid after the rename of a directory above it.
    files.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in files {
        let new_file = path.file_name().and_then(|name| {
            let extension = name.strip_prefix(found.name.as_str()).unwrap_or_default();
            path.parent()
                .map(|parent| parent.join(format!("{new_name}{extension}")))
        });
        let Some(new_file) = new_file else {
            continue;
        };
        operations.push(DocumentChangeOperation::Op(ResourceOp::Rename(
            RenameFile {
                old_uri: url(path)?,
                new_uri: url(&new_file)?,
                options: None,
                annotation_id: None,
            },
        )));
    }
    Ok(WorkspaceEdit {
        document_changes: Some(DocumentChanges::Operations(operations)),
        ..WorkspaceEdit::default()
    })
}

fn url(path: &SystemPath) -> Result<Url, RenameError> {
    Url::from_file_path(path.as_std_path())
        .map_err(|()| RenameError(format!("hydrust cannot write the URI of `{path}`")))
}
