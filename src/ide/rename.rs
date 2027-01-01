//! Rename of the names in a Hydra config, in every file that has them.

mod conflicts;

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
use crate::config::{ConfigDocument, OpenDocuments, OpenSet, YML_EXTENSION};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::ide::occurrences::python::is_own;
use crate::ide::occurrences::written::text_in;
use crate::ide::occurrences::{
    ConfigName, Goal, Name, Occurrences, Place, config_name_at, occurrences,
};
use crate::python::environment::PythonConfig;
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{ConfigScalar, Scalar, contains, is_hydra_name};

/// The label of the changes that the user has to confirm.
const UNCERTAIN: &str = "hydrust-uncertain";
/// A message lists at most this many places.
const MAX_SHOWN: usize = 10;

/// Why hydrust does not rename a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenameError(String);

impl RenameError {
    pub(crate) fn new(message: String) -> Self {
        Self(message)
    }
}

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

/// The range of the name at `position`. `Ok(None)` if there is no name.
pub(crate) fn prepare_rename_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: OpenFiles<'_>,
    doc: Document,
    position: Position,
    client: ClientEdits,
) -> Result<Option<PrepareRenameResponse>, RenameError> {
    let goal = Goal::PrepareRename;
    let Some((name, found)) = changes(db, python, open, doc, position, goal)? else {
        return Ok(None);
    };
    check_files(db, python, &name.text, &found, client)?;
    Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
        range: name.range,
        placeholder: name.text,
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
    let goal = Goal::Rename(new_name);
    let Some((name, found)) = changes(db, python, open, doc, position, goal)? else {
        return Ok(None);
    };
    let name = name.text.as_str();
    if name == new_name {
        let edit = WorkspaceEdit::default();
        return Ok(Some(Rename { edit, note: None }));
    }
    check_files(db, python, name, &found, client)?;
    check_name(new_name, &found.names)?;
    for place in found.sites.iter().chain(&found.uncertain) {
        if open.unsaved.contains(place.path()) {
            let path = shown_path(db, python, place.path());
            return error(format!("Save `{path}` first"));
        }
    }
    let edit = workspace_edit(db, python, open.configs, name, &found, new_name, client)?;
    let mut note = Vec::new();
    if !found.calls.is_empty() {
        note.push(format!(
            "hydrust cannot read the `ConfigStore` calls at {}. Check if they use `{}`.",
            listed(&found.calls),
            name
        ));
    }
    if !found.variadic.is_empty() {
        let targets = found.variadic.iter().map(|target| format!("`{target}`"));
        note.push(format!(
            "The `**kwargs` of {} take `{}`. Check the code that reads them.",
            listed(&targets.collect()),
            name
        ));
    }
    if !found.notebooks.is_empty() {
        note.push(format!(
            "hydrust does not change notebooks. Rename `{}` in {}.",
            name,
            listed(&found.notebooks)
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
            name,
            listed(&places.collect())
        ));
    }
    if !found.dependents.is_empty() {
        note.push(format!(
            "The defaults-list entries at {} use `{}` in the name of a config. Check the files that they select.",
            listed(&found.dependents),
            name
        ));
    }
    if found.has_more_launches {
        note.push(format!(
            "The workspace has too many launches to check. Search for other uses of `{}`.",
            name
        ));
    }
    let note = (!note.is_empty()).then(|| note.join(" "));
    Ok(Some(Rename { edit, note }))
}

/// The first of `places`, and the number of the others.
pub(crate) fn listed(places: &BTreeSet<String>) -> String {
    let mut shown: Vec<&str> = places.iter().map(String::as_str).collect();
    shown.truncate(MAX_SHOWN);
    let more = places.len() - shown.len();
    let more = (more > 0).then(|| format!(" and {more} more places"));
    shown.join(", ") + &more.unwrap_or_default()
}

pub(crate) fn error<T>(message: impl Into<String>) -> Result<T, RenameError> {
    Err(RenameError(message.into()))
}

/// The name at `position`, and the places that a rename changes.
fn changes(
    db: &HydraDatabase,
    python: PythonConfig,
    open: OpenFiles<'_>,
    doc: Document,
    position: Position,
    goal: Goal<'_>,
) -> Result<Option<(ConfigName, Occurrences)>, RenameError> {
    let Some(at) = config_name_at(db, python, doc, position) else {
        let parsed = parsed_yaml(db, doc);
        let defaults = parsed.result().ok().and_then(|it| it.defaults.as_ref());
        if defaults.is_some_and(|defaults| contains(defaults.key_range, position)) {
            return error("Hydra defines `defaults`");
        }
        return Ok(None);
    };
    let name = at.text.as_str();
    if at.is_hydra && !at.is_target && is_hydra_name(name) {
        return error(format!("Hydra defines `{name}`"));
    }
    let Some(found) = occurrences(db, python, open.configs, doc, &at, goal) else {
        return Ok(None);
    };
    if found.waits_for_packages {
        return error("hydrust still searches the installed packages. Try again soon");
    }
    if let Some(reason) = found.blocked.first() {
        return error(format!("Cannot rename `{name}`. {reason}"));
    }
    if found.names.is_empty() {
        return error(format!("hydrust does not know what `{name}` names here"));
    }
    if let Goal::Rename(new_name) = goal
        && let Some(taken) = conflict(db, python, &found.symbols, name, new_name)
    {
        return error(format!(
            "Cannot rename `{name}`. The code at {taken} already uses the name `{new_name}`"
        ));
    }
    for place in &found.sites {
        if let Place::Directory(directory) = place
            && let Some(root) = found.roots.iter().find(|root| root.starts_with(directory))
        {
            return error(format!(
                "Cannot rename `{name}`. `{}` holds the config directory `{}`",
                shown_path(db, python, directory),
                shown_path(db, python, root)
            ));
        }
    }
    Ok(Some((at, found)))
}

/// Check that hydrust can change every place of `found`.
fn check_files(
    db: &HydraDatabase,
    python: PythonConfig,
    name: &str,
    found: &Occurrences,
    client: ClientEdits,
) -> Result<(), RenameError> {
    for place in &found.sites {
        let path = place.path();
        if !is_own(db, python, path) {
            return error(format!(
                "Cannot rename `{name}`. `{path}` is not a file of the workspace"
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
pub(crate) fn check_name(new_name: &str, names: &HashSet<Name>) -> Result<(), RenameError> {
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
pub(crate) type FileEdits = (Url, Option<i32>, Vec<(TextEdit, bool)>);

/// A change of one text of a file.
pub(crate) struct Change<'a> {
    pub(crate) range: Range,
    pub(crate) old: &'a str,
    pub(crate) new: &'a str,
    pub(crate) is_certain: bool,
}

fn workspace_edit(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    name: &str,
    found: &Occurrences,
    new_name: &str,
    client: ClientEdits,
) -> Result<WorkspaceEdit, RenameError> {
    let mut texts: BTreeMap<&SystemPath, Vec<Change<'_>>> = BTreeMap::new();
    let mut files = Vec::new();
    let uncertain = found.uncertain.iter();
    let uncertain = uncertain.filter(|place| client.can_confirm(place, new_name));
    let has_uncertain = uncertain.clone().next().is_some();
    let certain = found.sites.iter().map(|place| (place, true));
    for (place, is_certain) in certain.chain(uncertain.map(|place| (place, false))) {
        match place {
            Place::Text(path, (line, start, end)) => {
                let range = Range::new(Position::new(*line, *start), Position::new(*line, *end));
                texts.entry(path).or_default().push(Change {
                    range,
                    old: name,
                    new: new_name,
                    is_certain,
                });
            }
            Place::File(path) | Place::Directory(path) => {
                files.push((path.as_path(), is_certain));
            }
        }
    }

    let edits = file_edits(db, python, open, texts)?;
    if !client.document_changes {
        let changes = edits.into_iter().map(|(url, _, edits)| {
            let edits = edits.into_iter().map(|(edit, _)| edit);
            (url, edits.collect())
        });
        return Ok(WorkspaceEdit::new(changes.collect()));
    }

    let edits = text_documents(edits).map(DocumentChangeOperation::Edit);
    let mut operations: Vec<DocumentChangeOperation> = edits.collect();
    // A path is not valid after the rename of a directory above it.
    files.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, is_certain) in files {
        let new_file = path.file_name().and_then(|file_name| {
            let extension = file_name.strip_prefix(name).unwrap_or_default();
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

/// Check that the files still have the old texts, and give their edits.
pub(crate) fn file_edits(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    texts: BTreeMap<&SystemPath, Vec<Change<'_>>>,
) -> Result<Vec<FileEdits>, RenameError> {
    let mut edits: Vec<FileEdits> = Vec::new();
    for (path, changes) in texts {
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
        if changes
            .iter()
            .any(|change| text_in(&text, change.range) != Some(change.old))
        {
            return error(format!("`{path}` changed. Try again"));
        }
        let edit = |change: Change<'_>| {
            let edit = TextEdit::new(change.range, change.new.to_string());
            (edit, change.is_certain)
        };
        let edits_here = changes.into_iter().map(edit).collect();
        edits.push((url(path)?, doc.map(|doc| doc.version(db)), edits_here));
    }
    Ok(edits)
}

pub(crate) fn text_documents(edits: Vec<FileEdits>) -> impl Iterator<Item = TextDocumentEdit> {
    edits.into_iter().map(|(uri, version, edits)| {
        let edits = edits
            .into_iter()
            .map(|(text_edit, is_certain)| match is_certain {
                true => OneOf::Left(text_edit),
                false => OneOf::Right(AnnotatedTextEdit {
                    text_edit,
                    annotation_id: UNCERTAIN.to_string(),
                }),
            });
        TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier { uri, version },
            edits: edits.collect(),
        }
    })
}

/// A client that does not watch files does not report a change, so `text` can be old.
fn is_on_disk(db: &HydraDatabase, path: &SystemPath, text: &str) -> bool {
    let saved = db.system().read_to_string(path);
    saved.is_ok_and(|saved| is_same_text(&saved, text))
}

/// Whether two texts are equal without their byte order marks.
pub(crate) fn is_same_text(one: &str, other: &str) -> bool {
    let without_mark = |text: &str| text.trim_start_matches('\u{feff}').to_string();
    without_mark(one) == without_mark(other)
}

fn url(path: &SystemPath) -> Result<Url, RenameError> {
    Url::from_file_path(path.as_std_path())
        .map_err(|()| RenameError(format!("hydrust cannot write the URI of `{path}`")))
}
