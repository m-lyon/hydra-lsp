//! The files of an installed package that lead to a `ConfigStore` call.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ruff_db::files::{File, directory_listing, system_path_to_file};
use ruff_db::system::{FileType, SystemPath, SystemPathBuf};

use super::config_store::{Action, Import, file_steps};
use super::inferred::mentions;
use crate::python::environment::PythonConfig;
use crate::python::modules::{ImportedModule, imported_module};

/// Hydra gives its own configs in another way, and hydrust does not read `hydra-zen`.
const NOT_READ: [&str; 3] = ["hydra", "hydra_zen", "omegaconf"];

/// They wait for the file system most of the time, so there can be more of them than CPUs.
const READ_THREADS: usize = 16;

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

/// Whether hydrust searches the package of the module with the dotted name `module`.
pub(super) fn is_read(module: &str) -> bool {
    let top = module.split('.').next();
    top.is_some_and(|top| !NOT_READ.contains(&top))
}

/// The installed package of the module with the dotted name `module`.
pub(super) fn installed_package(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    module: &str,
) -> Arc<InstalledPackage> {
    package_of(db, python, ImportedName::new(db, module.to_string()))
}

#[salsa::tracked(returns(clone))]
fn package_of<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    module: ImportedName<'db>,
) -> Arc<InstalledPackage> {
    if !is_read(module.name(db)) {
        return Arc::default();
    }
    let names: Vec<&str> = module.name(db).split('.').collect();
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
    read_ahead(db, root);
    let mut pending = VecDeque::from([root.to_path_buf()]);
    while let Some(directory) = pending.pop_front() {
        if directory_mentions_store(db, DirectoryPath::new(db, directory.clone())) {
            return true;
        }
        pending.extend(subdirectories(db, &directory));
    }
    false
}

/// Run [`directory_mentions_store`] on several threads for the directories of the package at
/// `root`, up to the first one that has the name. The caller finds the results in the cache.
fn read_ahead(db: &dyn ty_python_semantic::Db, root: &SystemPath) {
    let is_found = AtomicBool::new(false);
    let mut level = vec![root.to_path_buf()];
    while !level.is_empty() && !is_found.load(Ordering::Relaxed) {
        let next = AtomicUsize::new(0);
        let read = |db: Box<dyn ty_python_semantic::Db>| {
            let mut below = Vec::new();
            while !is_found.load(Ordering::Relaxed)
                && let Some(directory) = level.get(next.fetch_add(1, Ordering::Relaxed))
            {
                let key = DirectoryPath::new(&*db, directory.clone());
                if directory_mentions_store(&*db, key) {
                    is_found.store(true, Ordering::Relaxed);
                }
                below.extend(subdirectories(&*db, directory));
            }
            below
        };
        let below = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..level.len().min(READ_THREADS))
                .map(|_| {
                    let db = db.dyn_clone();
                    scope.spawn(|| read(db))
                })
                .collect();
            // A cancelled query unwinds, and the caller must see that.
            threads
                .into_iter()
                .flat_map(|thread| thread.join().unwrap_or_else(|panic| resume_unwind(panic)))
                .collect()
        });
        level = below;
    }
}

#[salsa::interned]
struct DirectoryPath {
    #[returns(ref)]
    path: SystemPathBuf,
}

/// Whether a Python file directly in `directory` contains the name `ConfigStore`.
#[salsa::tracked(returns(copy))]
fn directory_mentions_store<'db>(
    db: &'db dyn ty_python_semantic::Db,
    directory: DirectoryPath<'db>,
) -> bool {
    let directory = directory.path(db);
    let Ok(listing) = directory_listing(db, directory) else {
        return false;
    };
    listing
        .iter()
        .filter(|(name, file_type)| *file_type != FileType::Directory && name.ends_with(".py"))
        .any(|(name, _)| {
            system_path_to_file(db, directory.join(name))
                .is_ok_and(|file| mentions(db, file, "ConfigStore"))
        })
}

fn subdirectories(db: &dyn ruff_db::Db, directory: &SystemPath) -> Vec<SystemPathBuf> {
    let Ok(listing) = directory_listing(db, directory) else {
        return Vec::new();
    };
    listing
        .iter()
        .filter(|(name, file_type)| *file_type == FileType::Directory && *name != "__pycache__")
        .map(|(name, _)| directory.join(name))
        .collect()
}
