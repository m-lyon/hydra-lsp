//! The search path and the primary config of a launch.

use ruff_db::system::SystemPath;

use super::search_path::{ConfigFile, ResolvedSearchPath};
use crate::config::{Context, OpenDocuments, parent_group, searchpath_override};
use crate::launch_code::{Stored, launch_store};
use crate::python::environment::PythonConfig;

impl Context {
    /// Whether the search of the installed packages can find a config that this launch uses.
    pub(crate) fn can_change(&self, db: &dyn ty_python_semantic::Db, python: PythonConfig) -> bool {
        launch_store(db, python, &self.entry).can_change()
    }

    /// Resolve the search path of this launch.
    pub fn resolve(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
    ) -> ResolvedSearchPath {
        let store = launch_store(db, python, &self.entry);
        let declared = self
            .search_path
            .resolve(db, python, &self.base_directory)
            .with_version_base(self.version_base)
            .with_store(store.clone());
        let file = self.primary_file(db, open, &declared);
        let stored = match self.primary_config.as_deref() {
            Some(primary) if file.is_none() => declared.find_stored(primary),
            _ => None,
        };
        if file.is_none() && stored.is_none() {
            return declared;
        }
        let mut search_path = self.search_path.clone();
        if let Some(roots) = searchpath_override(&self.overrides) {
            search_path.extend(roots);
        } else {
            let parsed = file.map(|file| file.document.parsed(db));
            let tree = match (&parsed, &stored) {
                (Some(parsed), _) => parsed.result().ok().and_then(|parsed| parsed.tree.as_ref()),
                (None, Some(Stored::Config(stored))) => stored.tree.as_ref(),
                _ => None,
            };
            let Some(tree) = tree else {
                return declared;
            };
            search_path.extend_from_config(tree);
        }
        search_path
            .resolve(db, python, &self.base_directory)
            .with_version_base(self.version_base)
            .with_store(store)
    }

    /// Whether `other` gives the same config: it can start in other code that stores the same
    /// configs.
    pub(crate) fn is_same_launch(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        other: &Self,
    ) -> bool {
        let moved = Self {
            entry: self.entry.clone(),
            ..other.clone()
        };
        *self == moved
            && (self.entry == other.entry
                || launch_store(db, python, &self.entry).has_same_configs(&launch_store(
                    db,
                    python,
                    &other.entry,
                )))
    }

    /// Find the file of the primary config on `search_path`. Return `None` if this launch
    /// has no primary config, or if no root of `search_path` holds it.
    pub fn primary_file(
        &self,
        db: &dyn ruff_db::Db,
        open: &dyn OpenDocuments,
        search_path: &ResolvedSearchPath,
    ) -> Option<ConfigFile> {
        let primary = self.primary_config.as_deref()?;
        search_path.find_config(db, open, primary)
    }

    /// Find the config group of the file `path` in this launch. For the primary config,
    /// return the group of the primary config. For another file, return its directory
    /// from the first root that holds it. Return `None` if no root holds the file.
    pub fn group_of(
        &self,
        db: &dyn ruff_db::Db,
        open: &dyn OpenDocuments,
        search_path: &ResolvedSearchPath,
        path: &SystemPath,
    ) -> Option<String> {
        if let Some(primary) = &self.primary_config
            && self
                .primary_file(db, open, search_path)
                .is_some_and(|file| *file.path == *path)
        {
            return Some(parent_group(primary).to_string());
        }
        search_path.locate(path).map(|location| location.group)
    }
}
