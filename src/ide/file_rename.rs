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
        let mut ends = BTreeMap::new();
        for text in new_texts {
            if ends
                .insert((text.range.start, text.range.end), &text.new)
                .is_some()
            {
                return error(format!("Two launches read `{shown}` in different ways"));
            }
        }
        let mut new_texts = new_texts.iter().filter(|it| it.old != it.new).peekable();
        if new_texts.peek().is_none() {
            continue;
        }
        if !is_own(db, python, path) {
            return error(format!("`{shown}` is not a file of the workspace"));
        }
        if open.unsaved.contains(path) {
            return error(format!("`{shown}` has changes that are not saved"));
        }
        let new_texts = new_texts.map(|text| Change {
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
    if !changes.references.is_empty() {
        note.push(format!(
            "The new override key of a group has a `.`, and an interpolation cannot read such a key. Change the interpolation at {} yourself.",
            listed(&changes.references)
        ));
    }
    if !changes.packages.is_empty() {
        note.push(format!(
            "The package of the primary config changes with its group: {}. To keep the package, add a `# @package` header with the old group, or with `_global_` if it had no group.",
            listed(&changes.packages)
        ));
    }
    if !changes.patterns.is_empty() {
        note.push(format!(
            "A config directory moves to a path that does not match {}.",
            listed(&changes.patterns)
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use salsa::Setter;

    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::config::OpenSet;
    use crate::python::test_support::{write_file, write_venv};

    #[cfg(unix)]
    #[test]
    fn a_module_follows_in_a_workspace_that_is_a_link() {
        let fixture = Fixture::new();
        let site_packages = write_venv(&fixture.root.join("real/.venv"), "3.12");
        let source = fixture.path("real/src");
        write_file(&site_packages.join("editable.pth"), source.as_str());
        fixture.write("real/src/app/layers.py", "");
        fixture.write("real/scripts/models.py", "");
        fixture.write(
            "real/conf/config.yaml",
            "a:\n  _target_: app.layers.Layer\nb:\n  _target_: scripts.models.Net\n",
        );
        std::os::unix::fs::symlink(fixture.root.join("real"), fixture.root.join("link")).unwrap();
        let mut db = HydraDatabase::new(&fixture.path("link"));
        let venv = fixture.path("link/.venv");
        let python = PythonConfig::frozen(&db, fixture.path("link"), Some(venv));
        db.set_python_config(python);
        for (old, new, expected) in [
            ("src/app/layers.py", "src/app/core.py", "app.core"),
            ("scripts/models.py", "src/app/models.py", "app.models"),
            ("src/app/layers.py", "scripts/layers.py", "scripts.layers"),
        ] {
            let path = |path: &str| fixture.path(&format!("link/{path}"));
            let moves = Moves::new([(path(old), path(new))]);
            let configs = OpenSet::new(&db, []);
            let open = OpenFiles {
                configs: &configs,
                unsaved: &BTreeSet::new(),
            };
            let found = file_rename(&db, python, open, &moves, ClientEdits::default()).unwrap();
            let edits = found.edit.changes.unwrap();
            let texts: Vec<_> = edits
                .values()
                .flatten()
                .map(|edit| &edit.new_text)
                .collect();
            assert_eq!(texts, [expected], "{old} {new}");
        }
    }

    #[test]
    fn a_move_waits_for_the_search_of_the_packages_that_a_launch_needs() {
        for (entry, waits) in [("  - extra\n", true), ("", false)] {
            let fixture = Fixture::new();
            let site_packages = write_venv(&fixture.root.join(".venv"), "3.12");
            write_file(&site_packages.join("lib.py"), "");
            fixture.write(
                "app.py",
                "import hydra\nimport lib\n\n@hydra.main(config_path='conf', config_name='config', version_base=None)\ndef main(cfg): ...\n",
            );
            let config = format!("defaults:\n  - db: mysql\n{entry}  - _self_\n");
            fixture.write("conf/config.yaml", &config);
            fixture.write("conf/db/mysql.yaml", "a: 1\n");
            let mut db = HydraDatabase::new(&fixture.path("."));
            let python = PythonConfig::frozen(&db, fixture.path("."), Some(fixture.path(".venv")));
            db.set_python_config(python);
            let (old, new) = ("conf/db/mysql.yaml", "conf/db/maria.yaml");
            let moves = Moves::new([(fixture.path(old), fixture.path(new))]);
            let mut is_changed = |is_searching: bool| {
                python.set_is_searching_packages(&mut db).to(is_searching);
                let configs = OpenSet::new(&db, []);
                let open = OpenFiles {
                    configs: &configs,
                    unsaved: &BTreeSet::new(),
                };
                let found = file_rename(&db, python, open, &moves, ClientEdits::default());
                found.is_ok_and(|found| found.edit.changes.is_some_and(|it| !it.is_empty()))
            };
            assert_eq!(is_changed(true), !waits, "{entry:?}");
            assert!(is_changed(false), "{entry:?}");
        }
    }
}
