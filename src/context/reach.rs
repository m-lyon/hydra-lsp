//! Whether a launch reaches a config file: as its primary config, through an override, or
//! through the defaults lists. No config is merged.

use std::collections::HashSet;

use ruff_db::system::{SystemPath, SystemPathBuf};

use super::{Context, Override, parent_group};
use crate::compose::{ConfigFile, OpenDocuments, Resolution, resolve_default};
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
    let mut pending: Vec<(ConfigFile, String)> = Vec::new();

    if let Some(primary) = &context.primary_config {
        match search_path.find_config(db, open, primary) {
            Some(file) => pending.push((file, parent_group(primary).to_string())),
            None if uncertain => return Reach::Uncertain,
            None => return Reach::PrimaryNotFound(primary.clone()),
        }
    }
    for config_path in context.overrides.iter().flat_map(Override::config_paths) {
        if let Some(file) = search_path.find_config(db, open, &config_path) {
            pending.push((file, parent_group(&config_path).to_string()));
        }
    }

    let mut seen: HashSet<SystemPathBuf> = HashSet::new();
    while let Some((file, group)) = pending.pop() {
        if *file.path == *path {
            return Reach::Reached;
        }
        if !seen.insert(file.path.clone()) {
            continue;
        }
        if seen.len() > MAX_CONFIGS {
            return Reach::Uncertain;
        }
        let parsed = file.document.parsed(db);
        let Ok(parsed) = parsed.result() else {
            uncertain = true;
            continue;
        };
        let Some(defaults) = &parsed.defaults else {
            continue;
        };
        for entry in &defaults.entries {
            uncertain |= entry.kind == DefaultKind::Malformed;
            for resolved in resolve_default(db, &search_path, open, &group, entry) {
                match resolved.resolution {
                    Resolution::Found(file) => pending.push((file, resolved.group_path)),
                    Resolution::Dynamic | Resolution::UnknownGroup => uncertain = true,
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
    use crate::compose::{ConfigSearchPath, NoOpenDocuments, SearchPathRoot};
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
            version_base: crate::compose::VersionBase::Unknown,
            unexpanded_wildcards: false,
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
            .push(SearchPathRoot::parse("pkg://not_installed.conf"));
        assert_eq!(reach_of(&fixture, &unknown_root, target), Reach::Uncertain);
    }
}
