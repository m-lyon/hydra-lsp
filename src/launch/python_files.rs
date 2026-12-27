//! The Python files and the config files of the workspace.

use std::collections::VecDeque;
use std::sync::Arc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ruff_db::files::{File, directory_listing, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{FileType, SystemPath, SystemPathBuf};

use crate::config::{CONFIG_EXTENSION, YML_EXTENSION};
use crate::python::environment::PythonConfig;

/// The scan stops here, for a workspace root such as a home directory.
const MAX_DIRECTORIES: usize = 10_000;

const SKIPPED_DIRECTORIES: [&str; 3] = ["__pycache__", "node_modules", "site-packages"];

#[salsa::tracked(returns(clone))]
pub(crate) fn python_files(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<Vec<File>> {
    Arc::new(workspace_files(db, python, |name| name.ends_with(".py")))
}

#[salsa::tracked(returns(clone))]
pub(crate) fn stub_files(db: &dyn ty_python_semantic::Db, python: PythonConfig) -> Arc<Vec<File>> {
    Arc::new(workspace_files(db, python, |name| name.ends_with(".pyi")))
}

#[salsa::tracked(returns(clone))]
pub(crate) fn yaml_files(db: &dyn ty_python_semantic::Db, python: PythonConfig) -> Arc<Vec<File>> {
    Arc::new(workspace_files(db, python, |name| {
        name.ends_with(CONFIG_EXTENSION) || name.ends_with(YML_EXTENSION)
    }))
}

/// The files under the workspace root whose names `is_wanted` accepts, closest first. Hidden and
/// ignored directories, virtual environments and symlinks are skipped.
fn workspace_files(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    is_wanted: fn(&str) -> bool,
) -> Vec<File> {
    let mut files = Vec::new();
    let mut pending: VecDeque<(SystemPathBuf, Vec<Arc<Gitignore>>)> =
        VecDeque::from([(python.workspace_root(db).clone(), Vec::new())]);
    let mut visited = 0;
    while let Some((directory, mut ignores)) = pending.pop_front() {
        let Ok(listing) = directory_listing(db, &directory) else {
            continue;
        };
        if ["pyvenv.cfg", "conda-meta"]
            .iter()
            .any(|marker| listing.file_type(marker).is_some())
        {
            continue;
        }
        visited += 1;
        if visited > MAX_DIRECTORIES {
            tracing::warn!(
                "Stopped the search of the workspace after {MAX_DIRECTORIES} directories"
            );
            break;
        }
        ignores.extend(gitignore_in(db, &directory).map(Arc::new));
        for (name, file_type) in listing.iter() {
            let path = directory.join(name);
            let is_directory = file_type == FileType::Directory;
            let wanted = match file_type {
                FileType::Directory => {
                    !name.starts_with('.') && !SKIPPED_DIRECTORIES.contains(&name)
                }
                FileType::File => is_wanted(name),
                FileType::Symlink => false,
            };
            if !wanted || is_ignored(&ignores, &path, is_directory) {
                continue;
            }
            if is_directory {
                pending.push_back((path, ignores.clone()));
            } else if let Ok(file) = system_path_to_file(db, &path) {
                files.push(file);
            }
        }
    }
    files
}

fn gitignore_in(db: &dyn ruff_db::Db, directory: &SystemPath) -> Option<Gitignore> {
    let file = system_path_to_file(db, directory.join(".gitignore")).ok()?;
    let mut builder = GitignoreBuilder::new(directory.as_std_path());
    for line in source_text(db, file).as_str().lines() {
        // A line that is not a valid glob ignores nothing.
        let _ = builder.add_line(None, line);
    }
    builder.build().ok()
}

fn is_ignored(ignores: &[Arc<Gitignore>], path: &SystemPath, is_directory: bool) -> bool {
    ignores
        .iter()
        .rev()
        .map(|ignore| ignore.matched(path.as_std_path(), is_directory))
        .find(|found| !found.is_none())
        .is_some_and(|found| matches!(found, Match::Ignore(_)))
}

/// Whether the Python file `file` contains `text`.
pub(super) fn mentions(db: &dyn ruff_db::Db, file: File, text: &str) -> bool {
    // `source_text` would keep the text of every Python file in memory.
    let _ = file.revision(db);
    file.path(db).as_system_path().is_some_and(|path| {
        db.system()
            .read_to_string(path)
            .is_ok_and(|content| content.contains(text))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;

    #[test]
    fn hidden_ignored_and_environment_directories_are_not_scanned() {
        let fixture = Fixture::new();
        fixture.write(".gitignore", "/build\n*_generated.py\n");
        fixture.write("env/pyvenv.cfg", "");
        fixture.write("src/.gitignore", "!kept_generated.py\n");
        for path in [
            "build/a.py",
            "env/b.py",
            ".hidden/c.py",
            "node_modules/d.py",
            "src/e_generated.py",
            "src/kept_generated.py",
            "tests/f.py",
        ] {
            fixture.write(path, "");
        }
        let (db, python) = fixture.env();
        let found: Vec<SystemPathBuf> = python_files(&db, python)
            .iter()
            .map(|file| file.path(&db).as_system_path().unwrap().to_path_buf())
            .collect();
        assert_eq!(
            found,
            ["src/kept_generated.py", "tests/f.py"].map(|path| fixture.path(path))
        );
    }
}
