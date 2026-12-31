//! Config composition: the search path Hydra looks for configs in, where the text of a
//! config comes from, and the resolution of defaults-list entries to config files.

mod composition;
mod defaults;
mod error;
mod listed_default;
mod loaded_config;
mod merge;
mod order;
mod resolve;
mod search_path;
mod unknown;
mod view;

pub(crate) use composition::compose_with;
pub use composition::{Composition, NotComposed, compose};
pub use defaults::Resolution;
pub(crate) use defaults::{in_hydra_group, is_dynamic, resolve_default};
pub use error::{Cause, ComposeErrorKind};
pub(crate) use listed_default::override_key;
pub use loaded_config::{ComposedConfig, Inclusion};
pub(crate) use search_path::FoundConfig;
pub use search_path::{ConfigFile, ResolvedSearchPath};
pub(crate) use unknown::MAX_CONFIGS;
pub use unknown::UnknownKind;
pub(crate) use view::NamedKey;

/// Fixtures for the tests of config composition and of the checks that use it.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    use ruff_db::system::{SystemPath, SystemPathBuf};

    use crate::compose::composition::{Composition, compose};
    use crate::compose::defaults::{Resolution, resolve_default};
    use crate::compose::search_path::ResolvedSearchPath;
    use crate::config::{
        ComposedKind, ComposedNode, ConfigSearchPath, Context, EntryCode, EntryPoint,
        NoOpenDocuments, Override, SearchPathRoot, Source, VersionBase,
    };
    use crate::database::HydraDatabase;
    use crate::python::environment::PythonConfig;
    use crate::python::test_support::{canonicalize, system_path, test_db, write_file};
    use crate::yaml::{ConfigScalar, DefaultsList, parse};
    use std::sync::Arc;
    use tower_lsp::lsp_types::Range;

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

        /// A fixture with `files`, each a path and its content.
        pub(crate) fn with_files(files: &[(&str, &str)]) -> Self {
            let fixture = Self::new();
            for (path, contents) in files {
                fixture.write(path, contents);
            }
            fixture
        }

        /// A database, and the fixture as the workspace with no installed package.
        pub(crate) fn env(&self) -> (HydraDatabase, PythonConfig) {
            let db = test_db();
            let python = PythonConfig::frozen(&db, self.path("."), Some("/nonexistent".into()));
            (db, python)
        }

        /// A fixture with `launch:main`, a `@hydra.main` whose arguments hydrust does not know.
        pub(crate) fn with_launcher() -> Self {
            let fixture = Self::new();
            fixture.write(
                "launch.py",
                "import hydra\n\n@hydra.main(version_base=VERSION, config_path=None)\ndef main(cfg): ...\n",
            );
            fixture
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

    /// The launch of `primary` in the root `conf` of `fixture`, with `overrides`.
    pub(crate) fn context(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Context {
        Context {
            primary_config: Some(primary.to_string()),
            search_path: ConfigSearchPath::new(vec![SearchPathRoot::Directory(
                fixture.path("conf"),
            )]),
            overrides: overrides
                .iter()
                .map(|text| Override::parse(text).unwrap())
                .collect(),
            base_directory: fixture.path("."),
            version_base: VersionBase::Current,
            unexpanded_wildcards: false,
            // Where a test has the code that stores its configs.
            entry: EntryPoint {
                path: fixture.path("app.py"),
                code: EntryCode::Main,
            },
        }
    }

    pub(crate) fn composed(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Composition {
        let (db, python) = fixture.env();
        let context = context(fixture, primary, overrides);
        Arc::unwrap_or_clone(compose(&db, python, &context))
    }

    /// `node` as JSON, with each scalar as the value OmegaConf loads, and the keys in
    /// their order.
    pub(crate) fn json(node: &ComposedNode) -> String {
        match &node.kind {
            ComposedKind::Scalar(scalar) => match scalar.config_value() {
                ConfigScalar::Null => "null".to_string(),
                ConfigScalar::Bool(value) => value.to_string(),
                ConfigScalar::Int(Some(value)) => value.to_string(),
                ConfigScalar::Int(None) | ConfigScalar::Float => {
                    let text = scalar.text.replace('_', "");
                    match text.trim_start_matches('+').parse::<f64>() {
                        Ok(value) if value.is_finite() => format!("{value:?}"),
                        _ => format!("\"{text}\""),
                    }
                }
                ConfigScalar::Str(text) => serde_json::to_string(text).unwrap(),
            },
            ComposedKind::Sequence(items) => {
                let items: Vec<String> = items.iter().map(json).collect();
                format!("[{}]", items.join(","))
            }
            ComposedKind::Mapping(mapping) => {
                let entries: Vec<String> = mapping
                    .entries
                    .iter()
                    .map(|entry| {
                        format!(
                            "{}:{}",
                            serde_json::to_string(&entry.key).unwrap(),
                            json(&entry.value)
                        )
                    })
                    .collect();
                format!("{{{}}}", entries.join(","))
            }
            ComposedKind::Other => "\"<other>\"".to_string(),
        }
    }

    /// The config of the launch, as JSON. The launch must have no error.
    pub(crate) fn config(fixture: &Fixture, primary: &str, overrides: &[&str]) -> String {
        let composition = composed(fixture, primary, overrides);
        assert_eq!(composition.errors, [], "{primary} {overrides:?}");
        assert_eq!(composition.not_composed, None, "{primary} {overrides:?}");
        json(&composition.root)
    }

    /// The messages of the errors of the launch.
    pub(crate) fn errors(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Vec<String> {
        let launch = context(fixture, primary, overrides);
        composed(fixture, primary, overrides)
            .errors
            .iter()
            .map(|error| error.message(&launch.overrides))
            .collect()
    }

    /// The config paths of the launch, in merge order.
    pub(crate) fn loaded_paths(composition: &Composition) -> Vec<&str> {
        composition
            .merge_order
            .iter()
            .map(|id| composition.config(*id).config_path.as_str())
            .collect()
    }

    pub(crate) fn supplier(
        fixture: &Fixture,
        composition: &Composition,
        source: Source,
    ) -> (String, Option<Range>) {
        match composition.location(source) {
            Some((file, range)) => {
                let root = fixture.path(".");
                let relative = file.strip_prefix(&root).expect("under the fixture");
                let parts: Vec<&str> = relative.components().map(|part| part.as_str()).collect();
                (parts.join("/"), Some(range))
            }
            None => match source {
                Source::Override(index) => (format!("override {index}"), None),
                Source::File { .. } | Source::Python { .. } => unreachable!(),
            },
        }
    }

    /// A primary config with two groups, a nested group and an experiment group.
    pub(crate) fn app() -> Fixture {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - server: apache\nname: app\ndb:\n  port: 1\n  pool: {min: 1}\ntags: [a, b]\n",
        );
        fixture.write(
            "conf/db/mysql.yaml",
            "defaults:\n  - engine: innodb\nport: 3306\nhost: localhost\npool: {max: 9}\n",
        );
        fixture.write("conf/db/postgres.yaml", "port: 5432\n");
        fixture.write("conf/db/engine/innodb.yaml", "kind: innodb\n");
        fixture.write("conf/server/apache.yaml", "name: apache\ntags: [x]\n");
        fixture.write("conf/server/nginx.yaml", "name: nginx\n");
        fixture.write(
            "conf/experiment/baseline.yaml",
            "# @package _global_\ndefaults:\n  - override /db: postgres\nname: baseline\n",
        );
        fixture
    }

    /// The messages of what is not known in the launch.
    pub(crate) fn unknown(composition: &Composition, overrides: &[&str]) -> Vec<String> {
        let overrides: Vec<_> = overrides
            .iter()
            .map(|text| Override::parse(text).unwrap())
            .collect();
        composition
            .unknown
            .iter()
            .filter_map(|unknown| unknown.message(&overrides))
            .collect()
    }
}
