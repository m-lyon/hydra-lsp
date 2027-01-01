//! The edits that keep the configs correct when the user moves or renames files.

use std::collections::BTreeMap;

use tower_lsp::lsp_types::{DocumentChanges, WorkspaceEdit};

use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::ide::occurrences::moves::{Moves, move_changes};
use crate::ide::occurrences::python::is_own;
use crate::ide::rename::{
    Change, ClientEdits, OpenFiles, Rename, RenameError, check_name, error, file_edits, listed,
    text_documents,
};
use crate::python::environment::PythonConfig;

/// The edits to make before the client does `moves`.
pub(crate) fn file_rename(
    db: &HydraDatabase,
    python: PythonConfig,
    open: OpenFiles<'_>,
    moves: &Moves,
    client: ClientEdits,
) -> Result<Rename, RenameError> {
    let changes = move_changes(db, python, open.configs, moves).map_err(RenameError::new)?;
    for (name, names) in &changes.names {
        check_name(name, names)?;
    }
    let mut texts: BTreeMap<_, Vec<Change<'_>>> = BTreeMap::new();
    for (path, new_texts) in &changes.texts {
        let shown = shown_path(db, python, path);
        if !is_own(db, python, path) {
            return error(format!("`{shown}` is not a file of the workspace"));
        }
        if open.unsaved.contains(path) {
            return error(format!("`{shown}` has changes that are not saved"));
        }
        let mut ends = BTreeMap::new();
        for text in new_texts {
            if ends
                .insert((text.range.start, text.range.end), &text.new)
                .is_some()
            {
                return error(format!("Two launches read `{shown}` in different ways"));
            }
        }
        let new_texts = new_texts.iter().map(|text| Change {
            range: text.range,
            old: &text.old,
            new: &text.new,
            is_certain: true,
        });
        texts.insert(path.as_path(), new_texts.collect());
    }
    let edits = file_edits(db, python, open.configs, texts)?;
    let edit = match client.document_changes {
        true => WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(text_documents(edits).collect())),
            ..WorkspaceEdit::default()
        },
        false => WorkspaceEdit::new(
            edits
                .into_iter()
                .map(|(url, _, edits)| (url, edits.into_iter().map(|(edit, _)| edit).collect()))
                .collect(),
        ),
    };
    let mut note = Vec::new();
    if !changes.dependents.is_empty() {
        note.push(format!(
            "Hydra computes the config names at {}. Check the files that they select.",
            listed(&changes.dependents)
        ));
    }
    if changes.has_more_launches {
        note.push(
            "The workspace has too many launches to check. Search for other uses of the files."
                .to_string(),
        );
    }
    let note = (!note.is_empty()).then(|| note.join(" "));
    Ok(Rename { edit, note })
}
