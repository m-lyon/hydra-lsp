//! Resolving the entries of a defaults list to config files on a search path, and the check
//! for an entry that resolves to no file.

use tower_lsp::lsp_types::{DiagnosticSeverity, Range};

use crate::search_path::{ConfigFile, OpenDocuments, ResolvedSearchPath};
use crate::yaml::{
    DefaultKind, DefaultsEntry, DefaultsList, MISSING, RangedText, normalize_config_path,
};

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
    /// A root has a directory for the group, and no root has the file.
    MissingOption,
    /// No root has a directory for the group. The config can come from `ConfigStore`.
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
            } else if search_path.has_group(db, &group_path) {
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

fn is_dynamic(text: &str) -> bool {
    text == MISSING || text.contains("${")
}

fn in_hydra_group(group_path: &str) -> bool {
    group_path.split('/').next() == Some(HYDRA_GROUP)
}

/// A defaults-list entry that selects a config no root of the search path has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedDefault {
    /// The range of the text that names the config.
    pub range: Range,
    /// The path of the config from the root of the search path.
    pub config_path: String,
    /// The path of its group from the root. Empty for a config at the root.
    pub group_path: String,
}

impl UnresolvedDefault {
    /// The rule code this is to be reported under.
    pub const CODE: &str = "unresolved-default";
    /// A warning, because a config that `ConfigStore` adds to a group that has a
    /// directory is reported too.
    pub const DEFAULT_SEVERITY: DiagnosticSeverity = DiagnosticSeverity::WARNING;

    pub fn message(&self) -> String {
        let Self {
            config_path,
            group_path,
            ..
        } = self;
        if group_path.is_empty() {
            format!("Could not find the config `{config_path}` on the config search path")
        } else {
            format!(
                "Could not find the config `{config_path}`: the config group `{group_path}` has no such option"
            )
        }
    }
}

/// The entries of `defaults` that resolve to no file, for a config of the group
/// `parent_group`.
///
/// An entry is reported only when a root has a directory for its group and no root has
/// the file. It is not reported when no root has the group, because the config can come
/// from `ConfigStore`; when it is in the `hydra` group; when it is `optional`; or when a
/// root of the search path has no known directory, because the file can be there.
pub fn unresolved_defaults(
    db: &dyn ruff_db::Db,
    search_path: &ResolvedSearchPath,
    open: &dyn OpenDocuments,
    parent_group: &str,
    defaults: &DefaultsList,
) -> Vec<UnresolvedDefault> {
    if !search_path.is_complete() {
        return Vec::new();
    }
    defaults
        .entries
        .iter()
        .filter(
            |entry| !matches!(&entry.kind, DefaultKind::Group(group) if group.optional.is_some()),
        )
        .flat_map(|entry| resolve_default(db, search_path, open, parent_group, entry))
        .filter(|resolved| resolved.resolution == Resolution::MissingOption)
        .map(|resolved| UnresolvedDefault {
            range: resolved.range,
            config_path: resolved.config_path,
            group_path: resolved.group_path,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ruff_db::files::File;
    use ruff_db::system::SystemPath;
    use tower_lsp::lsp_types::Position;

    use super::*;
    use crate::database::HydraDatabase;
    use crate::python::environment::PythonConfig;
    use crate::python::test_support::test_db;
    use crate::search_path::test_support::Fixture;
    use crate::search_path::{ConfigDocument, ConfigSearchPath, NoOpenDocuments, SearchPathRoot};
    use crate::yaml::document::DocumentInput;
    use crate::yaml::parse;

    fn defaults(content: &str) -> DefaultsList {
        parse(content).unwrap().defaults.expect("a defaults list")
    }

    /// What each config selected by the defaults list `content` resolves to, as
    /// `(config path, resolution)`. A found config is given by its path from the fixture.
    fn resolutions(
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

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(path, resolution)| (path.to_string(), resolution.to_string()))
            .collect()
    }

    /// A config root with a primary config, two groups and a nested group.
    fn app_fixture() -> Fixture {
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

    fn unresolved(
        db: &HydraDatabase,
        search_path: &ResolvedSearchPath,
        parent_group: &str,
        content: &str,
    ) -> Vec<(String, Range)> {
        unresolved_defaults(
            db,
            search_path,
            &NoOpenDocuments,
            parent_group,
            &defaults(content),
        )
        .into_iter()
        .map(|unresolved| (unresolved.config_path, unresolved.range))
        .collect()
    }

    fn range(line: u32, start: u32, end: u32) -> Range {
        Range::new(Position::new(line, start), Position::new(line, end))
    }

    #[test]
    fn reports_a_missing_option_in_a_group_that_exists() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let content = "defaults:\n  - db: oracle\n  - db: [mysql, sqlite]\n  - override server: nginx\n  - missing_base\n  - /db/typo\n";

        assert_eq!(
            unresolved(&db, &search_path, "", content),
            [
                ("db/oracle".to_string(), range(1, 8, 14)),
                ("db/sqlite".to_string(), range(2, 16, 22)),
                ("server/nginx".to_string(), range(3, 21, 26)),
                ("missing_base".to_string(), range(4, 4, 16)),
                ("db/typo".to_string(), range(5, 4, 12)),
            ]
        );

        let found =
            unresolved_defaults(&db, &search_path, &NoOpenDocuments, "", &defaults(content));
        assert_eq!(
            found[0].message(),
            "Could not find the config `db/oracle`: the config group `db` has no such option"
        );
        assert_eq!(
            found[3].message(),
            "Could not find the config `missing_base` on the config search path"
        );
        assert_eq!(UnresolvedDefault::CODE, "unresolved-default");
    }

    #[test]
    fn stays_silent_for_a_group_that_exists_nowhere() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let content = "defaults:\n  - model: resnet\n  - /optimizer/adam\n  - override scheduler@pkg: cosine\n";

        assert_eq!(unresolved(&db, &search_path, "", content), []);
        assert_eq!(
            resolutions(&fixture, &db, &search_path, "", content),
            pairs(&[
                ("model/resnet", "UnknownGroup"),
                ("optimizer/adam", "UnknownGroup"),
                ("scheduler/cosine", "UnknownGroup"),
            ])
        );
    }

    #[test]
    fn never_reports_the_hydra_group() {
        let fixture = app_fixture();
        // The group has a directory, so only the group's name keeps it silent.
        fixture.write("conf/hydra/job_logging/custom.yaml", "");
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let content = "defaults:\n  - override hydra/job_logging: colorlog\n  - override /hydra/launcher: joblib\n  - /hydra/job_logging/missing\n  - hydra/help: custom\n";

        assert_eq!(unresolved(&db, &search_path, "", content), []);
        assert_eq!(
            resolutions(&fixture, &db, &search_path, "", content),
            pairs(&[
                ("hydra/job_logging/colorlog", "Opaque"),
                ("hydra/launcher/joblib", "Opaque"),
                ("hydra/job_logging/missing", "Opaque"),
                ("hydra/help/custom", "Opaque"),
            ])
        );
        // A config inside the `hydra` group selects from that group too.
        assert_eq!(
            unresolved(
                &db,
                &search_path,
                "hydra/job_logging",
                "defaults:\n  - missing\n"
            ),
            []
        );
    }

    #[test]
    fn does_not_report_optional_null_self_or_dynamic_entries() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let content = "defaults:\n  - optional db: oracle\n  - db: null\n  - _self_\n  - db: ???\n  - db: ${choice}\n  - 12\n";

        assert_eq!(unresolved(&db, &search_path, "", content), []);
    }

    #[test]
    fn stays_silent_when_a_root_has_no_known_directory() {
        let fixture = app_fixture();
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let content = "defaults:\n  - db: oracle\n";
        let declared = ConfigSearchPath::new(vec![
            SearchPathRoot::parse("conf"),
            SearchPathRoot::parse("pkg://not_installed.conf"),
        ]);

        let search_path = declared.resolve(&db, python, &fixture.path("."));

        assert_eq!(unresolved(&db, &search_path, "", content), []);
        assert_eq!(
            resolutions(&fixture, &db, &search_path, "", content),
            pairs(&[("db/oracle", "MissingOption")])
        );
    }

    #[test]
    fn a_group_in_one_root_and_an_option_in_another_resolve() {
        let fixture = app_fixture();
        fixture.write("extra/db/oracle.yaml", "");
        let db = test_db();
        let content = "defaults:\n  - db: oracle\n";

        assert_eq!(
            unresolved(&db, &fixture.search_path(&["conf", "extra"]), "", content),
            []
        );
        assert_eq!(
            unresolved(&db, &fixture.search_path(&["conf"]), "", content).len(),
            1
        );
    }

    #[test]
    fn the_report_follows_the_files_on_disk() {
        let fixture = app_fixture();
        let mut db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let content = "defaults:\n  - db: oracle\n";
        assert_eq!(unresolved(&db, &search_path, "", content).len(), 1);

        let path = fixture.write("conf/db/oracle.yaml", "");
        File::sync_path(&mut db, &path);

        assert_eq!(unresolved(&db, &search_path, "", content), []);
    }

    #[test]
    fn an_open_document_resolves_an_entry() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let unsaved = fixture.path("conf/db/oracle.yaml");
        let buffer = DocumentInput::new(&db, "port: 1521\n".to_string(), 1);
        let open = |path: &SystemPath| (*path == *unsaved).then_some(buffer);
        let list = defaults("defaults:\n  - db: oracle\n");

        assert_eq!(unresolved_defaults(&db, &search_path, &open, "", &list), []);
        let resolved = resolve_default(&db, &search_path, &open, "", &list.entries[0]);
        let Resolution::Found(file) = &resolved[0].resolution else {
            panic!("expected the open document, got {resolved:?}");
        };
        assert_eq!(file.document, ConfigDocument::Open(buffer));
    }
}
