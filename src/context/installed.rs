//! The files of an installed package that lead to a `ConfigStore` call.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ruff_db::files::{File, directory_listing, system_path_to_file};
use ruff_db::system::{FileType, SystemPath, SystemPathBuf};

use super::config_store::{Action, Import, file_steps};
use super::inferred::mentions;
use crate::python::environment::PythonConfig;
use crate::python::modules::{ImportedModule, imported_module};

/// Hydra gives its own configs in another way, and hydrust does not read `hydra-zen`.
const NOT_READ: [&str; 3] = ["hydra", "hydra_zen", "omegaconf"];

/// The part of an installed package that one import runs.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct InstalledPackage {
    /// The directory that has the package.
    directory: SystemPathBuf,
    /// The package, without the packages that share its first name, such as `google`.
    root: SystemPathBuf,
    /// The files that store a config, or that import such a file of the package.
    files: HashSet<File>,
}

impl InstalledPackage {
    pub(super) fn can_store(&self, file: File) -> bool {
        self.files.contains(&file)
    }

    /// The files of the package that `import` runs in its file `importer`.
    pub(super) fn files_of(
        &self,
        db: &dyn ruff_db::Db,
        import: &Import,
        importer: &SystemPath,
    ) -> Vec<File> {
        let mut files = import.files_from(db, importer, &self.directory);
        files.retain(|file| {
            let path = file.path(db).as_system_path();
            path.is_some_and(|path| path.starts_with(&self.root))
        });
        files
    }
}

#[salsa::interned]
struct ImportedName {
    #[returns(ref)]
    name: String,
}

/// The installed package of the module with the dotted name `names`.
pub(super) fn installed_package(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    names: &[&str],
) -> Arc<InstalledPackage> {
    package_of(db, python, ImportedName::new(db, names.join(".")))
}

#[salsa::tracked(returns(clone))]
fn package_of<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    module: ImportedName<'db>,
) -> Arc<InstalledPackage> {
    let names: Vec<&str> = module.name(db).split('.').collect();
    if NOT_READ.contains(&names[0]) {
        return Arc::default();
    }
    let modules: Vec<(usize, File)> = (1..=names.len())
        .filter_map(
            |count| match imported_module(db, python, &names[..count].join("."), None)? {
                ImportedModule::Installed(file) => Some((count, file)),
                _ => None,
            },
        )
        .collect();
    let Some((count, first)) = modules.first().copied() else {
        return Arc::default();
    };
    let Some(path) = first.path(db).as_system_path() else {
        return Arc::default();
    };
    if !package_mentions_store(db, first) {
        return Arc::default();
    }
    let root = package_directory(path).unwrap_or(path);
    let Some(directory) = root.ancestors().nth(count) else {
        return Arc::default();
    };
    let mut package = InstalledPackage {
        directory: directory.to_path_buf(),
        root: root.to_path_buf(),
        files: HashSet::new(),
    };

    let mut importers: HashMap<File, Vec<File>> = HashMap::new();
    let mut storing = Vec::new();
    let mut pending: Vec<File> = modules.into_iter().map(|(_, file)| file).collect();
    let mut seen: HashSet<File> = pending.iter().copied().collect();
    while let Some(file) = pending.pop() {
        let Some(path) = file.path(db).as_system_path() else {
            continue;
        };
        for step in file_steps(db, python, file).iter() {
            match &step.action {
                _ if step.is_script_only => {}
                Action::Import(import) => {
                    for imported in package.files_of(db, import, path) {
                        importers.entry(imported).or_default().push(file);
                        if seen.insert(imported) {
                            pending.push(imported);
                        }
                    }
                }
                Action::Store { .. } | Action::UnreadStore(_) => storing.push(file),
            }
        }
    }
    while let Some(file) = storing.pop() {
        if package.files.insert(file) {
            storing.extend(importers.get(&file).into_iter().flatten());
        }
    }
    Arc::new(package)
}

/// The directory of a package whose `__init__.py` is `path`.
fn package_directory(path: &SystemPath) -> Option<&SystemPath> {
    (path.file_name() == Some("__init__.py"))
        .then(|| path.parent())
        .flatten()
}

/// Whether a Python file of the package or the module `file` contains the name `ConfigStore`.
#[salsa::tracked(returns(copy))]
fn package_mentions_store(db: &dyn ty_python_semantic::Db, file: File) -> bool {
    let Some(root) = file.path(db).as_system_path().and_then(package_directory) else {
        return mentions(db, file, "ConfigStore");
    };
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(listing) = directory_listing(db, &directory) else {
            continue;
        };
        for (name, file_type) in listing.iter() {
            let path = directory.join(name);
            if file_type == FileType::Directory {
                if name != "__pycache__" {
                    pending.push(path);
                }
            } else if name.ends_with(".py")
                && system_path_to_file(db, &path)
                    .is_ok_and(|file| mentions(db, file, "ConfigStore"))
            {
                return true;
            }
        }
    }
    false
}
