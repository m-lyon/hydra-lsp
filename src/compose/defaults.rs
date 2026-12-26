//! Resolving the entries of a defaults list to config files on a search path.

use std::sync::Arc;

use tower_lsp::lsp_types::Range;

use super::search_path::{ConfigFile, ResolvedSearchPath};
use super::source::OpenDocuments;
use crate::context::config_store::{Stored, StoredConfig};
use crate::yaml::{DefaultKind, DefaultsEntry, MISSING, RangedText, normalize_config_path};

/// The group of Hydra's own configs. It comes from `pkg://hydra.conf`, plugins and
/// `ConfigStore`, which hydrust does not read.
const HYDRA_GROUP: &str = "hydra";

/// One config that a defaults-list entry selects, and what it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDefault {
    /// The path of the config from the root of the search path, such as `db/mysql`.
    pub config_path: String,
    /// The path of its group from the root. Empty for a config at the root.
    pub group_path: String,
    /// The range of the text that names the config: the option of a group entry, or the
    /// path of a config entry.
    pub range: Range,
    pub resolution: Resolution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Found(ConfigFile),
    /// No root has the file, and `ConfigStore` has the config.
    Stored(Arc<StoredConfig>),
    /// `ConfigStore` can have the config. The configs are those that hydrust can read.
    MaybeStored(Vec<Arc<StoredConfig>>),
    /// A root has a directory for the group, and no root has the file.
    MissingOption,
    /// No root has a directory for the group, or the config is at the root.
    UnknownGroup,
    /// The config is in the `hydra` group.
    Opaque,
    /// The name is not known before Hydra runs: an interpolation, or `???`.
    Dynamic,
}

/// Resolve the configs that `entry` selects. `parent_group` is the group of the config
/// that holds the defaults list: `db` for `db/mysql.yaml`, empty for a config at the root.
///
/// The result has one item per selected option, so it is empty for `_self_`, for
/// `group: null` and for a malformed entry.
pub fn resolve_default(
    db: &dyn ruff_db::Db,
    search_path: &ResolvedSearchPath,
    open: &dyn OpenDocuments,
    parent_group: &str,
    entry: &DefaultsEntry,
) -> Vec<ResolvedDefault> {
    let selected: Vec<(String, String, &RangedText, bool)> = match &entry.kind {
        DefaultKind::SelfConfig | DefaultKind::Malformed => Vec::new(),
        DefaultKind::Config(config) => {
            let config_path = config.config_path(parent_group);
            let group_path = match config_path.rsplit_once('/') {
                Some((group, _)) => group.to_string(),
                None => String::new(),
            };
            let dynamic = is_dynamic(&config.path.text);
            vec![(config_path, group_path, &config.path, dynamic)]
        }
        DefaultKind::Group(group) => {
            let group_path = group.group_path(parent_group);
            let dynamic_group = is_dynamic(&group.group.text);
            group
                .options
                .selected()
                .iter()
                .map(|option| {
                    let config_path =
                        normalize_config_path(&format!("{group_path}/{}", option.text));
                    let dynamic = dynamic_group || is_dynamic(&option.text);
                    (config_path, group_path.clone(), option, dynamic)
                })
                .collect()
        }
    };
    selected
        .into_iter()
        .map(|(config_path, group_path, name, dynamic)| {
            let resolution = if dynamic {
                Resolution::Dynamic
            } else if in_hydra_group(&group_path) {
                Resolution::Opaque
            } else if let Some(file) = search_path.find_config(db, open, &config_path) {
                Resolution::Found(file)
            } else if let Some(stored) = search_path.find_stored(&config_path) {
                match stored {
                    Stored::Config(config) => Resolution::Stored(config),
                    Stored::Several(configs) | Stored::NotImported { configs, .. } => {
                        Resolution::MaybeStored(configs)
                    }
                    Stored::Possible(_) => Resolution::MaybeStored(Vec::new()),
                }
            } else if !group_path.is_empty() && search_path.has_group(db, &group_path) {
                Resolution::MissingOption
            } else {
                Resolution::UnknownGroup
            };
            ResolvedDefault {
                config_path,
                group_path,
                range: name.range,
                resolution,
            }
        })
        .collect()
}

pub(super) fn is_dynamic(text: &str) -> bool {
    text == MISSING || text.contains("${")
}

pub(super) fn in_hydra_group(group_path: &str) -> bool {
    group_path.split('/').next() == Some(HYDRA_GROUP)
}

#[cfg(test)]
mod tests {
    use crate::compose::test_support::{app_fixture, pairs, resolutions};
    use crate::compose::{ConfigSearchPath, SearchPathRoot};
    use crate::python::environment::PythonConfig;
    use crate::python::test_support::test_db;
    use crate::yaml::parse;

    #[test]
    fn resolves_each_entry_form_from_the_root() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);

        let resolved = resolutions(
            &fixture,
            &db,
            &search_path,
            "",
            "defaults:\n  - base\n  - db: mysql\n  - db@backup.db: postgres\n  - override server: apache\n  - optional db: mysql\n  - db: null\n  - db: [mysql, postgres]\n  - _self_\n  - /db: mysql\n  - /shared/base\n  - db/engine: innodb\n",
        );

        assert_eq!(
            resolved,
            pairs(&[
                ("base", "conf/base.yaml"),
                ("db/mysql", "conf/db/mysql.yaml"),
                ("db/postgres", "conf/db/postgres.yaml"),
                ("server/apache", "conf/server/apache.yaml"),
                ("db/mysql", "conf/db/mysql.yaml"),
                ("db/mysql", "conf/db/mysql.yaml"),
                ("db/postgres", "conf/db/postgres.yaml"),
                ("db/mysql", "conf/db/mysql.yaml"),
                ("shared/base", "conf/shared/base.yaml"),
                ("db/engine/innodb", "conf/db/engine/innodb.yaml"),
            ])
        );
    }

    #[test]
    fn a_relative_entry_starts_at_the_group_of_its_config() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);

        // As written in `conf/db/mysql.yaml`.
        let resolved = resolutions(
            &fixture,
            &db,
            &search_path,
            "db",
            "defaults:\n  - base\n  - engine: innodb\n  - /server: apache\n  - /base\n",
        );

        assert_eq!(
            resolved,
            pairs(&[
                ("db/base", "conf/db/base.yaml"),
                ("db/engine/innodb", "conf/db/engine/innodb.yaml"),
                ("server/apache", "conf/server/apache.yaml"),
                ("base", "conf/base.yaml"),
            ])
        );
    }

    #[test]
    fn parent_segments_are_normalised() {
        let fixture = app_fixture();
        fixture.write("outside/base.yaml", "");
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);

        let resolved = resolutions(
            &fixture,
            &db,
            &search_path,
            "db",
            "defaults:\n  - ../shared/base\n  - ../server: apache\n  - /db/../shared/base\n  - /../outside/base\n  - engine/../mysql\n",
        );

        assert_eq!(
            resolved,
            pairs(&[
                ("shared/base", "conf/shared/base.yaml"),
                ("server/apache", "conf/server/apache.yaml"),
                ("shared/base", "conf/shared/base.yaml"),
                ("../outside/base", "outside/base.yaml"),
                ("db/mysql", "conf/db/mysql.yaml"),
            ])
        );
    }

    #[test]
    fn roots_are_searched_in_order() {
        let fixture = app_fixture();
        fixture.write("extra/db/mysql.yaml", "");
        fixture.write("extra/db/sqlite.yaml", "");
        let db = test_db();
        let content = "defaults:\n  - db: [mysql, sqlite]\n";

        assert_eq!(
            resolutions(
                &fixture,
                &db,
                &fixture.search_path(&["conf", "extra"]),
                "",
                content
            ),
            pairs(&[
                ("db/mysql", "conf/db/mysql.yaml"),
                ("db/sqlite", "extra/db/sqlite.yaml"),
            ])
        );
        assert_eq!(
            resolutions(
                &fixture,
                &db,
                &fixture.search_path(&["extra", "conf"]),
                "",
                content
            ),
            pairs(&[
                ("db/mysql", "extra/db/mysql.yaml"),
                ("db/sqlite", "extra/db/sqlite.yaml"),
            ])
        );
    }

    #[test]
    fn resolves_through_a_package_root_and_hydra_searchpath() {
        let fixture = app_fixture();
        fixture.write("workspace/shared_conf/__init__.py", "");
        fixture.write("workspace/shared_conf/model/resnet.yaml", "");
        let primary = "defaults:\n  - model: resnet\n  - db: mysql\nhydra:\n  searchpath:\n    - pkg://shared_conf\n";
        let parsed = parse(primary).unwrap();
        let db = test_db();
        let python = PythonConfig::frozen(
            &db,
            fixture.path("workspace"),
            Some("/nonexistent/python".into()),
        );
        let mut declared = ConfigSearchPath::new(vec![SearchPathRoot::parse("conf")]);
        declared.extend_from_config(parsed.tree.as_ref().unwrap());

        let search_path = declared.resolve(&db, python, &fixture.path("."));

        assert!(search_path.is_complete());
        assert_eq!(
            resolutions(&fixture, &db, &search_path, "", primary),
            pairs(&[
                ("model/resnet", "workspace/shared_conf/model/resnet.yaml"),
                ("db/mysql", "conf/db/mysql.yaml"),
            ])
        );
    }

    #[test]
    fn names_hydra_cannot_know_before_it_runs_are_dynamic() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);

        let resolved = resolutions(
            &fixture,
            &db,
            &search_path,
            "",
            "defaults:\n  - db: ???\n  - server: ${db}_server\n  - db/${engine}\n",
        );

        assert_eq!(
            resolved,
            pairs(&[
                ("db/???", "Dynamic"),
                ("server/${db}_server", "Dynamic"),
                ("db/${engine}", "Dynamic"),
            ])
        );
    }
}
