//! The config search path: the ordered roots Hydra looks for configs in, and the lookup of
//! a config or a config group in them.

use std::sync::Arc;

use ruff_db::files::{FileError, system_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::Range;

use super::source::{ConfigDocument, OpenDocuments};
use super::tree::Source;
use super::unknown::UnknownKind;
use super::value::parse_value;
use super::version_base::VersionBase;
use crate::context::config_store::{ConfigStore, Stored};
use crate::context::{CONFIG_EXTENSION, Override, OverrideKind};
use crate::python::environment::PythonConfig;
use crate::python::modules::module_file_for_config;
use crate::yaml::ConfigNode;

/// One root of a config search path, as it is declared.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SearchPathRoot {
    /// A directory, from `file://` or a plain path. It can be relative.
    Directory(SystemPathBuf),
    /// A Python package, from `pkg://`: `a.b.c`, or `a.b/dir` for a directory in a package.
    Package(String),
    /// A root hydrust cannot read: another scheme such as `structured://`, or an
    /// interpolation.
    Unsupported(String),
}

impl SearchPathRoot {
    /// Read a root as Hydra writes it: `pkg://a.b.c`, `file://dir`, or a plain path.
    pub fn parse(text: &str) -> Self {
        if text.contains("${") {
            return Self::Unsupported(text.to_string());
        }
        match text.split_once("://") {
            None => Self::Directory(SystemPathBuf::from(text)),
            Some(("file", path)) => Self::Directory(SystemPathBuf::from(path)),
            Some(("pkg", package)) => Self::Package(package.to_string()),
            Some(_) => Self::Unsupported(text.to_string()),
        }
    }

    /// The directory of this root. A relative directory starts at `base`. `None` for a
    /// package the module resolver does not find, and for an unsupported root.
    fn directory(
        &self,
        db: &dyn ty_module_resolver::Db,
        python: PythonConfig,
        base: &SystemPath,
    ) -> Option<SystemPathBuf> {
        match self {
            Self::Directory(path) => Some(SystemPath::absolute(path, base)),
            Self::Package(package) => package_directory(db, python, package),
            Self::Unsupported(_) => None,
        }
    }
}

fn package_directory(
    db: &dyn ty_module_resolver::Db,
    python: PythonConfig,
    package: &str,
) -> Option<SystemPathBuf> {
    let package = package.trim_matches('/');
    let (module, subdirectory) = match package.split_once('/') {
        Some((module, subdirectory)) => (module, Some(subdirectory)),
        None => (package, None),
    };
    let init = module_file_for_config(db, python, module)?;
    let init = init.path(db).as_system_path()?;
    // A module that is one file has no directory to hold configs.
    if init.file_stem() != Some("__init__") {
        return None;
    }
    let directory = init.parent()?;
    Some(match subdirectory {
        Some(subdirectory) => SystemPath::absolute(subdirectory, directory),
        None => directory.to_path_buf(),
    })
}

/// The roots of the `hydra.searchpath` key of the config `tree`, in order.
pub fn hydra_searchpath(tree: &ConfigNode) -> Vec<SearchPathRoot> {
    let Some(items) = tree
        .get_path(&["hydra", "searchpath"])
        .and_then(ConfigNode::items)
    else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| match item.scalar() {
            Some(scalar) => SearchPathRoot::parse(&scalar.text),
            None => SearchPathRoot::Unsupported(String::new()),
        })
        .collect()
}

/// The roots of the `hydra.searchpath=[...]` override, which Hydra uses in place of the key
/// in the primary config. Hydra reads the first one, and only with no `+` or `++`. `None`
/// when there is no such override, or when it is `null`.
pub(crate) fn searchpath_override(overrides: &[Override]) -> Option<Vec<SearchPathRoot>> {
    let (index, item) = overrides.iter().enumerate().find(|(_, item)| {
        item.kind == OverrideKind::Change
            && item.package.is_none()
            && item.key == "hydra.searchpath"
    })?;
    let text = item.value.as_deref()?;
    let value = parse_value(text, Source::Override(index));
    if value.is_null() {
        return None;
    }
    let Some(items) = value.items() else {
        return Some(vec![SearchPathRoot::Unsupported(text.to_string())]);
    };
    Some(
        items
            .iter()
            .map(|item| match item.scalar() {
                Some(scalar) => SearchPathRoot::parse(&scalar.text),
                None => SearchPathRoot::Unsupported(text.to_string()),
            })
            .collect(),
    )
}

/// A config search path as it is declared: an ordered list of roots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ConfigSearchPath {
    roots: Vec<SearchPathRoot>,
}

impl ConfigSearchPath {
    pub fn new(roots: Vec<SearchPathRoot>) -> Self {
        Self { roots }
    }

    pub fn roots(&self) -> &[SearchPathRoot] {
        &self.roots
    }

    pub fn push(&mut self, root: SearchPathRoot) {
        self.roots.push(root);
    }

    pub fn extend(&mut self, roots: Vec<SearchPathRoot>) {
        self.roots.extend(roots);
    }

    /// Append the roots of the `hydra.searchpath` key of the primary config `tree`.
    pub fn extend_from_config(&mut self, tree: &ConfigNode) {
        self.roots.extend(hydra_searchpath(tree));
    }

    /// Find the directory of each root. A relative directory starts at `base`; a package is
    /// found by the module resolver of `python`.
    pub fn resolve(
        &self,
        db: &dyn ty_module_resolver::Db,
        python: PythonConfig,
        base: &SystemPath,
    ) -> ResolvedSearchPath {
        let directories: Vec<_> = self
            .roots
            .iter()
            .map(|root| root.directory(db, python, base))
            .collect();
        let unknown_roots = self
            .roots
            .iter()
            .zip(&directories)
            .filter(|(_, directory)| directory.is_none())
            .map(|(root, _)| match root {
                SearchPathRoot::Package(package) => UnknownKind::RootNotFound {
                    root: format!("pkg://{package}"),
                },
                SearchPathRoot::Unsupported(text) => {
                    UnknownKind::UnreadableRoot { root: text.clone() }
                }
                SearchPathRoot::Directory(path) => UnknownKind::RootNotFound {
                    root: path.to_string(),
                },
            })
            .collect();
        ResolvedSearchPath {
            directories,
            unknown_roots,
            version_base: VersionBase::default(),
            store: Arc::default(),
        }
    }
}

/// A config search path with the directory of each root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSearchPath {
    /// One per root, in order. `None` for a root whose directory is unknown.
    directories: Vec<Option<SystemPathBuf>>,
    /// Why each unknown directory is not known.
    unknown_roots: Vec<UnknownKind>,
    /// Which extensions Hydra keeps on a config name.
    version_base: VersionBase,
    /// Hydra looks here after it looks in the roots.
    store: Arc<ConfigStore>,
}

/// Where a config is on a search path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLocation {
    /// The index of the root that holds the config.
    pub root: usize,
    /// The group of the config: its directory from the root, with `/` separators. Empty for
    /// a config at the root.
    pub group: String,
    /// The name of the config: its file name with no `.yaml`.
    pub name: String,
}

/// A config found on a search path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFile {
    pub path: SystemPathBuf,
    /// The index of the root that holds the config.
    pub root: usize,
    pub document: ConfigDocument,
}

impl ResolvedSearchPath {
    /// A search path of directories, which must be absolute.
    pub fn from_directories(directories: impl IntoIterator<Item = SystemPathBuf>) -> Self {
        Self {
            directories: directories.into_iter().map(Some).collect(),
            unknown_roots: Vec::new(),
            version_base: VersionBase::default(),
            store: Arc::default(),
        }
    }

    /// This search path, for a launch with `version_base`.
    #[must_use]
    pub fn with_version_base(mut self, version_base: VersionBase) -> Self {
        self.version_base = version_base;
        self
    }

    /// This search path, with the configs of `store`.
    #[must_use]
    pub(crate) fn with_store(mut self, store: Arc<ConfigStore>) -> Self {
        self.store = store;
        self
    }

    pub(crate) fn store(&self) -> &ConfigStore {
        &self.store
    }

    /// What `ConfigStore` has at `config_path`. If a root has a file there too, Hydra merges the
    /// file onto it.
    pub(crate) fn find_stored(&self, config_path: &str) -> Option<Stored> {
        self.store.find(config_path)
    }

    /// Where the call that stores the config `config_path` is, if hydrust knows it.
    pub fn stored_at(&self, config_path: &str) -> Option<(SystemPathBuf, Range)> {
        let location = match self.find_stored(config_path)? {
            Stored::Config(config) => config.call.location.clone(),
            Stored::Several(configs) | Stored::NotImported { configs, .. } => {
                configs.last()?.call.location.clone()
            }
            Stored::Possible(call) => call.location,
        };
        Some((location.path, location.range))
    }

    pub fn version_base(&self) -> VersionBase {
        self.version_base
    }

    /// The directory of each root, in order. `None` for a root whose directory is unknown.
    pub fn directories(&self) -> &[Option<SystemPathBuf>] {
        &self.directories
    }

    /// Whether the directory of every root is known. When it is not, a config that is not
    /// found can still be in the unknown root.
    pub fn is_complete(&self) -> bool {
        self.unknown_roots.is_empty()
    }

    pub(super) fn unknown_roots(&self) -> &[UnknownKind] {
        &self.unknown_roots
    }

    fn known_directories(&self) -> impl Iterator<Item = (usize, &SystemPath)> {
        self.directories
            .iter()
            .enumerate()
            .filter_map(|(root, directory)| Some((root, directory.as_deref()?)))
    }

    /// The config at `config_path`, a path from the root with `/` separators, such as
    /// `db/mysql`. The first root that has it wins. `.yaml` is added unless it is there,
    /// or unless `.yml` is there and the `version_base` of the launch keeps it.
    ///
    /// Existence is read through `ruff_db` files, so a salsa query that calls this runs
    /// again after `File::sync_path` reports that the file was created or deleted.
    pub fn find_config(
        &self,
        db: &dyn ruff_db::Db,
        open: &dyn OpenDocuments,
        config_path: &str,
    ) -> Option<ConfigFile> {
        let file_name = self.version_base.file_name(config_path);
        self.known_directories().find_map(|(root, directory)| {
            let path = SystemPath::absolute(&*file_name, directory);
            let document = match open.open_document(&path) {
                Some(doc) => ConfigDocument::Open(doc),
                None => ConfigDocument::Disk(system_path_to_file(db, &path).ok()?),
            };
            Some(ConfigFile {
                path,
                root,
                document,
            })
        })
    }

    /// Whether a root has a directory for the group `group_path`, such as `db` or
    /// `server/apache`, or `ConfigStore` has a config in it. The empty group is the root itself.
    pub fn has_group(&self, db: &dyn ruff_db::Db, group_path: &str) -> bool {
        self.store.has_group(group_path)
            || self.known_directories().any(|(_, directory)| {
                let path = SystemPath::absolute(group_path, directory);
                matches!(system_path_to_file(db, path), Err(FileError::IsADirectory))
            })
    }

    /// Where the config file `path` is on this search path: under the first root that
    /// contains it.
    pub fn locate(&self, path: &SystemPath) -> Option<ConfigLocation> {
        self.known_directories().find_map(|(root, directory)| {
            let relative = path.strip_prefix(directory).ok()?;
            let file_name = relative.file_name()?;
            let group: Vec<&str> = relative
                .parent()
                .into_iter()
                .flat_map(SystemPath::components)
                .map(|component| component.as_str())
                .collect();
            Some(ConfigLocation {
                root,
                group: group.join("/"),
                name: file_name
                    .strip_suffix(CONFIG_EXTENSION)
                    .unwrap_or(file_name)
                    .to_string(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use ruff_db::files::File;

    use super::*;
    use crate::compose::source::NoOpenDocuments;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::test_db;
    use crate::yaml::document::Document;
    use crate::yaml::parse;

    fn tree(content: &str) -> ConfigNode {
        parse(content).unwrap().tree.unwrap()
    }

    #[test]
    fn parses_each_root_form() {
        assert_eq!(
            SearchPathRoot::parse("pkg://my_app.conf"),
            SearchPathRoot::Package("my_app.conf".to_string())
        );
        assert_eq!(
            SearchPathRoot::parse("file:///abs/conf"),
            SearchPathRoot::Directory("/abs/conf".into())
        );
        assert_eq!(
            SearchPathRoot::parse("file://relative/conf"),
            SearchPathRoot::Directory("relative/conf".into())
        );
        assert_eq!(
            SearchPathRoot::parse("../conf"),
            SearchPathRoot::Directory("../conf".into())
        );
        assert_eq!(
            SearchPathRoot::parse("structured://"),
            SearchPathRoot::Unsupported("structured://".to_string())
        );
        assert_eq!(
            SearchPathRoot::parse("${oc.env:CONF_DIR}"),
            SearchPathRoot::Unsupported("${oc.env:CONF_DIR}".to_string())
        );
    }

    #[test]
    fn reads_hydra_searchpath_in_order() {
        let config = tree(
            "defaults:\n  - base\nhydra:\n  searchpath:\n    - pkg://shared.conf\n    - file://extra\n    - /abs/dir\n",
        );
        let expected = [
            SearchPathRoot::Package("shared.conf".to_string()),
            SearchPathRoot::Directory("extra".into()),
            SearchPathRoot::Directory("/abs/dir".into()),
        ];
        assert_eq!(hydra_searchpath(&config), expected);

        let mut search_path = ConfigSearchPath::new(vec![SearchPathRoot::parse("conf")]);
        search_path.extend_from_config(&config);
        assert_eq!(search_path.roots()[0], SearchPathRoot::parse("conf"));
        assert_eq!(search_path.roots()[1..], expected);
    }

    #[test]
    fn a_config_without_hydra_searchpath_adds_no_root() {
        for content in [
            "a: 1\n",
            "hydra:\n  job:\n    name: x\n",
            "hydra:\n  searchpath: pkg://not.a.list\n",
            "nested:\n  hydra:\n    searchpath: [conf]\n",
        ] {
            assert_eq!(hydra_searchpath(&tree(content)), [], "{content:?}");
        }
    }

    #[test]
    fn reads_the_first_hydra_searchpath_override() {
        let read = |texts: &[&str]| {
            let overrides: Vec<Override> = texts
                .iter()
                .map(|text| Override::parse(text).unwrap())
                .collect();
            searchpath_override(&overrides)
        };
        assert_eq!(
            read(&[
                "db=mysql",
                "hydra.searchpath=[file://extra, 'pkg://shared.conf']",
                "hydra.searchpath=[other]",
            ]),
            Some(vec![
                SearchPathRoot::Directory("extra".into()),
                SearchPathRoot::Package("shared.conf".to_string()),
            ])
        );
        assert_eq!(read(&["hydra.searchpath=[]"]), Some(Vec::new()));
        assert_eq!(
            read(&["hydra.searchpath=file://extra"]),
            Some(vec![SearchPathRoot::Unsupported(
                "file://extra".to_string()
            )])
        );
        for text in [
            "db=mysql",
            "hydra.searchpath=null",
            "+hydra.searchpath=[extra]",
            "~hydra.searchpath",
        ] {
            assert_eq!(read(&[text]), None, "{text}");
        }
    }

    #[test]
    fn resolves_directory_roots_from_the_base() {
        let fixture = Fixture::new();
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let search_path = ConfigSearchPath::new(vec![
            SearchPathRoot::parse("conf"),
            SearchPathRoot::parse("file://../outside/./conf"),
            SearchPathRoot::parse("/abs/conf"),
            SearchPathRoot::parse("structured://"),
        ]);

        let resolved = search_path.resolve(&db, python, &fixture.path("app"));

        assert_eq!(
            resolved.directories(),
            [
                Some(fixture.path("app/conf")),
                Some(fixture.path("outside/conf")),
                Some("/abs/conf".into()),
                None,
            ]
        );
        assert!(!resolved.is_complete());
    }

    #[test]
    fn resolves_a_package_root_through_the_module_resolver() {
        let fixture = Fixture::new();
        fixture.write("workspace/my_app/__init__.py", "");
        fixture.write("workspace/my_app/conf/__init__.py", "");
        fixture.write("workspace/my_app/conf/db/mysql.yaml", "port: 3306\n");
        fixture.write("workspace/my_app/data/db/sqlite.yaml", "file: db\n");
        fixture.write("workspace/single.py", "");
        let db = test_db();
        let python = PythonConfig::frozen(
            &db,
            fixture.path("workspace"),
            Some("/nonexistent/python".into()),
        );
        let search_path = ConfigSearchPath::new(vec![
            SearchPathRoot::parse("pkg://my_app.conf"),
            SearchPathRoot::parse("pkg://my_app/data"),
            SearchPathRoot::parse("pkg://not_installed.conf"),
            SearchPathRoot::parse("pkg://single"),
        ]);

        let resolved = search_path.resolve(&db, python, &fixture.path("workspace"));

        assert_eq!(
            resolved.directories(),
            [
                Some(fixture.path("workspace/my_app/conf")),
                Some(fixture.path("workspace/my_app/data")),
                None,
                None,
            ]
        );
        let found = resolved
            .find_config(&db, &NoOpenDocuments, "db/mysql")
            .expect("found in the package");
        assert_eq!(
            found.path,
            fixture.path("workspace/my_app/conf/db/mysql.yaml")
        );
        assert_eq!(
            resolved
                .find_config(&db, &NoOpenDocuments, "db/sqlite")
                .map(|file| file.root),
            Some(1)
        );
    }

    #[test]
    fn the_first_root_that_has_the_config_wins() {
        let fixture = Fixture::new();
        fixture.write("first/db/mysql.yaml", "port: 1\n");
        fixture.write("second/db/mysql.yaml", "port: 2\n");
        fixture.write("second/db/postgres.yaml", "port: 3\n");
        let db = test_db();
        let search_path = fixture.search_path(&["first", "second"]);

        let mysql = search_path
            .find_config(&db, &NoOpenDocuments, "db/mysql")
            .unwrap();
        assert_eq!(
            (mysql.root, &mysql.path),
            (0, &fixture.path("first/db/mysql.yaml"))
        );

        let postgres = search_path
            .find_config(&db, &NoOpenDocuments, "db/postgres")
            .unwrap();
        assert_eq!(postgres.root, 1);

        let reversed = fixture.search_path(&["second", "first"]);
        let mysql = reversed
            .find_config(&db, &NoOpenDocuments, "db/mysql")
            .unwrap();
        assert_eq!(mysql.path, fixture.path("second/db/mysql.yaml"));

        assert_eq!(
            search_path.find_config(&db, &NoOpenDocuments, "db/oracle"),
            None
        );
    }

    #[test]
    fn the_yaml_extension_is_added_once() {
        let fixture = Fixture::new();
        fixture.write("conf/base.yaml", "a: 1\n");
        fixture.write("conf/db/mysql", "not a config\n");
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);

        for config_path in ["base", "base.yaml"] {
            let found = search_path.find_config(&db, &NoOpenDocuments, config_path);
            assert_eq!(
                found.map(|file| file.path),
                Some(fixture.path("conf/base.yaml")),
                "{config_path}"
            );
        }
        assert_eq!(
            search_path.find_config(&db, &NoOpenDocuments, "db/mysql"),
            None
        );
        // A directory is not a config.
        assert_eq!(search_path.find_config(&db, &NoOpenDocuments, "db"), None);
    }

    #[test]
    fn a_yml_name_is_found_only_below_version_base_1_2() {
        let fixture = Fixture::new();
        fixture.write("conf/model/resnet.yml", "depth: 50\n");
        fixture.write("conf/model/vit.yaml", "depth: 12\n");
        fixture.write("conf/model/both.yml", "a: 1\n");
        fixture.write("conf/model/both.yml.yaml", "a: 2\n");
        let db = test_db();
        let find = |version_base: VersionBase, config_path: &str| {
            fixture
                .search_path(&["conf"])
                .with_version_base(version_base)
                .find_config(&db, &NoOpenDocuments, config_path)
                .map(|file| file.path)
        };

        for version_base in [VersionBase::Unknown, VersionBase::Compat] {
            assert_eq!(
                find(version_base, "model/resnet.yml"),
                Some(fixture.path("conf/model/resnet.yml")),
                "{version_base:?}"
            );
            assert_eq!(
                find(version_base, "model/both.yml"),
                Some(fixture.path("conf/model/both.yml")),
                "{version_base:?}"
            );
        }
        assert_eq!(find(VersionBase::Current, "model/resnet.yml"), None);
        assert_eq!(
            find(VersionBase::Current, "model/both.yml"),
            Some(fixture.path("conf/model/both.yml.yaml"))
        );
        for version_base in [
            VersionBase::Unknown,
            VersionBase::Compat,
            VersionBase::Current,
        ] {
            // A bare name is always `.yaml`.
            assert_eq!(find(version_base, "model/resnet"), None, "{version_base:?}");
            assert_eq!(
                find(version_base, "model/vit"),
                Some(fixture.path("conf/model/vit.yaml")),
                "{version_base:?}"
            );
        }
    }

    #[test]
    fn a_path_can_leave_the_root() {
        let fixture = Fixture::new();
        fixture.write("shared/base.yaml", "a: 1\n");
        fixture.write("conf/config.yaml", "b: 2\n");
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);

        let found = search_path.find_config(&db, &NoOpenDocuments, "../shared/base");
        assert_eq!(
            found.map(|file| file.path),
            Some(fixture.path("shared/base.yaml"))
        );
    }

    #[test]
    fn a_group_is_a_directory_in_any_root() {
        let fixture = Fixture::new();
        fixture.write("first/db/mysql.yaml", "");
        fixture.write("second/server/apache/site.yaml", "");
        fixture.write("second/file.yaml", "");
        let db = test_db();
        let search_path = fixture.search_path(&["first", "second"]);

        assert!(search_path.has_group(&db, "db"));
        assert!(search_path.has_group(&db, "server/apache"));
        assert!(search_path.has_group(&db, ""));
        assert!(!search_path.has_group(&db, "model"));
        assert!(!search_path.has_group(&db, "file.yaml"));
    }

    #[test]
    fn a_disk_config_is_read_through_the_database() {
        let fixture = Fixture::new();
        let path = fixture.write("conf/db/mysql.yaml", "port: 3306\n");
        let mut db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let port = |db: &crate::database::HydraDatabase| {
            let found = search_path.find_config(db, &NoOpenDocuments, "db/mysql")?;
            let parsed = found.document.parsed(db);
            let tree = parsed.result().unwrap().tree.clone()?;
            Some(tree.get("port")?.scalar()?.text.clone())
        };

        assert_eq!(port(&db), Some("3306".to_string()));

        fixture.write("conf/db/mysql.yaml", "port: 3307\n");
        assert_eq!(port(&db), Some("3306".to_string()), "not synced yet");
        File::sync_path(&mut db, &path);
        assert_eq!(port(&db), Some("3307".to_string()));

        std::fs::remove_file(path.as_std_path()).unwrap();
        File::sync_path(&mut db, &path);
        assert_eq!(port(&db), None);
    }

    #[test]
    fn a_created_config_is_found_after_a_sync() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "");
        let mut db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        assert_eq!(
            search_path.find_config(&db, &NoOpenDocuments, "db/mysql"),
            None
        );
        assert!(!search_path.has_group(&db, "db"));

        let path = fixture.write("conf/db/mysql.yaml", "port: 3306\n");
        File::sync_path(&mut db, &path);
        File::sync_path(&mut db, &fixture.path("conf/db"));

        assert!(
            search_path
                .find_config(&db, &NoOpenDocuments, "db/mysql")
                .is_some()
        );
        assert!(search_path.has_group(&db, "db"));
    }

    #[test]
    fn an_open_document_wins_over_the_file_on_disk() {
        let fixture = Fixture::new();
        let on_disk = fixture.write("conf/db/mysql.yaml", "port: 3306\n");
        let unsaved = fixture.path("conf/db/draft.yaml");
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let buffer = Document::new(&db, "port: 9999\n".to_string(), 1, None);
        let draft = Document::new(&db, "port: 1\n".to_string(), 1, None);
        let open = |path: &SystemPath| {
            if *path == *on_disk {
                Some(buffer)
            } else if *path == *unsaved {
                Some(draft)
            } else {
                None
            }
        };

        let found = search_path.find_config(&db, &open, "db/mysql").unwrap();
        assert_eq!(found.document, ConfigDocument::Open(buffer));
        let parsed = found.document.parsed(&db);
        let tree = parsed.result().unwrap().tree.as_ref().unwrap();
        assert_eq!(tree.get("port").unwrap().scalar().unwrap().text, "9999");

        // A buffer with no file on disk yet is found too.
        let found = search_path.find_config(&db, &open, "db/draft").unwrap();
        assert_eq!(found.document, ConfigDocument::Open(draft));

        let found = search_path
            .find_config(&db, &NoOpenDocuments, "db/mysql")
            .unwrap();
        assert!(matches!(found.document, ConfigDocument::Disk(_)));
    }

    #[test]
    fn locates_a_config_file_on_the_search_path() {
        let fixture = Fixture::new();
        let search_path = fixture.search_path(&["conf", "extra"]);

        assert_eq!(
            search_path.locate(&fixture.path("conf/config.yaml")),
            Some(ConfigLocation {
                root: 0,
                group: String::new(),
                name: "config".to_string(),
            })
        );
        assert_eq!(
            search_path.locate(&fixture.path("extra/server/apache/site.yaml")),
            Some(ConfigLocation {
                root: 1,
                group: "server/apache".to_string(),
                name: "site".to_string(),
            })
        );
        assert_eq!(search_path.locate(&fixture.path("other/config.yaml")), None);
    }
}
