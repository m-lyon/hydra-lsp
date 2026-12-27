//! A wildcard option in an override of the project file, such as `+experiment=*`: one
//! launch for each config of the group that the pattern matches.

use std::collections::HashSet;
use std::sync::Arc;

use ruff_db::files::directory_listing;
use ruff_db::system::{SystemPath, SystemPathBuf};

use crate::config::{
    CONFIG_EXTENSION, Context, OpenDocuments, Override, OverrideKind, YML_EXTENSION, has_wildcard,
    is_group_key, matches_component,
};
use crate::python::environment::PythonConfig;

/// A wildcard option of an override, as a directory of the search path and a pattern for
/// the file names in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OptionPattern {
    /// The directory from a root of the search path, such as `experiment`.
    directory: String,
    /// The part of the option before its last `/`, with the `/`. Empty for most options.
    prefix: String,
    /// The pattern for the name of the option, such as `*` or `base_*`.
    name: String,
}

impl OptionPattern {
    /// Read `item` as a pattern. `None` when it selects one config or no config.
    fn of(item: &Override) -> Option<Self> {
        if !matches!(item.kind, OverrideKind::Change | OverrideKind::Add) {
            return None;
        }
        item.config_path()?;
        if !is_group_key(&item.key) {
            return None;
        }
        let group = item.key.trim_matches('/');
        let value = item.value.as_deref()?;
        let (prefix, name) = match value.rfind('/') {
            Some(slash) => value.split_at(slash + 1),
            None => ("", value),
        };
        // A wildcard in a directory would need a walk of the search path.
        if !has_wildcard(name) || has_wildcard(group) || has_wildcard(prefix) {
            return None;
        }
        Some(Self {
            directory: format!("{group}/{prefix}"),
            prefix: prefix.to_string(),
            name: name.to_string(),
        })
    }
}

#[salsa::interned(debug)]
struct ExpansionKey<'db> {
    /// The directories of the roots of the search path that are known, in order.
    #[returns(ref)]
    roots: Vec<SystemPathBuf>,
    #[returns(ref)]
    patterns: Vec<OptionPattern>,
    /// Whether the launch keeps a `.yml` name.
    loads_yml: bool,
}

/// The options that each pattern of `key` matches, in the order of the patterns. A pattern
/// that matches no file has no options.
#[salsa::tracked(returns(clone))]
fn matched_options<'db>(db: &'db dyn ruff_db::Db, key: ExpansionKey<'db>) -> Arc<Vec<Vec<String>>> {
    let options = key
        .patterns(db)
        .iter()
        .map(|pattern| options_of(db, key.roots(db), pattern, *key.loads_yml(db)))
        .collect();
    Arc::new(options)
}

/// The options of `pattern` in `roots`. An option that several roots have counts once.
fn options_of(
    db: &dyn ruff_db::Db,
    roots: &[SystemPathBuf],
    pattern: &OptionPattern,
    loads_yml: bool,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut options = Vec::new();
    for root in roots {
        let directory = SystemPath::absolute(&pattern.directory, root);
        let Ok(listing) = directory_listing(db, &directory) else {
            continue;
        };
        for (file_name, _) in listing.iter() {
            let name = match file_name.strip_suffix(CONFIG_EXTENSION) {
                Some(stem) => stem,
                None if loads_yml && file_name.ends_with(YML_EXTENSION) => file_name,
                None => continue,
            };
            if matches_component(&pattern.name, name)
                && listing.entry_is_file(db, &directory, file_name)
                && seen.insert(name.to_string())
            {
                options.push(format!("{}{name}", pattern.prefix));
            }
        }
    }
    options
}

/// The launches of `context`: one for each combination of the config files that its
/// wildcard options match. A context with no wildcard option is one launch.
pub(super) fn expand_wildcards(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    context: Context,
) -> Vec<Context> {
    let (indexes, patterns): (Vec<usize>, Vec<OptionPattern>) = context
        .overrides
        .iter()
        .enumerate()
        .filter_map(|(index, item)| Some((index, OptionPattern::of(item)?)))
        .unzip();
    let matched = (!patterns.is_empty()).then(|| {
        let search_path = context.resolve(db, python, open);
        let roots: Vec<SystemPathBuf> = search_path
            .directories()
            .iter()
            .flatten()
            .cloned()
            .collect();
        let key = ExpansionKey::new(
            db,
            roots,
            patterns.clone(),
            context.version_base.loads_yml(),
        );
        let mut matched = Arc::unwrap_or_clone(matched_options(db, key));
        for (pattern, options) in patterns.iter().zip(&mut matched) {
            for name in search_path.store().options(&pattern.directory) {
                let option = format!("{}{name}", pattern.prefix);
                if matches_component(&pattern.name, name) && !options.contains(&option) {
                    options.push(option);
                }
            }
        }
        matched
    });
    let mut launches = vec![context];
    for (index, options) in indexes
        .into_iter()
        .zip(matched.iter().flat_map(|all| all.iter()))
        .filter(|(_, options)| !options.is_empty())
    {
        launches = launches
            .into_iter()
            .flat_map(|launch| {
                options.iter().map(move |option| {
                    let mut launch = launch.clone();
                    launch.overrides[index] = launch.overrides[index].with_value(option);
                    launch
                })
            })
            .collect();
    }
    for launch in &mut launches {
        launch.unexpanded_wildcards = launch
            .overrides
            .iter()
            .any(|item| is_group_key(&item.key) && item.value.as_deref().is_some_and(has_wildcard));
    }
    launches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::compose;
    use crate::compose::test_support::Fixture;
    use crate::config::NoOpenDocuments;
    use crate::context::project::load_project_file;
    use crate::context::{
        ContextOrigin, FileContext, FileContexts, WildcardOptions, file_contexts,
    };
    use crate::database::HydraDatabase;
    use crate::python::test_support::test_db;
    use crate::yaml::ContextDirectives;

    const BLOCK: &str =
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n";

    fn env(fixture: &Fixture) -> (HydraDatabase, PythonConfig) {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        (db, python)
    }

    /// A project whose block has `keys` after the config path and name, a primary config
    /// and the group `experiment` with two files.
    fn project(keys: &str) -> Fixture {
        let fixture = Fixture::with_launcher();
        fixture.write("hydrust.toml", &format!("{BLOCK}{keys}"));
        fixture.write("conf/config.yaml", "defaults:\n  - db: mysql\n");
        fixture.write("conf/db/mysql.yaml", "port: 3306\n");
        fixture.write(
            "conf/experiment/baseline.yaml",
            "# @package _global_\na: 1\n",
        );
        fixture.write("conf/experiment/large.yaml", "# @package _global_\na: 2\n");
        fixture
    }

    fn found(
        fixture: &Fixture,
        db: &HydraDatabase,
        python: PythonConfig,
        path: &str,
    ) -> FileContexts {
        let project = load_project_file(db, &fixture.path(".")).unwrap();
        file_contexts(
            db,
            python,
            &NoOpenDocuments,
            project.as_ref(),
            WildcardOptions::Expand,
            &fixture.path(path),
            &ContextDirectives::default(),
        )
    }

    /// The overrides of each context of `path`.
    fn launches_in(
        fixture: &Fixture,
        db: &HydraDatabase,
        python: PythonConfig,
        path: &str,
    ) -> Vec<String> {
        found(fixture, db, python, path)
            .contexts
            .iter()
            .map(|found| {
                let items: Vec<String> = found
                    .context
                    .overrides
                    .iter()
                    .map(Override::to_string)
                    .collect();
                items.join(" ")
            })
            .collect()
    }

    fn launches(fixture: &Fixture, path: &str) -> Vec<String> {
        let (db, python) = env(fixture);
        launches_in(fixture, &db, python, path)
    }

    #[test]
    fn the_primary_config_gets_one_launch_for_each_file_of_the_group() {
        let fixture = project("overrides = [\"+experiment=*\", \"db.port=1\"]\n");
        // Not configs, and not in the directory of the group.
        fixture.write("conf/experiment/notes.txt", "");
        fixture.write("conf/experiment/archive/old.yaml", "");

        let (db, python) = env(&fixture);
        let primary = found(&fixture, &db, python, "conf/config.yaml");

        assert_eq!(
            launches(&fixture, "conf/config.yaml"),
            [
                "+experiment=baseline db.port=1",
                "+experiment=large db.port=1"
            ]
        );
        let pattern = vec![
            Override::parse("+experiment=*").unwrap(),
            Override::parse("db.port=1").unwrap(),
        ];
        assert_eq!(primary.contexts.len(), 2);
        for found in &primary.contexts {
            let origin = ContextOrigin {
                pattern: Some(pattern.clone()),
                ..ContextOrigin::default()
            };
            assert_eq!(found.origin, origin);
        }
        // The file that the override selects has its own launch only.
        assert_eq!(
            launches(&fixture, "conf/experiment/large.yaml"),
            ["+experiment=large db.port=1"]
        );
        // The launch of an experiment file is one of the launches of the primary config.
        let experiment = found(&fixture, &db, python, "conf/experiment/large.yaml");
        assert_eq!(experiment.contexts[0].context, primary.contexts[1].context);
        assert_eq!(experiment.contexts[0].origin.pattern, None);
    }

    #[test]
    fn a_pattern_selects_by_name_and_two_patterns_multiply() {
        let fixture =
            project("overrides = [[\"+experiment=l*\"], [\"+experiment=*\", \"db=?ysql\"]]\n");
        fixture.write("conf/db/postgres.yaml", "port: 5432\n");

        assert_eq!(
            launches(&fixture, "conf/config.yaml"),
            [
                "+experiment=large",
                "+experiment=baseline db=mysql",
                "+experiment=large db=mysql"
            ]
        );
        // The other wildcard of the launch of an experiment file is expanded too.
        let fixture = project("overrides = [\"+experiment=*\", \"db=*\"]\n");
        fixture.write("conf/db/postgres.yaml", "port: 5432\n");
        assert_eq!(
            launches(&fixture, "conf/experiment/large.yaml"),
            [
                "+experiment=large db=mysql",
                "+experiment=large db=postgres"
            ]
        );
    }

    #[test]
    fn an_option_in_a_directory_of_the_group_keeps_its_prefix() {
        let fixture = project("overrides = [\"+experiment=nightly/*\"]\n");
        fixture.write("conf/experiment/nightly/full.yaml", "a: 3\n");

        assert_eq!(
            launches(&fixture, "conf/config.yaml"),
            ["+experiment=nightly/full"]
        );
    }

    #[test]
    fn an_option_that_several_roots_have_counts_once() {
        let fixture = project("config-dir = \"extra\"\noverrides = [\"+experiment=*\"]\n");
        fixture.write("extra/experiment/large.yaml", "a: 9\n");
        fixture.write("extra/experiment/tiny.yaml", "a: 0\n");

        assert_eq!(
            launches(&fixture, "conf/config.yaml"),
            [
                "+experiment=baseline",
                "+experiment=large",
                "+experiment=tiny"
            ]
        );
    }

    /// The roots of `hydra.searchpath` in the primary config are part of the launch.
    #[test]
    fn the_search_path_of_the_primary_config_is_listed() {
        let fixture = project("overrides = [\"+experiment=*\"]\n");
        fixture.write(
            "conf/config.yaml",
            "hydra:\n  searchpath:\n    - file://shared\n",
        );
        fixture.write("shared/experiment/remote.yaml", "a: 4\n");

        assert_eq!(
            launches(&fixture, "conf/config.yaml"),
            [
                "+experiment=baseline",
                "+experiment=large",
                "+experiment=remote"
            ]
        );
    }

    /// Hydra keeps a `.yml` name only below `version_base="1.2"`, and the option is then
    /// the whole file name.
    #[test]
    fn a_yml_file_is_an_option_only_where_the_launch_keeps_the_name() {
        for (argument, expected) in [
            (
                "",
                vec![
                    "+experiment=baseline",
                    "+experiment=large",
                    "+experiment=small.yml",
                ],
            ),
            (
                "version_base='1.2', ",
                vec!["+experiment=baseline", "+experiment=large"],
            ),
        ] {
            let fixture = project("");
            fixture.write(
                "hydrust.toml",
                "[[context]]\nmain = \"app:main\"\noverrides = [\"+experiment=*\"]\n",
            );
            fixture.write(
                "app.py",
                &format!(
                    "import hydra\n\n@hydra.main({argument}config_path='conf', config_name='config')\ndef main(cfg): ...\n"
                ),
            );
            fixture.write("conf/experiment/small.yml", "a: 5\n");

            assert_eq!(
                launches(&fixture, "conf/config.yaml"),
                expected,
                "{argument}"
            );
        }
    }

    /// Each fallback keeps the wildcard. The composition then skips the override, reports
    /// no error and is not complete.
    #[test]
    fn a_wildcard_that_is_not_expanded_stays_and_is_skipped() {
        let no_group = project("overrides = [\"scheduler=*\"]\n");
        let no_match = project("overrides = [\"+experiment=nightly_*\"]\n");
        let nested = project("overrides = [\"+experiment=*/full\"]\n");
        let unknown_root =
            project("config-dir = \"pkg://not_installed.conf\"\noverrides = [\"+scheduler=*\"]\n");
        let cases = [
            (&no_group, "scheduler=*"),
            (&no_match, "+experiment=nightly_*"),
            (&nested, "+experiment=*/full"),
            (&unknown_root, "+scheduler=*"),
        ];
        for (fixture, expected) in cases {
            let (db, python) = env(fixture);
            let primary = found(fixture, &db, python, "conf/config.yaml");
            assert_eq!(
                launches_in(fixture, &db, python, "conf/config.yaml"),
                [expected]
            );
            let [only] = primary.contexts.as_slice() else {
                panic!("{expected}");
            };
            assert_eq!(only.origin, ContextOrigin::default(), "{expected}");
            assert!(only.context.unexpanded_wildcards, "{expected}");

            let composition = compose(&db, python, &only.context);
            assert_eq!(composition.errors, [], "{expected}");
            assert!(!composition.is_complete(), "{expected}");
            assert!(composition.is_composed(), "{expected}");
        }
    }

    /// A value override is not a pattern, and a pattern with no match does not stop the
    /// other patterns from expanding.
    #[test]
    fn each_pattern_expands_on_its_own() {
        let fixture =
            project("overrides = [\"+experiment=*\", \"data.glob=*.csv\", \"db.prot=1\"]\n");
        let (db, python) = env(&fixture);
        let primary = found(&fixture, &db, python, "conf/config.yaml");
        assert_eq!(
            launches_in(&fixture, &db, python, "conf/config.yaml"),
            [
                "+experiment=baseline data.glob=*.csv db.prot=1",
                "+experiment=large data.glob=*.csv db.prot=1"
            ]
        );
        for FileContext { context, .. } in &primary.contexts {
            assert!(!context.unexpanded_wildcards);
            let composition = compose(&db, python, context);
            assert_ne!(composition.errors, []);
        }

        let fixture = project("overrides = [\"+experiment=*\", \"scheduler=*\"]\n");
        let (db, python) = env(&fixture);
        let primary = found(&fixture, &db, python, "conf/config.yaml");
        assert_eq!(
            launches_in(&fixture, &db, python, "conf/config.yaml"),
            [
                "+experiment=baseline scheduler=*",
                "+experiment=large scheduler=*"
            ]
        );
        assert!(
            primary
                .contexts
                .iter()
                .all(|found| found.context.unexpanded_wildcards)
        );
    }

    /// A root with no known directory does not stop the expansion from the other roots.
    /// Each launch is then not complete, because its search path is not.
    #[test]
    fn the_known_roots_are_listed_when_another_root_is_not_known() {
        let fixture =
            project("config-dir = \"pkg://not_installed.conf\"\noverrides = [\"+experiment=*\"]\n");
        let (db, python) = env(&fixture);

        let primary = found(&fixture, &db, python, "conf/config.yaml");

        assert_eq!(
            launches_in(&fixture, &db, python, "conf/config.yaml"),
            ["+experiment=baseline", "+experiment=large"]
        );
        for FileContext { context, .. } in &primary.contexts {
            assert!(!compose(&db, python, context).is_complete());
        }
    }
}
