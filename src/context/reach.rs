//! Whether a launch reaches a config file: as its primary config, through an override, or
//! through the defaults lists. No config is merged.

use std::collections::HashSet;
use std::sync::Arc;

use ruff_db::system::SystemPath;

use crate::compose::{ConfigFile, FoundConfig, Resolution, resolve_default};
use crate::config::{Context, OpenDocuments, Override, parent_group};
use crate::launch_code::{Stored, StoredConfig};
use crate::python::environment::PythonConfig;
use crate::yaml::DefaultKind;

/// A walk stops here and gives [`Reach::Uncertain`].
const MAX_CONFIGS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    Reached,
    /// The walk did not find the file, and it could not read every config: a root with no
    /// known directory, a name set at run time, a defaults entry that hydrust cannot read, or
    /// a config that `ConfigStore` can supply.
    Uncertain,
    /// No root of the search path has the primary config.
    PrimaryNotFound(String),
    /// Every config of the launch was read and none is the file.
    NotReached,
}

/// A config that the walk visits.
enum Loaded {
    File(ConfigFile),
    Stored(Arc<StoredConfig>),
}

impl Loaded {
    /// The name of the config, which no other config has.
    fn key(&self) -> String {
        match self {
            Loaded::File(file) => file.path.to_string(),
            // Not a path: it has no file of its own.
            Loaded::Stored(config) => format!("stored:{}", config.config_path),
        }
    }

    fn is_at(&self, path: &SystemPath) -> bool {
        matches!(self, Loaded::File(file) if *file.path == *path)
    }
}

/// Whether the launch `context` reaches the config file `path`.
pub fn reach(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    context: &Context,
    path: &SystemPath,
) -> Reach {
    let search_path = context.resolve(db, python, open);
    let mut uncertain = !search_path.is_complete();
    let mut pending: Vec<(Loaded, String)> = Vec::new();

    let primary = context.primary_config.as_ref();
    if let Some(primary) = primary
        && search_path.find(db, open, primary).is_none()
    {
        return match uncertain {
            true => Reach::Uncertain,
            false => Reach::PrimaryNotFound(primary.clone()),
        };
    }
    let selected = context.overrides.iter().flat_map(Override::config_paths);
    for config_path in primary.cloned().into_iter().chain(selected) {
        let group = parent_group(&config_path).to_string();
        match search_path.find(db, open, &config_path) {
            Some(FoundConfig::File(file)) => pending.push((Loaded::File(file), group)),
            Some(FoundConfig::Stored(Stored::Config(config))) => {
                pending.push((Loaded::Stored(config), group));
            }
            Some(FoundConfig::Stored(_)) => uncertain = true,
            None => {}
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    while let Some((config, group)) = pending.pop() {
        if config.is_at(path) {
            return Reach::Reached;
        }
        if !seen.insert(config.key()) {
            continue;
        }
        if seen.len() > MAX_CONFIGS {
            return Reach::Uncertain;
        }
        let parsed;
        let defaults = match &config {
            Loaded::File(file) => {
                parsed = file.document.parsed(db);
                let Ok(content) = parsed.result() else {
                    uncertain = true;
                    continue;
                };
                &content.defaults
            }
            Loaded::Stored(config) => {
                uncertain |= config.node.is_none();
                &config.defaults
            }
        };
        let Some(defaults) = defaults else {
            continue;
        };
        for entry in &defaults.entries {
            uncertain |= entry.kind == DefaultKind::Malformed;
            for resolved in resolve_default(db, &search_path, open, &group, entry) {
                let group = resolved.group_path;
                match resolved.resolution {
                    Resolution::Found(file) => pending.push((Loaded::File(file), group)),
                    Resolution::Stored(config) => pending.push((Loaded::Stored(config), group)),
                    Resolution::Dynamic | Resolution::UnknownGroup | Resolution::MaybeStored(_) => {
                        uncertain = true
                    }
                    Resolution::MissingOption | Resolution::Opaque => {}
                }
            }
        }
    }
    if uncertain {
        Reach::Uncertain
    } else {
        Reach::NotReached
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::config::{ConfigSearchPath, NoOpenDocuments, SearchPathRoot};
    use crate::python::test_support::test_db;

    fn context(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Context {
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
            version_base: crate::config::VersionBase::Unknown,
            unexpanded_wildcards: false,
            entry: crate::config::EntryPoint {
                path: fixture.path("app.py"),
                code: crate::config::EntryCode::Main,
            },
        }
    }

    fn reach_of(fixture: &Fixture, context: &Context, path: &str) -> Reach {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        reach(&db, python, &NoOpenDocuments, context, &fixture.path(path))
    }

    fn fixture() -> Fixture {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "defaults:\n  - db: mysql\n  - _self_\n");
        fixture.write("conf/db/mysql.yaml", "defaults:\n  - engine: innodb\n");
        fixture.write("conf/db/engine/innodb.yaml", "defaults:\n  - /db: mysql\n");
        fixture.write("conf/db/postgres.yaml", "");
        fixture.write("conf/experiment/a.yaml", "");
        fixture
    }

    #[test]
    fn reaches_the_primary_an_override_and_the_defaults() {
        let fixture = fixture();
        let plain = context(&fixture, "config", &[]);

        assert_eq!(
            reach_of(&fixture, &plain, "conf/config.yaml"),
            Reach::Reached
        );
        assert_eq!(
            reach_of(&fixture, &plain, "conf/db/mysql.yaml"),
            Reach::Reached
        );
        // Two levels down, through a defaults list that has a cycle.
        assert_eq!(
            reach_of(&fixture, &plain, "conf/db/engine/innodb.yaml"),
            Reach::Reached
        );
        assert_eq!(
            reach_of(&fixture, &plain, "conf/db/postgres.yaml"),
            Reach::NotReached
        );

        let overridden = context(&fixture, "config", &["db=postgres", "+experiment=a"]);
        assert_eq!(
            reach_of(&fixture, &overridden, "conf/db/postgres.yaml"),
            Reach::Reached
        );
        assert_eq!(
            reach_of(&fixture, &overridden, "conf/experiment/a.yaml"),
            Reach::Reached
        );

        let postgres = "conf/db/postgres.yaml";
        let list = context(&fixture, "config", &["db=[mysql, 'postgres']"]);
        assert_eq!(reach_of(&fixture, &list, postgres), Reach::Reached);
        let without = context(&fixture, "config", &["db=[mysql]"]);
        assert_eq!(reach_of(&fixture, &without, postgres), Reach::NotReached);
    }

    #[test]
    fn a_missing_primary_is_reported() {
        let fixture = fixture();
        assert_eq!(
            reach_of(
                &fixture,
                &context(&fixture, "train", &[]),
                "conf/db/mysql.yaml"
            ),
            Reach::PrimaryNotFound("train".to_string())
        );
    }

    #[test]
    fn a_walk_that_cannot_read_everything_is_uncertain() {
        let fixture = fixture();
        fixture.write("conf/dynamic.yaml", "defaults:\n  - db: ${choice}\n");
        fixture.write("conf/store.yaml", "defaults:\n  - schema\n");
        fixture.write(
            "conf/old_form.yaml",
            "defaults:\n  - {db: postgres, optional: true}\n",
        );
        let target = "conf/db/postgres.yaml";

        assert_eq!(
            reach_of(&fixture, &context(&fixture, "old_form", &[]), target),
            Reach::Uncertain
        );
        assert_eq!(
            reach_of(&fixture, &context(&fixture, "dynamic", &[]), target),
            Reach::Uncertain
        );
        assert_eq!(
            reach_of(&fixture, &context(&fixture, "store", &[]), target),
            Reach::Uncertain
        );

        let mut unknown_root = context(&fixture, "config", &[]);
        unknown_root
            .search_path
            .roots
            .push(SearchPathRoot::parse("pkg://not_installed.conf"));
        assert_eq!(reach_of(&fixture, &unknown_root, target), Reach::Uncertain);
    }
}
