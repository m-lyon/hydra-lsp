//! Rename of the names in a Hydra config, in every file that has them.

mod conflicts;
mod graph;
mod mentions;
mod python;
mod scopes;
mod uses;
mod written;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use ruff_db::Db;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_stdlib::identifiers::is_identifier;
use tower_lsp::lsp_types::{
    AnnotatedTextEdit, ChangeAnnotation, DocumentChangeOperation, DocumentChanges, OneOf,
    OptionalVersionedTextDocumentIdentifier, Position, PrepareRenameResponse, Range, RenameFile,
    ResourceOp, TextDocumentEdit, TextEdit, Url, WorkspaceEdit,
};

use self::conflicts::conflict;
use self::graph::{Connected, connected};
use self::mentions::{EVERY_APP, Mentions, Name};
use self::python::{PythonPlaces, is_own};
use self::scopes::{config_files, declared_launches, document_scope, loads, visit_scopes};
use self::uses::{Changed, uses};
use self::written::{Site, text_in};
use crate::config::{ConfigDocument, HYDRA_KEY, OpenDocuments, OpenSet, YML_EXTENSION};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::python::environment::PythonConfig;
use crate::python::names::Symbol;
use crate::yaml::document::{Document, is_hydra_file, parsed_yaml};
use crate::yaml::{ConfigScalar, DEFAULTS_KEY, HYDRA_KEYWORDS, Scalar, contains};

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

/// The label of the changes that the user has to confirm.
const UNCERTAIN: &str = "hydrust-uncertain";
/// A message lists at most this many places.
const MAX_SHOWN: usize = 10;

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
    /// It asks the user to confirm some of the changes.
    pub(crate) annotations: bool,
}

impl ClientEdits {
    /// Whether the client can ask the user to confirm the change of `place` to `new_name`.
    fn can_confirm(self, place: &Place, new_name: &str) -> bool {
        let is_possible = match place {
            // The place can be an attribute or an argument.
            Place::Text(path, _) => {
                !matches!(path.extension(), Some("py" | "pyi")) || is_identifier(new_name)
            }
            Place::File(_) | Place::Directory(_) => self.rename_files,
        };
        self.annotations && self.document_changes && is_possible
    }
}

/// The files that are open in the editor.
#[derive(Clone, Copy)]
pub(crate) struct OpenFiles<'a> {
    pub(crate) configs: &'a OpenSet,
    /// The other files with changes that are not on disk.
    pub(crate) unsaved: &'a BTreeSet<SystemPathBuf>,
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
    /// The places that can have the name.
    uncertain: BTreeSet<Place>,
    calls: BTreeSet<String>,
    dependents: BTreeSet<String>,
    /// The `_target_` values whose calls take the name with their `**kwargs`.
    variadic: BTreeSet<String>,
    notebooks: BTreeSet<String>,
    is_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Text(SystemPathBuf, (u32, u32, u32)),
    File(SystemPathBuf),
    Directory(SystemPathBuf),
}

impl Place {
    fn of(site: &Site) -> Option<Self> {
        match site {
            Site::Text {
                path,
                line,
                start,
                end,
            } => Some(Self::Text(path.clone(), (*line, *start, *end))),
            Site::File(path) => Some(Self::File(path.clone())),
            Site::Directory(path) => Some(Self::Directory(path.clone())),
            _ => None,
        }
    }

    fn path(&self) -> &SystemPath {
        let (Self::Text(path, _) | Self::File(path) | Self::Directory(path)) = self;
        path
    }
}

/// The range of the name at `position`. `Ok(None)` if there is no name.
pub(crate) fn prepare_rename_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: OpenFiles<'_>,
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
    open: OpenFiles<'_>,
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
    for place in found.sites.iter().chain(&found.uncertain) {
        if open.unsaved.contains(place.path()) {
            let path = shown_path(db, python, place.path());
            return error(format!("Save `{path}` first"));
        }
    }
    let edit = workspace_edit(db, python, open.configs, &found, new_name, client)?;
    let mut note = Vec::new();
    let list = |places: &BTreeSet<String>| {
        let mut shown: Vec<&str> = places.iter().map(String::as_str).collect();
        shown.truncate(MAX_SHOWN);
        let more = places.len() - shown.len();
        let more = (more > 0).then(|| format!(" and {more} more places"));
        shown.join(", ") + &more.unwrap_or_default()
    };
    if !found.calls.is_empty() {
        note.push(format!(
            "hydrust cannot read the `ConfigStore` calls at {}. Check if they use `{}`.",
            list(&found.calls),
            found.name
        ));
    }
    if !found.variadic.is_empty() {
        let targets = found.variadic.iter().map(|target| format!("`{target}`"));
        note.push(format!(
            "The `**kwargs` of {} take `{}`. Check the code that reads them.",
            list(&targets.collect()),
            found.name
        ));
    }
    if !found.notebooks.is_empty() {
        note.push(format!(
            "hydrust does not change notebooks. Rename `{}` in {}.",
            found.name,
            list(&found.notebooks)
        ));
    }
    let unconfirmed = found.uncertain.iter();
    let mut unconfirmed = unconfirmed
        .filter(|place| !client.can_confirm(place, new_name))
        .peekable();
    if unconfirmed.peek().is_some() {
        let places = unconfirmed.map(|place| {
            let path = shown_path(db, python, place.path());
            match place {
                Place::Text(_, (line, ..)) => format!("{path}:{}", line + 1),
                Place::File(_) | Place::Directory(_) => path,
            }
        });
        note.push(format!(
            "hydrust did not change `{}` at {}, because it does not know what it names there.",
            found.name,
            list(&places.collect())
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
    open: OpenFiles<'_>,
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
    let own = ConfigDocument::Open(doc);
    let Some(document) = document_scope(db, python, path, own, EVERY_APP - 1) else {
        return Ok(None);
    };
    let mut in_document = Mentions::new(db, python, None, None);
    in_document.add_scope(&document);
    in_document.targets(path, own);
    let at_cursor = in_document.found.into_iter().find_map(|mention| {
        let range = text_range(&mention.site)?;
        contains(range, position).then_some((mention.site, range, mention.app == EVERY_APP))
    });
    let Some((cursor, range, is_target)) = at_cursor else {
        let defaults = content.defaults.as_ref();
        if defaults.is_some_and(|defaults| contains(defaults.key_range, position)) {
            return error("Hydra defines `defaults`");
        }
        return Ok(None);
    };
    let Some(name) = text_in(doc.text(db), range) else {
        return Ok(None);
    };
    if is_hydra && !is_target && is_hydra_name(name) {
        return error(format!("Hydra defines `{name}`"));
    }

    let mut mentions = Mentions::new(db, python, Some(name), new_name);
    let files = config_files(db, python, open.configs);
    let mut is_complete = true;
    if is_target {
        for (path, document) in &files {
            if document.text(db).contains(name) {
                mentions.targets(path, *document);
            }
        }
        for (_, texts) in declared_launches(db, python, open.configs, &files) {
            for text in &texts {
                mentions.override_targets(text);
            }
        }
    } else {
        let mut loaded = HashSet::new();
        let mut is_loaded = false;
        let mut waits = false;
        let visited = visit_scopes(db, python, open.configs, doc, name, &mut |scope| {
            is_loaded |= loads(scope, path);
            waits |= scope.composition.waits_for_packages();
            loaded.extend(scope.composition.configs.iter().map(|it| it.path.clone()));
            mentions.add_scope(scope);
        });
        is_complete = visited.is_continue();
        if waits && python.is_searching_packages(db) {
            return error("hydrust still searches the installed packages. Try again soon");
        }
        if !is_loaded && !is_hydra {
            return Ok(None);
        }
        // Python code can join the keys of a file that no launch loads.
        let others = files.iter().filter(|(own, document)| {
            !loaded.contains(own)
                && document.text(db).contains(name)
                && (own.as_path() != path || !is_loaded)
        });
        for (index, (path, document)) in others.enumerate() {
            let app = EVERY_APP - 1 - index;
            if let Some(scope) = document_scope(db, python, path, *document, app) {
                mentions.add_scope(&scope);
            }
        }
    }

    let mut python_places = PythonPlaces::new(db, python, name);
    while find_python_places(
        &mut mentions,
        &mut python_places,
        &cursor,
        new_name.is_some(),
    ) {}
    let connected = connected(&mentions.found, &cursor);

    let names: HashSet<Name> = connected.names.iter().copied().cloned().collect();
    let mut found = Occurrences {
        range,
        name: name.to_string(),
        names,
        sites: BTreeSet::new(),
        uncertain: BTreeSet::new(),
        calls: BTreeSet::new(),
        dependents: BTreeSet::new(),
        variadic: BTreeSet::new(),
        notebooks: std::mem::take(&mut python_places.notebooks),
        is_complete,
    };
    let mut blocked = BTreeSet::new();
    for site in &connected.sites {
        match site {
            Site::Blocked(reason) => {
                blocked.insert(reason.clone());
            }
            Site::Call(call) => {
                found.calls.insert(call.clone());
            }
            Site::Dependent(place) => {
                found.dependents.insert(place.clone());
            }
            Site::Variadic(target) => {
                found.variadic.insert(target.clone());
            }
            _ => found.sites.extend(Place::of(site)),
        }
    }
    let uncertain = connected.uncertain_sites.iter();
    found.uncertain = uncertain.filter_map(|site| Place::of(site)).collect();
    if let Some(reason) = blocked.first() {
        return error(format!("Cannot rename `{name}`. {reason}"));
    }
    if found.names.is_empty() {
        return error(format!("hydrust does not know what `{name}` names here"));
    }
    if let Some(new_name) = new_name {
        let changed = changed_names(&mentions, &connected, &python_places);
        let place = |symbol: &Symbol| Place::of(&python_places.site(symbol.file, symbol.range));
        let uses = uses(db, python, name, &changed);
        found.sites.extend(uses.certain.iter().filter_map(place));
        found
            .uncertain
            .extend(uses.uncertain.iter().filter_map(place));
        if let Some(taken) = conflict(db, python, &changed.places, name, new_name) {
            return error(format!(
                "Cannot rename `{name}`. The code at {taken} already uses the name `{new_name}`"
            ));
        }
    }
    found.uncertain = &found.uncertain - &found.sites;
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

/// Add the places of the Python names that change with `cursor`. Returns whether there is a new
/// name.
fn find_python_places(
    mentions: &mut Mentions<'_>,
    places: &mut PythonPlaces<'_>,
    cursor: &Site,
    is_search: bool,
) -> bool {
    let connected = connected(&mentions.found, cursor);
    let names = connected.names.iter().chain(&connected.uncertain_names);
    let symbols: Vec<Symbol> = names
        .filter_map(|name| match name {
            Name::Python(symbol) => Some(*symbol),
            _ => None,
        })
        .collect();
    let mut is_new = false;
    for symbol in symbols {
        is_new |= places.expand(mentions, symbol, is_search);
    }
    is_new
}

fn changed_names(
    mentions: &Mentions<'_>,
    connected: &Connected<'_>,
    python: &PythonPlaces<'_>,
) -> Changed {
    let mut changed = Changed::default();
    for name in &connected.names {
        match name {
            Name::Key(path) => drop(changed.keys.insert(path.clone())),
            Name::Group(path) => drop(changed.groups.insert(path.clone())),
            Name::Option(path) => drop(changed.options.insert(path.clone())),
            Name::Unresolved(path) => drop(changed.unresolved.insert(path.clone())),
            Name::Python(_) => {}
        }
    }
    let places = connected.sites.iter();
    changed.places = places
        .filter_map(|site| python.places.get(*site).copied())
        .collect();
    for mention in &mentions.found {
        if let Some(Name::Key(path)) = &mention.name
            && let [.., parent, _] = path.as_slice()
            && !changed.keys.contains(path)
        {
            changed.other_parents.insert(parent.clone());
        }
    }
    changed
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
    for place in &found.sites {
        let path = place.path();
        if !is_own(db, python, path) {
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
    let is_python = |name: &Name| matches!(name, Name::Python(_) | Name::Unresolved(_));
    if names.iter().any(is_python) && !is_identifier(new_name) {
        return error(format!("`{new_name}` is not a valid name in Python"));
    }
    if names.iter().all(is_python) {
        return Ok(());
    }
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

/// The version of an open document, and each change of the file with whether it is certain.
type FileEdits = (Url, Option<i32>, Vec<(TextEdit, bool)>);

fn workspace_edit(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    found: &Occurrences,
    new_name: &str,
    client: ClientEdits,
) -> Result<WorkspaceEdit, RenameError> {
    let mut texts: BTreeMap<&SystemPath, Vec<(Range, bool)>> = BTreeMap::new();
    let mut files = Vec::new();
    let uncertain = found.uncertain.iter();
    let uncertain = uncertain.filter(|place| client.can_confirm(place, new_name));
    let has_uncertain = uncertain.clone().next().is_some();
    let certain = found.sites.iter().map(|place| (place, true));
    for (place, is_certain) in certain.chain(uncertain.map(|place| (place, false))) {
        match place {
            Place::Text(path, (line, start, end)) => {
                let range = Range::new(Position::new(*line, *start), Position::new(*line, *end));
                texts.entry(path).or_default().push((range, is_certain));
            }
            Place::File(path) | Place::Directory(path) => {
                files.push((path.as_path(), is_certain));
            }
        }
    }

    let mut edits: Vec<FileEdits> = Vec::new();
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
        if doc.is_none() && !is_on_disk(db, path, &text) {
            return error(format!(
                "`{}` changed on disk. Try again, or restart hydrust",
                shown_path(db, python, path)
            ));
        }
        if ranges
            .iter()
            .any(|(range, _)| text_in(&text, *range) != Some(found.name.as_str()))
        {
            return error(format!("`{path}` changed. Try again"));
        }
        let edit = |(range, is_certain)| (TextEdit::new(range, new_name.to_string()), is_certain);
        let edits_here = ranges.into_iter().map(edit).collect();
        edits.push((url(path)?, doc.map(|doc| doc.version(db)), edits_here));
    }
    if !client.document_changes {
        let changes = edits.into_iter().map(|(url, _, edits)| {
            let edits = edits.into_iter().map(|(edit, _)| edit);
            (url, edits.collect())
        });
        return Ok(WorkspaceEdit::new(changes.collect()));
    }

    let edits = edits.into_iter().map(|(uri, version, edits)| {
        DocumentChangeOperation::Edit(TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier { uri, version },
            edits: edits
                .into_iter()
                .map(|(text_edit, is_certain)| match is_certain {
                    true => OneOf::Left(text_edit),
                    false => OneOf::Right(AnnotatedTextEdit {
                        text_edit,
                        annotation_id: UNCERTAIN.to_string(),
                    }),
                })
                .collect(),
        })
    });
    let mut operations: Vec<DocumentChangeOperation> = edits.collect();
    // A path is not valid after the rename of a directory above it.
    files.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, is_certain) in files {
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
                annotation_id: (!is_certain).then(|| UNCERTAIN.to_string()),
            },
        )));
    }
    let annotation = ChangeAnnotation {
        label: "Places that hydrust cannot confirm".to_string(),
        needs_confirmation: Some(true),
        description: Some("Only the running code knows what these names are".to_string()),
    };
    Ok(WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Operations(operations)),
        change_annotations: has_uncertain
            .then(|| [(UNCERTAIN.to_string(), annotation)].into_iter().collect()),
    })
}

/// A client that does not watch files does not report a change, so `text` can be old.
fn is_on_disk(db: &HydraDatabase, path: &SystemPath, text: &str) -> bool {
    let without_mark = |text: &str| text.trim_start_matches('\u{feff}').to_string();
    let saved = db.system().read_to_string(path);
    saved.is_ok_and(|saved| without_mark(&saved) == without_mark(text))
}

fn url(path: &SystemPath) -> Result<Url, RenameError> {
    Url::from_file_path(path.as_std_path())
        .map_err(|()| RenameError(format!("hydrust cannot write the URI of `{path}`")))
}
