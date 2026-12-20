//! Config composition: the search path Hydra looks for configs in, where the text of a
//! config comes from, and the resolution of defaults-list entries to config files.

mod composition;
mod defaults;
mod order;
mod search_path;
mod source;
mod tree;
mod value;
mod version_base;

pub use composition::{
    Cause, ComposeError, ComposeErrorKind, ComposedConfig, ComposedTarget, Composition, Inclusion,
    NotComposed, OverrideFix, compose,
};
pub use defaults::{Resolution, ResolvedDefault, resolve_default};
pub use search_path::{
    ConfigFile, ConfigLocation, ConfigSearchPath, ResolvedSearchPath, SearchPathRoot,
};
pub(crate) use source::same_path;
pub use source::{ConfigDocument, NoOpenDocuments, OpenDocuments, OpenSet};
pub use tree::{ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, ConfigId, Source};
pub use version_base::{VersionBase, YML_EXTENSION};

#[cfg(test)]
mod tests;

/// Fixtures for the tests of config composition and of the checks that use it.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    use ruff_db::system::{SystemPath, SystemPathBuf};

    use super::defaults::{Resolution, resolve_default};
    use super::search_path::ResolvedSearchPath;
    use super::source::NoOpenDocuments;
    use crate::database::HydraDatabase;
    use crate::python::test_support::{canonicalize, system_path, write_file};
    use crate::yaml::{DefaultsList, parse};

    /// A temporary directory to write config roots in.
    pub(crate) struct Fixture {
        _tmp: tempfile::TempDir,
        pub(crate) root: std::path::PathBuf,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let root = canonicalize(tmp.path());
            Self { _tmp: tmp, root }
        }

        /// Write `contents` at `path`, relative to the fixture.
        pub(crate) fn write(&self, path: &str, contents: &str) -> SystemPathBuf {
            let path = self.root.join(Path::new(path));
            write_file(&path, contents);
            system_path(&path)
        }

        pub(crate) fn path(&self, path: &str) -> SystemPathBuf {
            system_path(&self.root.join(Path::new(path)))
        }

        /// A search path of the directories `roots`, relative to the fixture.
        pub(crate) fn search_path(&self, roots: &[&str]) -> ResolvedSearchPath {
            ResolvedSearchPath::from_directories(roots.iter().map(|root| self.path(root)))
        }
    }

    pub(crate) fn defaults(content: &str) -> DefaultsList {
        parse(content).unwrap().defaults.expect("a defaults list")
    }

    /// What each config selected by the defaults list `content` resolves to, as
    /// `(config path, resolution)`. A found config is given by its path from the fixture.
    pub(crate) fn resolutions(
        fixture: &Fixture,
        db: &HydraDatabase,
        search_path: &ResolvedSearchPath,
        parent_group: &str,
        content: &str,
    ) -> Vec<(String, String)> {
        let fixture_root = fixture.path(".");
        defaults(content)
            .entries
            .iter()
            .flat_map(|entry| {
                resolve_default(db, search_path, &NoOpenDocuments, parent_group, entry)
            })
            .map(|resolved| {
                let resolution = match resolved.resolution {
                    Resolution::Found(file) => file
                        .path
                        .strip_prefix(SystemPath::absolute(".", &fixture_root))
                        .expect("under the fixture")
                        .as_str()
                        .replace('\\', "/"),
                    other => format!("{other:?}"),
                };
                (resolved.config_path, resolution)
            })
            .collect()
    }

    pub(crate) fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(path, resolution)| (path.to_string(), resolution.to_string()))
            .collect()
    }

    /// A config root with a primary config, two groups and a nested group.
    pub(crate) fn app_fixture() -> Fixture {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "");
        fixture.write("conf/base.yaml", "");
        fixture.write("conf/db/mysql.yaml", "");
        fixture.write("conf/db/postgres.yaml", "");
        fixture.write("conf/db/base.yaml", "");
        fixture.write("conf/db/engine/innodb.yaml", "");
        fixture.write("conf/server/apache.yaml", "");
        fixture.write("conf/shared/base.yaml", "");
        fixture
    }
}
