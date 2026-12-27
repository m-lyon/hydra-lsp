//! Config composition: the search path Hydra looks for configs in, where the text of a
//! config comes from, and the resolution of defaults-list entries to config files.

mod composition;
mod defaults;
mod interpolation;
mod merge;
mod order;
mod resolver;
pub(crate) mod schema;
mod search_path;
mod source;
mod tree;
mod unknown;
mod value;
mod version_base;
mod view;

pub use composition::{
    Cause, ComposeError, ComposeErrorKind, ComposedConfig, ComposedTarget, Composition, Inclusion,
    NotComposed, OverrideFix, compose,
};
pub use defaults::{Resolution, ResolvedDefault, resolve_default};
pub(crate) use merge::HYDRA_KEY;
pub(crate) use order::option_list;
pub(crate) use resolver::{ResolverType, resolver_type};
pub(crate) use schema::{Assignment, EnumClass, StructuredClass, TypeHint, ValueType};
pub use schema::{ClassRef, PythonLocation};
pub(crate) use search_path::searchpath_override;
pub use search_path::{
    ConfigFile, ConfigLocation, ConfigSearchPath, ResolvedSearchPath, SearchPathRoot,
};
pub use source::{ConfigDocument, NoOpenDocuments, OpenDocuments, OpenSet, add_editor_document};
pub(crate) use source::{EditorOpen, create_editor_documents, path_key, same_path};
pub(crate) use tree::config_node;
pub use tree::{ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, ConfigId, Source};
pub use unknown::{Unknown, UnknownKind};
pub(crate) use value::split_top_level;
pub use version_base::{VersionBase, YML_EXTENSION};
pub(crate) use view::{NamedKey, select};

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
}

#[cfg(test)]
mod tests {
    //! Tests for the composition of a launch. The expected configs were checked against Hydra
    //! 1.3.2 (`hydra.compose`), with the key order that OmegaConf gives.

    use std::sync::Arc;

    use ruff_db::files::File;
    use salsa::Setter;
    use tower_lsp::lsp_types::{Position, Range};

    use super::composition::test_support::{composed, context, env, json};
    use super::test_support::Fixture;
    use super::{
        Cause, ComposeErrorKind, ComposedConfig, Composition, Inclusion, NotComposed, Source,
        VersionBase, add_editor_document, compose,
    };
    use crate::yaml::document::Document;

    fn range(line: u32, start: u32, end: u32) -> Range {
        Range::new(Position::new(line, start), Position::new(line, end))
    }

    /// The config of the launch, as JSON. The launch must have no error.
    fn config(fixture: &Fixture, primary: &str, overrides: &[&str]) -> String {
        let composition = composed(fixture, primary, overrides);
        assert_eq!(composition.errors, [], "{primary} {overrides:?}");
        assert_eq!(composition.not_composed, None, "{primary} {overrides:?}");
        json(&composition.root)
    }

    /// The messages of the errors of the launch.
    fn errors(fixture: &Fixture, primary: &str, overrides: &[&str]) -> Vec<String> {
        let launch = context(fixture, primary, overrides);
        composed(fixture, primary, overrides)
            .errors
            .iter()
            .map(|error| error.message(&launch.overrides))
            .collect()
    }

    /// The config paths of the launch, in merge order.
    fn merge_order(composition: &Composition) -> Vec<&str> {
        composition
            .merge_order
            .iter()
            .map(|id| composition.config(*id).config_path.as_str())
            .collect()
    }

    /// The path from the fixture, range and text of the scalar at `path`.
    fn supplied_by(
        fixture: &Fixture,
        composition: &Composition,
        path: &[&str],
    ) -> (String, Option<Range>) {
        let node = composition.get_path(path).expect("a node");
        described(fixture, composition, node.source)
    }

    fn described(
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
    fn app() -> Fixture {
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

    // --- The order of the defaults list ---

    #[test]
    fn composes_depth_first_with_an_implicit_self_at_the_end() {
        let fixture = app();

        let composition = composed(&fixture, "config", &[]);

        assert_eq!(
            merge_order(&composition),
            ["db/engine/innodb", "db/mysql", "server/apache", "config"]
        );
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"engine":{"kind":"innodb"},"port":1,"host":"localhost","pool":{"max":9,"min":1}},"server":{"name":"apache","tags":["x"]},"name":"app","tags":["a","b"]}"#
        );
        assert!(composition.is_complete());
        assert_eq!(composition.errors, []);
    }

    #[test]
    fn self_sets_where_the_content_of_a_config_goes() {
        let fixture = app();
        fixture.write(
            "conf/first.yaml",
            "defaults:\n  - _self_\n  - db: postgres\ndb:\n  port: 1\n  extra: 2\n",
        );
        fixture.write(
            "conf/middle.yaml",
            "defaults:\n  - db: postgres\n  - _self_\n  - server: nginx\ndb:\n  port: 1\nserver:\n  name: mine\n",
        );

        assert_eq!(
            config(&fixture, "first", &[]),
            r#"{"db":{"port":5432,"extra":2}}"#
        );
        assert_eq!(
            config(&fixture, "middle", &[]),
            r#"{"db":{"port":1},"server":{"name":"nginx"}}"#
        );
    }

    #[test]
    fn an_override_entry_changes_the_choice_of_a_group() {
        let fixture = app();
        fixture.write(
            "conf/train.yaml",
            "defaults:\n  - db: mysql\n  - experiment: baseline\nname: train\n",
        );
        fixture.write(
            "conf/same_list.yaml",
            "defaults:\n  - db: mysql\n  - override db: postgres\n",
        );

        let composition = composed(&fixture, "train", &[]);

        assert_eq!(composition.errors, []);
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"port":5432},"name":"train"}"#
        );
        let postgres = &composition.configs[composition.merge_order[0].index()];
        assert_eq!(postgres.config_path, "db/postgres");
        assert_eq!(
            postgres.choice,
            Some(Cause::Entry {
                path: fixture.path("conf/experiment/baseline.yaml"),
                range: range(2, 4, 26),
            })
        );
        assert_eq!(
            config(&fixture, "same_list", &[]),
            r#"{"db":{"port":5432}}"#
        );
    }

    #[test]
    fn an_optional_entry_with_no_file_and_a_null_option_add_nothing() {
        let fixture = app();
        fixture.write(
            "conf/optional.yaml",
            "defaults:\n  - optional db: oracle\n  - optional cache: redis\n  - server: null\n  - db: postgres\n  - override db: null\na: 1\n",
        );

        let composition = composed(&fixture, "optional", &[]);

        assert_eq!(json(&composition.root), r#"{"a":1}"#);
        assert_eq!(composition.errors, []);
        assert!(composition.is_complete());
    }

    #[test]
    fn a_list_of_options_loads_each_option() {
        let fixture = app();
        fixture.write("conf/list.yaml", "defaults:\n  - db: [mysql, postgres]\n");

        let composition = composed(&fixture, "list", &[]);

        assert_eq!(
            merge_order(&composition),
            ["db/engine/innodb", "db/mysql", "db/postgres", "list"]
        );
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"engine":{"kind":"innodb"},"port":5432,"host":"localhost","pool":{"max":9}}}"#
        );
        let postgres = composition
            .configs
            .iter()
            .find(|config| config.config_path == "db/postgres")
            .unwrap();
        assert_eq!(
            postgres.included_by,
            Inclusion::Entry {
                config: composition.merge_order[3],
                range: range(1, 16, 24),
                entry: range(1, 4, 25),
            }
        );
    }

    #[test]
    fn a_config_is_placed_at_its_package() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - db@backup.db: postgres\n  - server: apache\n  - shared/common\n  - shared/common@top\n  - experiment: local\n",
        );
        fixture.write(
            "conf/db/mysql.yaml",
            "defaults:\n  - base\n  - /shared/common\n  - /server@_here_: nginx\n  - /server@_global_.web: nginx\n  - engine@_group_.custom: innodb\nport: 3306\n",
        );
        fixture.write("conf/db/base.yaml", "user: root\n");
        fixture.write("conf/db/postgres.yaml", "defaults:\n  - base\nport: 5432\n");
        fixture.write("conf/db/engine/innodb.yaml", "kind: innodb\n");
        fixture.write("conf/shared/common.yaml", "common: true\n");
        fixture.write(
            "conf/server/apache.yaml",
            "# @package web.main\nname: apache\n",
        );
        fixture.write("conf/server/nginx.yaml", "name: nginx\n");
        fixture.write(
            "conf/experiment/local.yaml",
            "# @package _global_\nlocal: true\n",
        );

        assert_eq!(
            config(&fixture, "config", &[]),
            concat!(
                r#"{"db":{"user":"root","shared":{"common":true},"name":"nginx","engine":{"custom":{"kind":"innodb"}},"port":3306},"#,
                r#""web":{"name":"nginx","main":{"name":"apache"}},"#,
                r#""backup":{"db":{"user":"root","port":5432}},"#,
                r#""shared":{"common":true},"top":{"common":true},"local":true}"#
            )
        );
    }

    #[test]
    fn a_primary_config_in_a_group_is_placed_at_its_group() {
        let fixture = app();
        fixture.write(
            "conf/job/train.yaml",
            "defaults:\n  - /db: postgres\nsteps: 3\n",
        );
        fixture.write(
            "conf/job/global.yaml",
            "# @package _global_\ndefaults:\n  - /db: postgres\nsteps: 3\n",
        );

        assert_eq!(
            config(&fixture, "job/train", &[]),
            r#"{"job":{"db":{"port":5432},"steps":3}}"#
        );
        assert_eq!(
            config(&fixture, "job/global", &[]),
            r#"{"db":{"port":5432},"steps":3}"#
        );
    }

    /// Hydra makes a package from a group by turning each `/` into a `.`, so a config that is
    /// reached through `..` lands under empty keys unless it has a package of its own.
    #[test]
    fn a_config_above_the_root_lands_under_empty_keys() {
        let fixture = app();
        fixture.write("full/bench/x.yaml", "b: 2\n");
        fixture.write("full/bench/g.yaml", "# @package _global_\nb: 2\n");
        fixture.write("shared/base.yaml", "c: 3\n");
        fixture.write("shared/db/mysql.yaml", "port: 3306\n");
        fixture.write(
            "conf/one.yaml",
            "defaults:\n  - /../shared/base\n  - _self_\na: 1\n",
        );
        fixture.write(
            "conf/two.yaml",
            "defaults:\n  - /../shared/db: mysql\n  - _self_\na: 1\n",
        );
        fixture.write(
            "conf/three.yaml",
            "defaults:\n  - ../shared/db: mysql\n  - _self_\na: 1\n",
        );

        for (primary, expected) in [
            (
                "../full/bench/x",
                r#"{"":{"":{"":{"full":{"bench":{"b":2}}}}}}"#,
            ),
            ("../full/bench/g", r#"{"b":2}"#),
            ("one", r#"{"":{"":{"":{"shared":{"c":3}}}},"a":1}"#),
            (
                "two",
                r#"{"":{"":{"":{"shared":{"db":{"port":3306}}}}},"a":1}"#,
            ),
            (
                "three",
                r#"{"":{"":{"":{"shared":{"db":{"port":3306}}}}},"a":1}"#,
            ),
        ] {
            assert_eq!(config(&fixture, primary, &[]), expected, "{primary}");
        }
    }

    /// Hydra reads `_group_` and `_name_` in a header only below `version_base="1.2"`.
    #[test]
    fn group_and_name_in_a_header_follow_the_version_base() {
        let fixture = Fixture::new();
        fixture.write("conf/group.yaml", "defaults:\n  - model: resnet\n");
        fixture.write("conf/name.yaml", "defaults:\n  - model: vit\n");
        fixture.write("conf/model/resnet.yaml", "# @package _group_\ndepth: 50\n");
        fixture.write(
            "conf/model/vit.yaml",
            "# @package _group_._name_\ndepth: 12\n",
        );
        let (db, python) = env(&fixture);
        let of = |primary: &str, version_base| {
            let mut launch = context(&fixture, primary, &[]);
            launch.version_base = version_base;
            json(&compose(&db, python, &launch).root)
        };

        for legacy in [VersionBase::Compat, VersionBase::Unknown] {
            assert_eq!(of("group", legacy), r#"{"model":{"depth":50}}"#);
            assert_eq!(of("name", legacy), r#"{"model":{"vit":{"depth":12}}}"#);
        }
        assert_eq!(
            of("group", VersionBase::Current),
            r#"{"_group_":{"depth":50}}"#
        );
        assert_eq!(
            of("name", VersionBase::Current),
            r#"{"_group_":{"_name_":{"depth":12}}}"#
        );
    }

    // --- The merge ---

    #[test]
    fn merges_as_omegaconf_does() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - base\n  - _self_\nmapping:\n  b: 2\n  nested: {y: 2}\nlist: [3]\nscalar: new\nmissing: ???\nmissing_map: ???\nto_null: null\nto_scalar: 5\nto_map: {k: 1}\nadded: 1\n",
        );
        fixture.write(
            "conf/base.yaml",
            "mapping:\n  a: 1\n  nested: {x: 1}\nlist: [1, 2]\nscalar: old\nmissing: kept\nmissing_map: {k: 1}\nto_null: {k: 1}\nto_scalar: {k: 1}\nto_map: text\nonly_base: ${scalar}\nnested_defaults:\n  defaults: [1]\n",
        );

        assert_eq!(
            config(&fixture, "config", &[]),
            concat!(
                r#"{"mapping":{"a":1,"nested":{"x":1,"y":2},"b":2},"list":[3],"scalar":"new","#,
                r#""missing":"kept","missing_map":{"k":1},"to_null":null,"to_scalar":5,"#,
                r#""to_map":{"k":1},"only_base":"${scalar}","nested_defaults":{"defaults":[1]},"added":1}"#
            )
        );
    }

    #[test]
    fn applies_yaml_merge_keys() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            concat!(
                "common: &common {port: 1, host: a}\n",
                "other: &other {port: 5, user: root}\n",
                "nested: &nested {<<: *other, user: me}\n",
                "db: {host: x, <<: *common}\n",
                "list: {<<: [*common, *nested]}\n",
                "quoted: {\"<<\": *common}\n",
            ),
        );

        assert_eq!(
            config(&fixture, "config", &["db.port=2"]),
            concat!(
                r#"{"common":{"port":1,"host":"a"},"other":{"port":5,"user":"root"},"#,
                r#""nested":{"port":5,"user":"me"},"db":{"port":2,"host":"x"},"#,
                r#""list":{"port":1,"user":"me","host":"a"},"#,
                r#""quoted":{"<<":{"port":1,"host":"a"}}}"#
            )
        );
        assert_eq!(
            errors(&fixture, "config", &["db.prot=2"]),
            [
                "Hydra rejects the override `db.prot=2`: Could not override `db.prot`: the config has no such key. To add the key, use `+db.prot=2`"
            ]
        );
    }

    /// The messages of what is not known in the launch.
    fn unknown(composition: &Composition, overrides: &[&str]) -> Vec<String> {
        let overrides: Vec<_> = overrides
            .iter()
            .map(|text| crate::context::Override::parse(text).unwrap())
            .collect();
        composition
            .unknown
            .iter()
            .filter_map(|unknown| unknown.message(&overrides))
            .collect()
    }

    /// `primary` with `layer` merged onto it.
    fn layered(primary: &str, layer: &str) -> Fixture {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            &format!("defaults: [_self_, layer]\n{primary}"),
        );
        fixture.write("conf/layer.yaml", layer);
        fixture
    }

    /// OmegaConf merges the mapping into a copy of what the interpolation names.
    #[test]
    fn a_mapping_merges_onto_a_copy_of_the_target_of_an_interpolation() {
        let train = r#""train":{"root":"/d","batch":8}"#;
        for (primary, layer, expected) in [
            // The copy has the keys that the layer changed before it, and no others.
            (
                "val: ${train}",
                "train: {root: /e}\nval: {n: 1}",
                r#"{"train":{"root":"/e","batch":8},"val":{"root":"/e","batch":8,"n":1}}"#
                    .to_string(),
            ),
            (
                "val: ${train}",
                "val: {n: 1}\ntrain: {root: /e}",
                r#"{"train":{"root":"/e","batch":8},"val":{"root":"/d","batch":8,"n":1}}"#
                    .to_string(),
            ),
            (
                "val: ${b}\nb: ${train}",
                "val: {n: 1}",
                format!(r#"{{{train},"val":{{"root":"/d","batch":8,"n":1}},"b":"${{train}}"}}"#),
            ),
            (
                "g: {val: '${..train}', w: '${.x}', x: {y: 1}}",
                "g: {val: {n: 1}, w: {n: 2}}",
                format!(
                    r#"{{{train},"g":{{"val":{{"root":"/d","batch":8,"n":1}},"w":{{"y":1,"n":2}},"x":{{"y":1}}}}}}"#
                ),
            ),
            (
                "l: [{b: {c: 1}}]\nval: '${l[0].b}'",
                "val: {n: 1}",
                format!(r#"{{{train},"l":[{{"b":{{"c":1}}}}],"val":{{"c":1,"n":1}}}}"#),
            ),
            (
                "val: ${train}",
                "val: ???",
                format!(r#"{{{train},"val":{{"root":"/d","batch":8}}}}"#),
            ),
            // A target that is not a container is replaced.
            (
                "val: ${train.root}\nw: ${nope}\nname: run-${train.batch}",
                "val: {n: 1}\nw: {n: 2}\nname: {n: 3}",
                format!(r#"{{{train},"val":{{"n":1}},"w":{{"n":2}},"name":{{"n":3}}}}"#),
            ),
        ] {
            let fixture = layered(
                &format!("train: {{root: /d, batch: 8}}\n{primary}\n"),
                layer,
            );
            let composition = composed(&fixture, "config", &[]);
            assert!(composition.is_complete(), "{primary}");
            assert_eq!(json(&composition.root), expected, "{primary}");
        }
    }

    #[test]
    fn a_copied_value_keeps_its_source() {
        let fixture = layered("train: {root: /d}\nval: ${train}\n", "val: {n: 1}\n");
        let composition = composed(&fixture, "config", &[]);
        assert_eq!(
            supplied_by(&fixture, &composition, &["val", "root"]),
            ("conf/config.yaml".to_string(), Some(range(1, 14, 16)))
        );
        assert_eq!(
            supplied_by(&fixture, &composition, &["val", "n"]),
            ("conf/layer.yaml".to_string(), Some(range(0, 9, 10)))
        );
    }

    #[test]
    fn a_merge_onto_an_interpolation_that_is_not_resolved_hides_one_path() {
        for value in [
            "${my_resolver:1}",
            "${a.${name}}",
            "${loop}",
            "${val}",
            "${list}",
            "${hydra.run}",
        ] {
            let fixture = layered(
                &format!("val: {value}\nloop: ${{loop}}\nlist: [1]\nother: ${{val.x}}\nk: 1\n"),
                "val: {n: 1}\nother: {n: 1}\n",
            );
            let overrides = ["val.root=/x", "~val.root", "other.root=/x", "nope=2"];
            let composition = composed(&fixture, "config", &overrides);

            assert_eq!(
                unknown(&composition, &overrides),
                [
                    format!("'val' is not checked in the composed config: it merges onto '{value}', which hydrust does not resolve"),
                    "'other' is not checked in the composed config: it merges onto '${val.x}', which hydrust does not resolve".to_string(),
                ],
            );
            assert_eq!(
                composition.unknown[0].cause,
                Cause::Entry {
                    path: fixture.path("conf/layer.yaml"),
                    range: range(0, 0, 3),
                }
            );
            assert!(composition.is_mostly_known());
            assert_eq!(composition.errors.len(), 1, "{value}");
            assert_eq!(composition.errors[0].cause, Cause::Override(3));
            assert_eq!(
                json(&composition.known_root()),
                r#"{"val":"<other>","loop":"${loop}","list":[1],"other":"<other>","k":1,"nope":2}"#
            );
        }
    }

    #[test]
    fn a_delete_through_an_alias_of_a_hidden_value_is_not_an_error() {
        let fixture = layered("val: ${my_resolver:1}\nother: ${val}\n", "val: {n: 1}\n");
        let composition = composed(&fixture, "config", &["~other.root"]);
        assert_eq!(composition.errors, []);
        assert_eq!(composition.unknown.len(), 1);
        assert!(composition.is_mostly_known());
    }

    #[test]
    fn a_hidden_value_is_known_again_when_an_override_replaces_or_deletes_it() {
        let fixture = layered(
            "train: {batch: '${my_resolver:1}'}\n",
            "train: {batch: {n: 1}}\n",
        );
        for (item, expected) in [
            ("train.batch=x", r#"{"train":{"batch":"x"}}"#),
            ("train.batch=[1,2]", r#"{"train":{"batch":[1,2]}}"#),
            ("train=x", r#"{"train":"x"}"#),
            ("~train.batch", r#"{"train":{}}"#),
            ("~train", "{}"),
        ] {
            let composition = composed(&fixture, "config", &[item]);
            assert_eq!(composition.errors, [], "{item}");
            assert_eq!(composition.unknown, [], "{item}");
            assert_eq!(json(&composition.known_root()), expected, "{item}");
        }
        for item in ["train.batch={n: 2}", "train.batch.n=2", "train={k: 1}"] {
            let composition = composed(&fixture, "config", &[item]);
            assert_eq!(composition.unknown.len(), 1, "{item}");
        }
    }

    #[test]
    fn a_hidden_value_is_known_again_when_a_later_config_replaces_it() {
        for (value, unknown) in [("x", 0), ("[1]", 0), ("???", 1), ("{k: 1}", 1)] {
            let fixture = layered("", "val: {n: 1}\n");
            fixture.write(
                "conf/config.yaml",
                "defaults: [_self_, layer, last]\nval: ${my_resolver:1}\n",
            );
            fixture.write("conf/last.yaml", &format!("val: {value}\n"));
            let composition = composed(&fixture, "config", &[]);
            assert_eq!(composition.unknown.len(), unknown, "{value}");
        }
    }

    /// OmegaConf merges an override into the target of the interpolation only when the
    /// mapping of the override is above the interpolation.
    #[test]
    fn an_override_merges_onto_a_nested_interpolation() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "x: {c: 0, d: 1}\na: {b: \"${x}\"}\n");

        for merge in ["++a={b: {c: 1}}", "+a={b: {c: 1}}", "a={b: {c: 1}}"] {
            assert_eq!(
                config(&fixture, "config", &[merge, "a.b.d=2"]),
                r#"{"x":{"c":0,"d":1},"a":{"b":{"c":1,"d":2}}}"#,
                "{merge}"
            );
        }

        let rejected: [&[&str]; 6] = [
            &["a.b.d=2"],
            &["+a.b.d=2"],
            &["++a.b.c=1", "a.b.d=2"],
            &["++a.b={c: 1}", "a.b.d=2"],
            &["++a={b: 5}", "a.b.d=2"],
            &["++a={n: {c: 1}}", "a.n.d=2"],
        ];
        for overrides in rejected {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors.len(), 1, "{overrides:?}");
            assert!(composition.is_complete(), "{overrides:?}");
        }
    }

    #[test]
    fn a_delete_through_an_interpolation_deletes_from_its_target() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "train: {root: /d, batch: 8}\nval: ${train}\nr: ${my_resolver:1}\n",
        );

        assert_eq!(
            config(&fixture, "config", &["~val.root"]),
            r#"{"train":{"batch":8},"val":"${train}","r":"${my_resolver:1}"}"#
        );
        for overrides in [
            &["~val.nope"][..],
            &["~val.root=/x"],
            &["~val.root", "~train.root"],
        ] {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors.len(), 1, "{overrides:?}");
            assert!(composition.is_complete(), "{overrides:?}");
        }

        let overrides = ["~r.root", "nope=1"];
        let composition = composed(&fixture, "config", &overrides);
        assert_eq!(composition.errors, []);
        assert!(!composition.is_mostly_known());
        assert_eq!(
            unknown(&composition, &overrides),
            [
                "The composed config is not fully checked: the override '~r.root' goes through an interpolation that hydrust does not resolve"
            ]
        );
    }

    #[test]
    fn each_part_that_is_not_read_has_a_reason() {
        let fixture = app();
        fixture.write("conf/list.yaml", "[1, 2]\n");
        fixture.write("conf/cycle.yaml", "defaults: [cycle]\n");
        let entry = Cause::Entry {
            path: fixture.path("conf/partial.yaml"),
            range: Range::default(),
        };
        for (default, overrides, cause, reason) in [
            (
                "db: mysql",
                &["db=*"][..],
                Cause::Override(0),
                "the override 'db=*' is not expanded",
            ),
            (
                "db: mysql",
                &["+model/encoder=vit"],
                Cause::Override(0),
                "hydrust does not find the config group of the override '+model/encoder=vit'",
            ),
            (
                "db: ${name}",
                &[],
                entry.clone(),
                "hydrust does not resolve '${name}' in a defaults list",
            ),
            (
                "${name}/x",
                &[],
                entry.clone(),
                "hydrust does not resolve '${name}/x' in a defaults list",
            ),
            (
                "{db: mysql, a: b}",
                &[],
                entry.clone(),
                "hydrust cannot read this defaults-list entry",
            ),
            (
                "list",
                &[],
                entry.clone(),
                "the config 'list' is not a mapping",
            ),
        ] {
            fixture.write(
                "conf/partial.yaml",
                &format!("defaults:\n  - {default}\nname: app\n"),
            );
            let composition = composed(&fixture, "partial", overrides);

            assert_eq!(
                unknown(&composition, overrides),
                [format!(
                    "The composed config is not fully checked: {reason}"
                )]
            );
            let expected = match cause {
                Cause::Entry { path, .. } => Cause::Entry {
                    path,
                    range: range(1, 4, 4 + default.len() as u32),
                },
                cause => cause,
            };
            assert_eq!(composition.unknown[0].cause, expected, "{default}");
            assert!(!composition.is_mostly_known());
        }

        let composition = composed(&fixture, "cycle", &[]);
        assert_eq!(
            unknown(&composition, &[]),
            ["The composed config is not fully checked: the config 'cycle' includes itself"]
        );
        // These have a diagnostic of their own.
        for overrides in [["db=oracle"], ["db=null"]] {
            let composition = composed(&fixture, "config", &overrides);
            assert!(!composition.is_complete());
            assert_eq!(unknown(&composition, &overrides), [""; 0]);
        }
    }

    #[test]
    fn each_value_keeps_the_file_and_range_that_supplied_it() {
        let fixture = app();
        let composition = composed(&fixture, "config", &[]);
        let source = |path: &[&str]| supplied_by(&fixture, &composition, path);

        assert_eq!(
            source(&["db", "port"]),
            ("conf/config.yaml".to_string(), Some(range(5, 8, 9)))
        );
        assert_eq!(
            source(&["db", "host"]),
            ("conf/db/mysql.yaml".to_string(), Some(range(3, 6, 15)))
        );
        assert_eq!(
            source(&["db", "engine", "kind"]),
            (
                "conf/db/engine/innodb.yaml".to_string(),
                Some(range(0, 6, 12))
            )
        );
        // A list is replaced as a whole, with its items.
        assert_eq!(
            source(&["tags"]),
            ("conf/config.yaml".to_string(), Some(range(7, 6, 12)))
        );
        let tags = composition.get_path(&["tags"]).unwrap().items().unwrap();
        assert_eq!(
            described(&fixture, &composition, tags[1].source),
            ("conf/config.yaml".to_string(), Some(range(7, 10, 11)))
        );

        // The key of a scalar is where the winning value is written.
        let port = composition
            .get_path(&["db"])
            .unwrap()
            .entry("port")
            .unwrap();
        assert_eq!(
            described(&fixture, &composition, port.key_source),
            ("conf/config.yaml".to_string(), Some(range(5, 2, 6)))
        );
    }

    #[test]
    fn a_mapping_keeps_the_files_that_added_keys_to_it() {
        let fixture = app();
        let composition = composed(&fixture, "config", &[]);
        let sources = |path: &[&str]| -> Vec<String> {
            let mapping = composition.get_path(path).unwrap().mapping().unwrap();
            mapping
                .sources
                .iter()
                .map(|source| described(&fixture, &composition, *source).0)
                .collect()
        };

        // `db` is the package of `engine/innodb` and of `mysql`, and a key of the primary.
        assert_eq!(
            sources(&["db"]),
            [
                "conf/db/engine/innodb.yaml",
                "conf/db/mysql.yaml",
                "conf/config.yaml"
            ]
        );
        assert_eq!(
            sources(&["db", "pool"]),
            ["conf/db/mysql.yaml", "conf/config.yaml"]
        );
        assert_eq!(sources(&["db", "engine"]), ["conf/db/engine/innodb.yaml"]);
        let pool = composition.get_path(&["db", "pool"]).unwrap();
        assert_eq!(
            described(&fixture, &composition, pool.mapping().unwrap().sources[1]),
            ("conf/config.yaml".to_string(), Some(range(6, 8, 16)))
        );
    }

    // --- Overrides ---

    #[test]
    fn group_overrides_change_add_and_remove_a_choice() {
        let fixture = app();
        fixture.write(
            "conf/two.yaml",
            "defaults:\n  - db: mysql\n  - db@backup.db: mysql\n",
        );

        // `group=option`
        assert_eq!(
            config(&fixture, "config", &["db=postgres"]),
            r#"{"db":{"port":1,"pool":{"min":1}},"server":{"name":"apache","tags":["x"]},"name":"app","tags":["a","b"]}"#
        );
        // `+group=option` goes after the content of the primary config.
        assert_eq!(
            config(&fixture, "config", &["+experiment=baseline"]),
            r#"{"db":{"port":1,"pool":{"min":1}},"server":{"name":"apache","tags":["x"]},"name":"baseline","tags":["a","b"]}"#
        );
        // `~group` and `~group=option`
        assert_eq!(
            config(&fixture, "config", &["~db", "~server=apache"]),
            r#"{"name":"app","db":{"port":1,"pool":{"min":1}},"tags":["a","b"]}"#
        );
        // `group@package=option`
        assert_eq!(
            config(&fixture, "two", &["db@backup.db=postgres"]),
            r#"{"db":{"engine":{"kind":"innodb"},"port":3306,"host":"localhost","pool":{"max":9}},"backup":{"db":{"port":5432}}}"#
        );
        assert_eq!(
            config(&fixture, "two", &["~db@backup.db"]),
            r#"{"db":{"engine":{"kind":"innodb"},"port":3306,"host":"localhost","pool":{"max":9}}}"#
        );
        // `+group@package=option` and a list of options
        assert_eq!(
            config(&fixture, "two", &["+server@web=nginx", "db=[postgres]"]),
            r#"{"db":{"port":5432},"backup":{"db":{"engine":{"kind":"innodb"},"port":3306,"host":"localhost","pool":{"max":9}}},"web":{"name":"nginx"}}"#
        );
    }

    #[test]
    fn a_group_override_is_recorded_on_the_config_it_selects() {
        let fixture = app();

        let composition = composed(&fixture, "config", &["db=postgres", "+experiment=baseline"]);

        let by_path = |config_path: &str| -> &ComposedConfig {
            composition
                .configs
                .iter()
                .find(|config| config.config_path == config_path)
                .unwrap()
        };
        let postgres = by_path("db/postgres");
        assert_eq!(postgres.choice, Some(Cause::Override(0)));
        assert!(matches!(postgres.included_by, Inclusion::Entry { .. }));
        let baseline = by_path("experiment/baseline");
        assert_eq!(baseline.included_by, Inclusion::Override(1));
        assert_eq!(baseline.package, "");
    }

    #[test]
    fn key_overrides_set_add_force_and_delete_a_value() {
        let fixture = app();
        let all = [
            "db.port=7",
            "+db.user=root",
            "++db.host=remote",
            "++db.pool.idle=2",
            "+limits={cpu: 2, tags: [x, y]}",
            "++db.pool={max: 5}",
            "tags.0=z",
            "~server.tags",
            "name=null",
            "+name=other",
        ];

        let composition = composed(&fixture, "config", &all);

        assert_eq!(composition.errors, []);
        assert_eq!(
            json(&composition.root),
            concat!(
                r#"{"db":{"engine":{"kind":"innodb"},"port":7,"host":"remote","pool":{"max":5,"min":1,"idle":2},"user":"root"},"#,
                r#""server":{"name":"apache"},"name":"other","tags":["z","b"],"limits":{"cpu":2,"tags":["x","y"]}}"#
            )
        );
    }

    #[test]
    fn a_value_from_an_override_has_the_override_as_its_source() {
        let fixture = app();

        let composition = composed(
            &fixture,
            "config",
            &["db.port=7", "+limits={cpu: 2}", "++db.pool={max: 5}"],
        );

        let source = |path: &[&str]| composition.get_path(path).unwrap().source;
        assert_eq!(source(&["db", "port"]), Source::Override(0));
        assert_eq!(source(&["limits"]), Source::Override(1));
        assert_eq!(source(&["limits", "cpu"]), Source::Override(1));
        assert_eq!(source(&["db", "pool", "max"]), Source::Override(2));
        let db = composition.get_path(&["db"]).unwrap();
        assert_eq!(db.entry("port").unwrap().key_source, Source::Override(0));
        assert_eq!(composition.location(source(&["db", "port"])), None);
        // The mapping keeps its files, and the override that added keys to it.
        let pool = composition.get_path(&["db", "pool"]).unwrap();
        assert_eq!(
            pool.mapping().unwrap().sources.last(),
            Some(&Source::Override(2))
        );
        assert!(matches!(pool.source, Source::File { .. }));
        assert!(matches!(
            source(&["db", "pool", "min"]),
            Source::File { .. }
        ));
    }

    // --- Opaque parts ---

    #[test]
    fn the_hydra_package_adds_no_keys_and_causes_no_error() {
        let fixture = app();
        fixture.write(
            "conf/job.yaml",
            "defaults:\n  - db: postgres\n  - settings: dirs\n  - override hydra/job_logging: colorlog\n  - override /hydra/launcher: joblib\nhydra:\n  run:\n    dir: out\nname: job\n",
        );
        fixture.write(
            "conf/settings/dirs.yaml",
            "# @package hydra.sweep\ndir: multirun\n",
        );

        let composition = composed(
            &fixture,
            "job",
            &[
                "hydra.run.dir=elsewhere",
                "hydra/launcher=submitit",
                "+hydra.job.name=x",
                "~hydra.sweep",
                "hydra.missing.key=1",
            ],
        );

        assert_eq!(composition.errors, []);
        assert_eq!(
            json(&composition.root),
            r#"{"db":{"port":5432},"name":"job"}"#
        );
        assert!(composition.is_complete());
    }

    #[test]
    fn a_config_that_config_store_can_supply_is_opaque() {
        let fixture = app();
        fixture.write(
            "conf/store.yaml",
            "defaults:\n  - base_schema\n  - model: resnet\n  - db: mysql\nname: store\n",
        );

        // An override that the unread config can make valid is not an error.
        let launches: [&[&str]; 4] = [
            &[],
            &["optimizer=adam"],
            &["~experiment"],
            &["missing.key=1"],
        ];
        for overrides in launches {
            let composition = composed(&fixture, "store", overrides);
            assert_eq!(composition.errors, [], "{overrides:?}");
            assert!(!composition.is_complete(), "{overrides:?}");
            assert_eq!(
                composition.get_path(&["name"]).map(json),
                Some(r#""store""#.to_string())
            );
        }
        // A group with a package that no root has is a `ConfigStore` group to Hydra.
        let composition = composed(&fixture, "config", &["scheduler@sched=cosine"]);
        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
    }

    #[test]
    fn an_override_that_can_add_a_config_store_group_is_opaque() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "name: app\nmodel: {hidden: 8}\n");

        let opaque: [&[&str]; 2] = [
            &["+model/encoder=vit", "model.encoder.depth=3"],
            &["+db=mysql", "db.port=1"],
        ];
        for overrides in opaque {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors, [], "{overrides:?}");
            assert!(!composition.is_complete(), "{overrides:?}");
        }

        let rejected: [&[&str]; 4] = [
            &["model.hiden=3"],
            &["+name=other"],
            &["+db=mysql", "model.hiden=3"],
            &["+db={host: a}", "db.port=1"],
        ];
        for overrides in rejected {
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.errors.len(), 1, "{overrides:?}");
            assert!(composition.is_complete(), "{overrides:?}");
        }
    }

    #[test]
    fn a_defaults_entry_that_is_not_read_is_opaque() {
        let fixture = app();
        fixture.write(
            "conf/old.yaml",
            "defaults:\n  - {db: mysql, optional: true}\n  - server: apache\n",
        );

        let composition = composed(&fixture, "old", &["db=postgres", "db.port=1"]);

        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
    }

    #[test]
    fn an_interpolation_stays_as_text_and_makes_an_entry_opaque() {
        let fixture = app();
        fixture.write(
            "conf/dynamic.yaml",
            "defaults:\n  - db: mysql\n  - server: ${db}_server\n  - experiment/${name}\nurl: ${db.host}:${db.port}\n",
        );

        let composition = composed(&fixture, "dynamic", &["experiment=baseline"]);

        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
        assert_eq!(
            merge_order(&composition),
            ["db/engine/innodb", "db/mysql", "dynamic"]
        );
        assert_eq!(
            composition.get_path(&["url"]).map(json),
            Some(r#""${db.host}:${db.port}""#.to_string())
        );
    }

    #[test]
    fn a_sweep_function_makes_the_launch_not_analysable() {
        let fixture = app();
        for (text, function) in [
            ("db.port=range(1,5)", "range"),
            ("db=choice(mysql,postgres)", "choice"),
            ("db=glob(*)", "glob"),
        ] {
            let composition = composed(&fixture, "config", &["name=x", text]);

            assert_eq!(
                composition.not_composed,
                Some(NotComposed::SweepFunction {
                    index: 1,
                    function: function.to_string()
                }),
                "{text}"
            );
            assert_eq!(composition.errors, []);
            assert!(composition.configs.is_empty());
            assert_eq!(json(&composition.root), "{}");
        }
    }

    #[test]
    fn a_launch_with_no_primary_config_is_not_composed() {
        let fixture = app();
        let (db, python) = env(&fixture);
        let mut launch = context(&fixture, "absent", &[]);

        assert_eq!(
            compose(&db, python, &launch).not_composed,
            Some(NotComposed::PrimaryNotFound)
        );
        launch.primary_config = None;
        assert_eq!(
            compose(&db, python, &launch).not_composed,
            Some(NotComposed::NoPrimary)
        );
    }

    // --- Errors ---

    #[test]
    fn reports_an_override_of_a_group_that_no_defaults_list_selects() {
        let fixture = app();
        fixture.write(
            "conf/train.yaml",
            "defaults:\n  - db: mysql\n  - experiment: nested\n",
        );
        // With no `# @package _global_`, the entry overrides `db` at the package `experiment.db`.
        fixture.write(
            "conf/experiment/nested.yaml",
            "defaults:\n  - override /db: postgres\n",
        );
        fixture.write(
            "conf/early.yaml",
            "defaults:\n  - experiment: baseline\n  - db: mysql\n",
        );

        let composition = composed(&fixture, "config", &["experiment=baseline"]);
        assert_eq!(
            composition.errors[0].kind,
            ComposeErrorKind::OverrideWithoutDefault {
                key: "experiment".to_string(),
                selected_later: false,
                fix: None,
            }
        );
        assert_eq!(composition.errors[0].cause, Cause::Override(0));
        assert_eq!(
            errors(&fixture, "config", &["experiment=baseline"]),
            [
                "Hydra rejects the override `experiment=baseline`: Could not override `experiment`: no defaults list selects this config group. To add the group, use `+experiment=baseline`"
            ]
        );
        assert_eq!(
            errors(&fixture, "config", &["db@backup=postgres"]),
            [
                "Hydra rejects the override `db@backup=postgres`: Could not override `db@backup`: no defaults list selects this config group. To add the group, use `+db@backup=postgres`"
            ]
        );

        // An `override` entry of a defaults list.
        let composition = composed(&fixture, "train", &[]);
        assert_eq!(
            composition.errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/experiment/nested.yaml"),
                range: range(1, 4, 26),
            }
        );
        assert_eq!(
            errors(&fixture, "train", &[]),
            [
                "Hydra rejects this runtime context: Could not override `db@experiment.db`: no defaults list selects this config group at the package `experiment.db`. An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `db`"
            ]
        );
        // Hydra reads a list from its last entry: the `db` entry is read after the experiment.
        assert_eq!(
            errors(&fixture, "early", &[]),
            [
                "Hydra rejects this runtime context: Could not override `db`: the entry that selects this config group is below the config that holds the `override` entry. Hydra reads a defaults list from its last entry, so the config with the `override` entry must be below"
            ]
        );
    }

    /// The message names only a change that makes the entry match a selected group.
    #[test]
    fn suggests_the_change_that_makes_an_override_entry_match() {
        const HEADER: &str = "# @package _global_\n";
        const PREFIX: &str = "Hydra rejects this runtime context: Could not override ";
        const SELECTS: &str = "no defaults list selects this config group";
        const RELATIVE: &str =
            "A group with no leading `/` is read from the group of its own config; write `/db`";
        let cases = [
            // The header is there, and the `/` is missing.
            (
                HEADER,
                "db",
                "+experiment=nested",
                format!(
                    "`experiment/db@db`: {SELECTS} at the package `db`. {RELATIVE} to override `db`"
                ),
            ),
            // Both are missing.
            (
                "",
                "db",
                "+experiment=nested",
                format!(
                    "`experiment/db`: {SELECTS}. {RELATIVE} and put `# @package _global_` in this config to override `db`"
                ),
            ),
            // Another header does not help, and `_global_` does.
            (
                "# @package foo\n",
                "/db",
                "+experiment=nested",
                format!(
                    "`db@foo.db`: {SELECTS} at the package `foo.db`. An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `db`"
                ),
            ),
            // The package of the launch replaces the header.
            (
                HEADER,
                "/db",
                "+experiment@foo=nested",
                format!("`db@foo.db`: {SELECTS} at the package `foo.db`"),
            ),
            // No change makes these entries match.
            (
                HEADER,
                "/db@backup",
                "+experiment=nested",
                format!("`db@backup`: {SELECTS} at the package `backup`"),
            ),
            (
                "",
                "/cache",
                "+experiment=nested",
                format!("`cache@experiment.cache`: {SELECTS} at the package `experiment.cache`"),
            ),
        ];
        for (header, group, launch, expected) in cases {
            let fixture = app();
            fixture.write(
                "conf/experiment/nested.yaml",
                &format!("{header}defaults:\n  - override {group}: postgres\n"),
            );
            assert_eq!(
                errors(&fixture, "config", &[launch]),
                [format!("{PREFIX}{expected}")],
                "{header:?} {group} {launch}"
            );
        }
    }

    #[test]
    fn reports_a_group_that_is_selected_twice() {
        let fixture = app();
        fixture.write(
            "conf/twice.yaml",
            "defaults:\n  - db: mysql\n  - db: postgres\n",
        );
        fixture.write(
            "conf/across.yaml",
            "defaults:\n  - db: mysql\n  - experiment: plain\n",
        );
        fixture.write(
            "conf/experiment/plain.yaml",
            "# @package _global_\ndefaults:\n  - /db: postgres\n",
        );

        // `+group=option` for a group that is there already: the override is the cause.
        let composition = composed(&fixture, "config", &["+db=postgres"]);
        assert_eq!(composition.errors.len(), 1);
        assert_eq!(composition.errors[0].cause, Cause::Override(0));
        assert_eq!(
            errors(&fixture, "config", &["+db=postgres"]),
            [
                "Hydra rejects the override `+db=postgres`: The defaults list selects the config group `db` more than once. To change its option, use `db=postgres`"
            ]
        );

        // Two entries of one list: the later entry is the cause.
        let composition = composed(&fixture, "twice", &[]);
        assert_eq!(
            composition.errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/twice.yaml"),
                range: range(2, 4, 16),
            }
        );
        assert_eq!(
            errors(&fixture, "twice", &[]),
            [
                "Hydra rejects this runtime context: The defaults list selects the config group `db` more than once. To change its option, use an `override` entry, or give the second one another package"
            ]
        );

        // Entries of two files: the entry that Hydra reads second is the cause.
        let composition = composed(&fixture, "across", &[]);
        assert_eq!(
            composition.errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/across.yaml"),
                range: range(1, 4, 13),
            }
        );
        // The same group at another package is not a duplicate.
        assert_eq!(
            errors(&fixture, "config", &["+db@backup=postgres"]),
            [""; 0]
        );
    }

    #[test]
    fn reports_an_override_that_selects_a_config_that_does_not_exist() {
        let fixture = app();
        fixture.write("conf/db/sqlite.yml", "port: 0\n");

        for (text, config_path) in [
            ("db=oracle", "db/oracle"),
            ("+experiment=none", "experiment/none"),
        ] {
            let composition = composed(&fixture, "config", &[text]);
            assert_eq!(composition.errors.len(), 1, "{text}");
            assert_eq!(composition.errors[0].cause, Cause::Override(0));
            assert!(
                matches!(&composition.errors[0].kind, ComposeErrorKind::ConfigNotFound { config_path: found, .. } if found == config_path),
                "{text}"
            );
            assert!(!composition.is_complete());
        }
        assert_eq!(
            errors(&fixture, "config", &["db=oracle"]),
            [
                "Hydra rejects the override `db=oracle`: Could not find the config `db/oracle`: the config group `db` has no such option"
            ]
        );
        // From `version_base="1.2"`, Hydra adds `.yaml` to a `.yml` name.
        assert_eq!(
            errors(&fixture, "config", &["db=sqlite.yml"]),
            [
                "Hydra rejects the override `db=sqlite.yml`: Could not find the config `db/sqlite.yml`: the config group `db` has no such option. Hydra adds `.yaml` to a `.yml` name from `version_base=\"1.2\"`: rename the file to `.yaml`"
            ]
        );
    }

    #[test]
    fn names_an_override_whose_option_is_in_a_group_that_does_not_exist() {
        let fixture = app();

        let overrides = ["+experiment=[sub/missing]"];
        let composition = composed(&fixture, "config", &overrides);
        assert!(composition.errors.is_empty());
        assert_eq!(
            unknown(&composition, &overrides),
            [
                "The composed config is not fully checked: hydrust does not find the config group of the override '+experiment=[sub/missing]'"
            ]
        );
    }

    #[test]
    fn reports_the_other_launches_that_hydra_rejects() {
        let fixture = app();
        fixture.write("conf/required.yaml", "defaults:\n  - db: ???\n");

        assert_eq!(
            errors(&fixture, "config", &["~experiment"]),
            [
                "Hydra rejects the override `~experiment`: Could not delete `experiment`: no defaults list selects this config group"
            ]
        );
        assert_eq!(
            errors(&fixture, "config", &["~db=postgres"]),
            [
                "Hydra rejects the override `~db=postgres`: Could not delete `db=postgres`: no defaults list selects this option"
            ]
        );
        assert_eq!(
            errors(&fixture, "required", &[]),
            [
                "Hydra rejects this runtime context: No option is selected for `db`: add `db=<option>` to the runtime context"
            ]
        );
        assert_eq!(
            composed(&fixture, "required", &[]).errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/required.yaml"),
                range: range(1, 4, 11),
            }
        );
        assert_eq!(errors(&fixture, "required", &["db=postgres"]), [""; 0]);
        // The skipped override can select the option.
        let (db, python) = env(&fixture);
        let mut skipped = context(&fixture, "required", &["db=*"]);
        skipped.unexpanded_wildcards = true;
        let composition = compose(&db, python, &skipped);
        assert_eq!(composition.errors, []);
        assert!(!composition.is_complete());
        fixture.write(
            "conf/order.yaml",
            "defaults:\n  - override db: postgres\n  - db: mysql\n  - _self_\n",
        );
        assert_eq!(
            errors(&fixture, "order", &[]),
            [
                "Hydra rejects this runtime context: The `override` entry for `db` is above another entry of the defaults list. Put the `override` entries at the end of the list"
            ]
        );
        assert_eq!(
            composed(&fixture, "order", &[]).errors[0].cause,
            Cause::Entry {
                path: fixture.path("conf/order.yaml"),
                range: range(1, 4, 25),
            }
        );
        assert_eq!(
            errors(
                &fixture,
                "config",
                &[
                    "db.prot=7",
                    "name.first=x",
                    "+name=other",
                    "~db.user",
                    "~name=null"
                ]
            ),
            [
                "Hydra rejects the override `db.prot=7`: Could not override `db.prot`: the config has no such key. To add the key, use `+db.prot=7`",
                "Hydra rejects the override `name.first=x`: Could not override `name.first`: the config has no such key. To add the key, use `+name.first=x`",
                "Hydra rejects the override `+name=other`: Could not add `name`: the config has this key. To change its value, use `name=other`, or `++name=other` to add or change",
                "Hydra rejects the override `~db.user`: Could not delete `db.user`: the config has no such key",
            ]
        );
    }

    #[test]
    fn reports_a_delete_that_names_another_value() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "name: app\nquoted: \"3\"\nint: 3\noctal: 010\nfloat: 1e3\nyes: yes\n\"on\": on\nempty: \"\"\n",
        );

        for (text, written, value) in [
            ("~name=other", "other", "app"),
            ("~name='null'", "'null'", "app"),
            ("~name=", "''", "app"),
            ("~int=4", "4", "3"),
            ("~int='3'", "'3'", "3"),
            ("~int=3.5", "3.5", "3"),
            ("~quoted=3", "3", "'3'"),
            ("~octal=10", "10", "8"),
            ("~float=1001", "1001", "1e3"),
            ("~on=yes", "yes", "true"),
            ("~on=false", "false", "true"),
            ("~empty=x", "x", "''"),
        ] {
            let key = text[1..].split('=').next().unwrap();
            assert_eq!(
                errors(&fixture, "config", &[text]),
                [format!(
                    "Hydra rejects the override `{text}`: Could not delete `{key}={written}`: the value of this key is `{value}`. To delete the key, use `~{key}`"
                )]
            );
        }
        assert_eq!(
            errors(&fixture, "config", &["~name=other", "name=x"]).len(),
            1
        );
    }

    #[test]
    fn a_delete_that_names_the_same_value_deletes_the_key() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "name: app\nquoted: \"3\"\nint: 3\none: 1\noctal: 010\nfloat: 1e3\n\"on\": on\nempty: \"\"\n",
        );

        for text in [
            "~name",
            "~name=app",
            "~name='app'",
            "~name=null",
            "~quoted='3'",
            "~int=3",
            "~int=3.0",
            "~one=true",
            "~octal=8",
            "~float=1000",
            "~on=true",
            "~on=1",
            "~empty=",
            "~empty=''",
        ] {
            let composition = composed(&fixture, "config", &[text]);
            let key = text[1..].split('=').next().unwrap();
            assert_eq!(composition.errors, [], "{text}");
            assert_eq!(composition.get_path(&[key]), None, "{text}");
        }
    }

    /// Hydra rejects some of these. hydrust does not compare the values.
    #[test]
    fn a_delete_with_a_value_that_is_not_compared_is_not_reported() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "name: app\ninterpolated: ${name}\npartial: pre-${name}\nlist: [1, 2]\nmapping: {c: 0}\ncomma: a,b\nbackslash: 'a\\b'\nnot_a_number: .nan\n",
        );

        for text in [
            "~interpolated=app",
            "~partial=pre-app",
            "~name=${interpolated}",
            "~name=str(app)",
            "~name=[app]",
            "~name=app,other",
            "~list=[1,2]",
            "~list=[1]",
            "~mapping={c: 0}",
            "~mapping=1",
            "~comma=a\\,b",
            "~backslash=a\\\\b",
            "~backslash='a\\b'",
            "~not_a_number=nan",
        ] {
            assert_eq!(errors(&fixture, "config", &[text]), [""; 0], "{text}");
        }
    }

    #[test]
    fn reports_a_second_self_entry() {
        let fixture = Fixture::new();
        fixture.write("conf/db/mysql.yaml", "port: 1\n");
        fixture.write(
            "conf/twice.yaml",
            "defaults:\n  - _self_\n  - db: mysql\n  - _self_\nname: app\n",
        );
        fixture.write(
            "conf/three_times.yaml",
            "defaults: [_self_, _self_, _self_]\n",
        );
        fixture.write(
            "conf/nested.yaml",
            "defaults:\n  - cache: twice\n  - _self_\n",
        );
        fixture.write(
            "conf/cache/twice.yaml",
            "defaults:\n  - _self_\n  - _self_\nttl: 1\n",
        );
        fixture.write(
            "conf/once_each.yaml",
            "defaults:\n  - _self_\n  - cache: once\n",
        );
        fixture.write("conf/cache/once.yaml", "defaults:\n  - _self_\nttl: 1\n");

        for (primary, path, second_self) in [
            ("twice", "conf/twice.yaml", range(3, 4, 10)),
            ("three_times", "conf/three_times.yaml", range(0, 19, 25)),
            ("nested", "conf/cache/twice.yaml", range(2, 4, 10)),
        ] {
            assert_eq!(
                errors(&fixture, primary, &[]),
                [
                    "Hydra rejects this runtime context: The defaults list has more than one `_self_` entry. Keep only one"
                ],
                "{primary}"
            );
            assert_eq!(
                composed(&fixture, primary, &[]).errors[0].cause,
                Cause::Entry {
                    path: fixture.path(path),
                    range: second_self,
                }
            );
        }
        assert_eq!(errors(&fixture, "once_each", &[]), [""; 0]);
    }

    #[test]
    fn stays_silent_where_hydra_accepts_the_launch() {
        let fixture = app();
        fixture.write(
            "conf/optional.yaml",
            "defaults:\n  - optional db: oracle\n  - db@backup: mysql\n",
        );
        let launches: [(&str, &[&str]); 7] = [
            ("config", &[]),
            (
                "config",
                &["db=postgres", "server=nginx", "+experiment=baseline"],
            ),
            // An optional entry with no file still takes an override.
            ("optional", &["db=postgres", "db@backup=postgres"]),
            ("optional", &["~db", "~db@backup=mysql"]),
            (
                "config",
                &["+db.user=root", "++name=x", "++new.key=1", "~tags"],
            ),
            // A mapping and a list are merged in with `+`, also when the key is there.
            ("config", &["+db.pool={idle: 1}", "+tags=[c]"]),
            ("config", &["db.port=null", "+db.port=9"]),
        ];
        for (primary, overrides) in launches {
            assert_eq!(
                errors(&fixture, primary, overrides),
                [""; 0],
                "{overrides:?}"
            );
        }
    }

    #[test]
    fn stays_silent_when_a_root_has_no_known_directory() {
        use crate::compose::SearchPathRoot;

        let fixture = app();
        let (db, python) = env(&fixture);
        let mut launch = context(
            &fixture,
            "config",
            &[
                "experiment=baseline",
                "db=oracle",
                "~cache",
                "missing.key=1",
            ],
        );
        launch
            .search_path
            .push(SearchPathRoot::parse("pkg://not_installed.conf"));

        let composition = compose(&db, python, &launch);

        assert_eq!(composition.errors, []);
        assert_eq!(
            unknown(&composition, &[]),
            [
                "The composed config is not fully checked: hydrust does not find the search path root 'pkg://not_installed.conf'"
            ]
        );
    }

    // --- What #135 reads ---

    #[test]
    fn a_target_has_its_merged_arguments_and_where_each_came_from() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - model: resnet\n  - _self_\nmodel:\n  depth: 50\n  layers:\n    - _target_: pkg.Layer\n",
        );
        fixture.write(
            "conf/model/resnet.yaml",
            "_target_: pkg.ResNet\nwidth: 64\n",
        );

        let composition = composed(&fixture, "config", &["+model.dropout=0.1"]);

        let targets = composition.targets();
        let paths: Vec<String> = targets.iter().map(|target| target.path.join(".")).collect();
        assert_eq!(paths, ["model", "model.layers"]);
        let model = &targets[0];
        assert_eq!(model.target.value.scalar().unwrap().text, "pkg.ResNet");
        let arguments: Vec<(&str, String)> = model
            .node
            .entries()
            .iter()
            .map(|entry| {
                (
                    entry.key.as_str(),
                    described(&fixture, &composition, entry.value.source).0,
                )
            })
            .collect();
        assert_eq!(
            arguments,
            [
                ("_target_", "conf/model/resnet.yaml".to_string()),
                ("width", "conf/model/resnet.yaml".to_string()),
                ("depth", "conf/config.yaml".to_string()),
                ("layers", "conf/config.yaml".to_string()),
                ("dropout", "override 0".to_string()),
            ]
        );
        assert_eq!(
            described(&fixture, &composition, model.target.key_source),
            ("conf/model/resnet.yaml".to_string(), Some(range(0, 0, 8)))
        );

        // The entry that brings in the file of the target.
        let resnet = model.target.value.source.config().unwrap();
        assert_eq!(
            composition.inclusion_chain(resnet),
            [
                &Inclusion::Entry {
                    config: composition.merge_order[1],
                    range: range(1, 11, 17),
                    entry: range(1, 4, 17),
                },
                &Inclusion::Primary
            ]
        );
        assert!(composition.loads(&fixture.path("conf/model/resnet.yaml")));
        assert!(!composition.loads(&fixture.path("conf/model/vit.yaml")));
        assert_eq!(
            composition
                .primary()
                .map(|config| config.config_path.as_str()),
            Some("config")
        );
    }

    // --- Caching ---

    #[test]
    fn the_composition_is_cached_and_follows_the_files_the_launch_reaches() {
        let fixture = app();
        let (mut db, python) = env(&fixture);
        let launch = context(&fixture, "config", &[]);
        let port = |composition: &Composition| composition.get_path(&["db", "host"]).map(json);

        let first = compose(&db, python, &launch);
        assert!(Arc::ptr_eq(&first, &compose(&db, python, &launch)));
        assert_eq!(port(&first), Some(r#""localhost""#.to_string()));

        // A file that the launch does not reach: the cached composition stays.
        let unreached = fixture.write("conf/db/postgres.yaml", "port: 1\n");
        File::sync_path(&mut db, &unreached);
        let created = fixture.write("conf/other/new.yaml", "a: 1\n");
        File::sync_path(&mut db, &created);
        assert!(Arc::ptr_eq(&first, &compose(&db, python, &launch)));

        // A file that the launch reaches.
        let reached = fixture.write("conf/db/mysql.yaml", "host: remote\n");
        File::sync_path(&mut db, &reached);
        let second = compose(&db, python, &launch);
        assert_eq!(port(&second), Some(r#""remote""#.to_string()));
        assert_eq!(
            merge_order(&second),
            ["db/mysql", "server/apache", "config"]
        );

        // A file that the launch looks for and that was not there.
        let optional = fixture.write(
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - optional cache: redis\n",
        );
        File::sync_path(&mut db, &optional);
        let third = compose(&db, python, &launch);
        assert_eq!(merge_order(&third), ["db/mysql", "config"]);
        let cache = fixture.write("conf/cache/redis.yaml", "ttl: 60\n");
        File::sync_path(&mut db, &cache);
        assert_eq!(
            merge_order(&compose(&db, python, &launch)),
            ["db/mysql", "cache/redis", "config"]
        );
    }

    #[test]
    fn an_open_document_wins_over_the_file_on_disk() {
        let fixture = app();
        let (mut db, python) = env(&fixture);
        let launch = context(&fixture, "config", &[]);
        let host = |composition: &Composition| composition.get_path(&["db", "host"]).map(json);
        let buffer = Document::new(
            &db,
            "host: buffer\n".to_string(),
            1,
            Some(fixture.path("conf/db/mysql.yaml")),
        );
        // Open, and not on disk.
        let unsaved = Document::new(
            &db,
            "name: unsaved\n".to_string(),
            1,
            Some(fixture.path("conf/server/lighttpd.yaml")),
        );

        let on_disk = compose(&db, python, &launch);
        assert_eq!(host(&on_disk), Some(r#""localhost""#.to_string()));
        add_editor_document(&mut db, buffer);
        add_editor_document(&mut db, unsaved);
        let with_buffer = compose(&db, python, &launch);
        assert_eq!(host(&with_buffer), Some(r#""buffer""#.to_string()));
        let mysql = with_buffer
            .configs
            .iter()
            .find(|config| config.config_path == "db/mysql")
            .unwrap();
        assert_eq!(mysql.document, super::ConfigDocument::Open(buffer));

        let lighttpd = context(&fixture, "config", &["server=lighttpd"]);
        let composition = compose(&db, python, &lighttpd);
        assert_eq!(composition.errors, []);
        assert_eq!(
            composition.get_path(&["server", "name"]).map(json),
            Some(r#""unsaved""#.to_string())
        );

        // An edit of the buffer is a new composition. An edit of a buffer that the launch
        // does not read is not.
        buffer.set_text(&mut db).to("host: edited\n".to_string());
        let edited = compose(&db, python, &launch);
        assert_eq!(host(&edited), Some(r#""edited""#.to_string()));
        unsaved.set_text(&mut db).to("name: changed\n".to_string());
        assert!(Arc::ptr_eq(&edited, &compose(&db, python, &launch)));
    }
}
