//! The check for a defaults-list entry that selects a config no root of the search path has.

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{DiagnosticSeverity, Range};

use crate::compose::{Composition, Resolution, ResolvedSearchPath, resolve_default};
use crate::config::OpenDocuments;
use crate::yaml::{DefaultKind, DefaultsList};

/// A defaults-list entry that selects a config no root of the search path has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedDefault {
    /// The range of the text that names the config.
    pub range: Range,
    /// The path of the config from the root of the search path.
    pub config_path: String,
    /// The path of its group from the root. Empty for a config at the root.
    pub group_path: String,
    /// Whether a root has a directory for the group.
    pub group_exists: bool,
    /// Why the config is not found.
    pub hint: Option<&'static str>,
    /// Whether `ConfigStore` support is off.
    pub is_store_off: bool,
}

impl UnresolvedDefault {
    /// The code of the rule this is reported under.
    pub const CODE: &str = "unresolved-default";
    pub const DEFAULT_SEVERITY: DiagnosticSeverity = DiagnosticSeverity::ERROR;

    pub fn message(&self) -> String {
        let Self {
            config_path,
            group_path,
            group_exists,
            hint,
            is_store_off,
            ..
        } = self;
        let reason = if *group_exists {
            format!("the config group `{group_path}` has no such option")
        } else {
            "it is not in the config search path".to_string()
        };
        let hint = hint.unwrap_or(if *is_store_off {
            "`ConfigStore` support is off, so hydrust does not look for it in Python code"
        } else {
            "If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        });
        format!("Could not find the config `{config_path}`: {reason}. {hint}")
    }
}

/// The entries of `defaults` that resolve to no file, for a config of the group
/// `parent_group`.
///
/// An entry is not reported when it is in the `hydra` group; when it is `optional`; or when a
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
        .filter(|resolved| {
            matches!(
                resolved.resolution,
                Resolution::MissingOption | Resolution::UnknownGroup
            )
        })
        .map(|resolved| UnresolvedDefault {
            is_store_off: search_path.store().is_off(),
            group_exists: resolved.resolution == Resolution::MissingOption,
            hint: search_path.version_base().yml_hint(&resolved.config_path),
            range: resolved.range,
            config_path: resolved.config_path,
            group_path: resolved.group_path,
        })
        .collect()
}

/// Whether the launch loads the config of the entry `unresolved` of the file `path`. It does
/// not if an override or an `override` entry selects another option.
pub(super) fn is_selected(
    composition: &Composition,
    path: &SystemPath,
    unresolved: &UnresolvedDefault,
) -> bool {
    !composition.is_composed()
        || !composition.loads(path)
        || composition
            .unknown
            .iter()
            .any(|unknown| unknown.is_default_not_found(path, unresolved.range))
}

#[cfg(test)]
mod tests {
    use ruff_db::files::File;
    use tower_lsp::lsp_types::Position;

    use super::*;
    use crate::compose::test_support::{app_fixture, defaults, pairs, resolutions};
    use crate::config::{
        ConfigDocument, ConfigSearchPath, NoOpenDocuments, SearchPathRoot, VersionBase,
    };
    use crate::database::HydraDatabase;
    use crate::python::environment::PythonConfig;
    use crate::python::test_support::test_db;
    use crate::yaml::document::Document;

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
            "Could not find the config `db/oracle`: the config group `db` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        );
        assert_eq!(
            found[3].message(),
            "Could not find the config `missing_base`: it is not in the config search path. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        );
        let rule = crate::rules::DiagnosticRule::UnresolvedDefault;
        assert_eq!(UnresolvedDefault::CODE, rule.as_code());
        assert_eq!(UnresolvedDefault::DEFAULT_SEVERITY, rule.default_severity());
    }

    /// `- db: sqlite.yml` names a `.yml` file. Hydra loads it only below
    /// `version_base="1.2"`.
    #[test]
    fn a_yml_option_is_missing_only_from_version_base_1_2() {
        let fixture = app_fixture();
        fixture.write("conf/db/sqlite.yml", "");
        let db = test_db();
        let content = "defaults:\n  - db: sqlite.yml\n  - db: sqlite\n";
        let search_path = |version_base| {
            fixture
                .search_path(&["conf"])
                .with_version_base(version_base)
        };

        for version_base in [VersionBase::Unknown, VersionBase::Compat] {
            assert_eq!(
                unresolved(&db, &search_path(version_base), "", content),
                [("db/sqlite".to_string(), range(2, 8, 14))],
                "{version_base:?}"
            );
        }
        let current = search_path(VersionBase::Current);
        assert_eq!(
            unresolved(&db, &current, "", content),
            [
                ("db/sqlite.yml".to_string(), range(1, 8, 18)),
                ("db/sqlite".to_string(), range(2, 8, 14)),
            ]
        );
        let found = unresolved_defaults(&db, &current, &NoOpenDocuments, "", &defaults(content));
        assert_eq!(
            found[0].message(),
            "Could not find the config `db/sqlite.yml`: the config group `db` has no such option. Hydra adds `.yaml` to a `.yml` name from `version_base=\"1.2\"`: rename the file to `.yaml`"
        );
        assert_eq!(
            found[1].message(),
            "Could not find the config `db/sqlite`: the config group `db` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        );
    }

    #[test]
    fn reports_a_group_that_exists_nowhere() {
        let fixture = app_fixture();
        let db = test_db();
        let search_path = fixture.search_path(&["conf"]);
        let content = "defaults:\n  - model: resnet\n  - /optimizer/adam\n  - override scheduler@pkg: cosine\n";

        assert_eq!(
            unresolved(&db, &search_path, "", content),
            [
                ("model/resnet".to_string(), range(1, 11, 17)),
                ("optimizer/adam".to_string(), range(2, 4, 19)),
                ("scheduler/cosine".to_string(), range(3, 28, 34)),
            ]
        );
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
        let buffer = Document::new(&db, "port: 1521\n".to_string(), 1, None);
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
