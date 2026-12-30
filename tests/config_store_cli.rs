//! End-to-end tests for the configs that Python code stores in `ConfigStore`, through
//! `hydrust check` and `hydrust check call`.

mod common;

use std::path::Path;

use tempfile::TempDir;

use crate::common::cli::{run_compact, workspace_with};
use crate::common::files::write_venv;

const APP: &str = r#"from dataclasses import dataclass

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class TrainConfig:
    epochs: int = 10
    lr: float = 0.1


cs = ConfigStore.instance()
cs.store(name="base_schema", node=TrainConfig)


@hydra.main(config_path="conf", config_name="config", version_base=None)
def main(cfg): ...
"#;

const PRIMARY: &str = "defaults:\n  - base_schema\n  - _self_\n";

fn lines(dir: &Path, args: &[&str]) -> Vec<String> {
    let output = run_compact(dir, args);
    assert_eq!(output.stderr, "");
    output.lines().into_iter().map(str::to_string).collect()
}

fn check(files: &[(&str, &str)]) -> Vec<String> {
    lines(workspace_with(files).path(), &["check", "conf"])
}

/// `hydrust check call --main app:main`, with `overrides`.
fn call(files: &[(&str, &str)], overrides: &[&str]) -> Vec<String> {
    let mut args = vec!["check", "call", "--main", "app:main"];
    args.extend(overrides);
    lines(workspace_with(files).path(), &args)
}

/// `files` with a virtual environment that has the installed files `packages`.
fn with_packages(files: &[(&str, &str)], packages: &[(&str, &str)]) -> TempDir {
    let dir = workspace_with(files);
    write_venv(dir.path(), ".venv", packages);
    dir
}

/// [`APP`] with `calls` in place of its `store` call.
fn app(calls: &str) -> String {
    APP.replace("cs.store(name=\"base_schema\", node=TrainConfig)\n", calls)
}

const NONE: [&str; 0] = [];

const NOT_IN_CLASS: &str = "conf/config.yaml:4:1: error: [invalid-runtime-context] Hydra rejects this runtime context: `epoch` is not in the structured config `TrainConfig`";

#[test]
fn test_a_config_is_checked_against_the_dataclass() {
    let config = format!("{PRIMARY}epoch: 20\n");
    assert_eq!(
        check(&[("app.py", APP), ("conf/config.yaml", &config)]),
        [NOT_IN_CLASS]
    );

    let config = format!("{PRIMARY}epochs: many\n");
    assert_eq!(
        check(&[("app.py", APP), ("conf/config.yaml", &config)]),
        [
            "conf/config.yaml:4:9: error: [invalid-runtime-context] Hydra rejects this runtime context: `epochs` has the type `int`, which does not accept `many`"
        ]
    );

    let config = format!("{PRIMARY}epochs: 20\nlr: 1\n");
    assert_eq!(
        check(&[("app.py", APP), ("conf/config.yaml", &config)]),
        NONE
    );
}

#[test]
fn test_an_override_is_checked_against_the_dataclass() {
    let files = [("app.py", APP), ("conf/config.yaml", PRIMARY)];
    for accepted in ["epochs=20", "lr=1e-3", "+epoch=20", "~epochs"] {
        assert_eq!(call(&files, &[accepted]), NONE, "{accepted}");
    }
    assert_eq!(
        call(&files, &["epochs=many"]),
        [
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `epochs=many`: `epochs` has the type `int`, which does not accept `many`"
        ]
    );
    assert_eq!(
        call(&files, &["epoch=20"]),
        [
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `epoch=20`: Could not override `epoch`: the config has no such key. To add the key, use `+epoch=20`"
        ]
    );
}

#[test]
fn test_a_stored_config_of_a_group_goes_to_its_package() {
    let app = app(
        "cs.store(group=\"train\", name=\"base\", node=TrainConfig)\ncs.store(group=\"train\", name=\"eval\", node=TrainConfig, package=\"eval\")\n",
    );
    let config = "defaults:\n  - train: base\n  - train@other: eval\n  - _self_\ntrain:\n  epoch: 1\nother:\n  epoch: 2\n";
    assert_eq!(
        check(&[("app.py", &app), ("conf/config.yaml", config)]),
        [
            "conf/config.yaml:6:3: error: [invalid-runtime-context] Hydra rejects this runtime context: `train.epoch` is not in the structured config `TrainConfig`",
            "conf/config.yaml:8:3: error: [invalid-runtime-context] Hydra rejects this runtime context: `other.epoch` is not in the structured config `TrainConfig`"
        ]
    );

    let config = "defaults:\n  - train: eval\n  - _self_\neval:\n  epoch: 1\n";
    assert_eq!(
        check(&[("app.py", &app), ("conf/config.yaml", config)]),
        [
            "conf/config.yaml:5:3: error: [invalid-runtime-context] Hydra rejects this runtime context: `eval.epoch` is not in the structured config `TrainConfig`"
        ]
    );

    // The group has only the stored options.
    let config = "defaults:\n  - train: bse\n";
    assert_eq!(
        check(&[("app.py", &app), ("conf/config.yaml", config)]),
        [
            "conf/config.yaml:2:12: error: [unresolved-default] Could not find the config `train/bse`: the config group `train` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        ]
    );
    let files = [
        ("app.py", app.as_str()),
        ("conf/config.yaml", "defaults:\n  - train: base\n"),
    ];
    assert_eq!(call(&files, &["train=eval", "eval.epochs=3"]), NONE);
    assert_eq!(
        call(&files, &["train=other"]),
        [
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `train=other`: Could not find the config `train/other`: the config group `train` has no such option"
        ]
    );
}

#[test]
fn test_a_stored_config_can_be_the_primary() {
    let app = r#"from dataclasses import dataclass, field

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class DBConfig:
    port: int = 3306


@dataclass
class Main:
    defaults: list = field(default_factory=lambda: ["_self_", {"db": "mysql"}])
    db: DBConfig = field(default_factory=DBConfig)


ConfigStore.instance().store("config", Main)


@hydra.main(config_path="conf", config_name="config", version_base=None)
def main(cfg): ...
"#;
    let mysql = ("conf/db/mysql.yaml", "port: 3307\n");
    assert_eq!(check(&[("app.py", app), mysql]), NONE);
    assert_eq!(
        check(&[("app.py", app), ("conf/db/mysql.yaml", "prt: 3307\n")]),
        [
            "conf/db/mysql.yaml:1:1: error: [invalid-runtime-context] Hydra rejects this runtime context: `db.prt` is not in the structured config `DBConfig`"
        ]
    );
    assert_eq!(
        call(&[("app.py", app), mysql], &["db.port=x"]),
        [
            "app.py:18:1: error: [invalid-runtime-context] Hydra rejects the override `db.port=x`: `db.port` has the type `int`, which does not accept `x`"
        ]
    );
    // A block of the project file applies to the files that its launch loads.
    let block = |main: &str, overrides: &str| {
        let project =
            format!("[[context]]\nmain = \"app:main\"\n{main}overrides = [{overrides}]\n");
        let unused = ("conf/db/unused.yaml", "x: 1\n");
        let unnamed = app.replace("config_name=\"config\", ", "");
        let app = if main.is_empty() { app } else { &unnamed };
        check(&[("app.py", app), ("hydrust.toml", &project), mysql, unused])
    };
    let rejected = [
        "conf/db/mysql.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `db.port=x`: `db.port` has the type `int`, which does not accept `x`",
    ];
    for name in ["", "config-name = \"config\"\n"] {
        assert_eq!(block(name, "\"db.port=x\""), rejected);
        assert_eq!(block(name, "\"db=mysql\", \"db.port=x\""), rejected);
        assert_eq!(block(name, "[\"db=mysql\"], [\"db.port=x\"]"), rejected);
        assert_eq!(block(name, "\"db.port=1\""), NONE);
    }
    // The entry is in Python, and so is its error.
    let other = ("conf/db/other.yaml", "port: 1\n");
    assert_eq!(
        call(&[("app.py", app), other], &[]),
        [
            "app.py:14:71: error: [unresolved-default] Could not find the config `db/mysql`: the config group `db` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        ]
    );
}

#[test]
fn test_a_launch_does_not_apply_to_a_file_that_its_overrides_replace() {
    let stored = "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store('config', {'defaults': [{'db': 'mysql'}], 'db': {'a': 1, 'b': 2}})\n\ndef f(a, b): ...\ndef g(a, b, c): ...\n";
    let main = format!(
        "import hydra\n{stored}\n@hydra.main(config_path='conf', config_name='config', version_base=None)\ndef main(cfg): ...\n"
    );
    let found = |app: &str, project: &str| {
        check(&[
            ("app.py", app),
            ("hydrust.toml", project),
            ("conf/db/mysql.yaml", "_target_: app.f\n"),
            ("conf/db/postgres.yaml", "_target_: app.g\n"),
        ])
    };
    let has = |lines: &[String], file: &str, rule: &str| {
        lines
            .iter()
            .any(|line| line.starts_with(file) && line.contains(rule))
    };
    for item in ["db=postgres", "db=mysql,postgres", "db=post*"] {
        let project = format!("[[context]]\nmain = \"app:main\"\noverrides = [\"{item}\"]\n");
        let lines = found(&main, &project);
        assert_eq!(lines.len(), 1, "{item}: {lines:?}");
        assert!(
            has(&lines, "conf/db/postgres.yaml", "[missing-argument]"),
            "{item}: {lines:?}"
        );
    }

    // Hydra rejects the launch, so the file still shows the message.
    for overrides in [r#"["db=typo"]"#, r#"["db=postgres", "db.prt=x"]"#] {
        let project = format!("[[context]]\nmain = \"app:main\"\noverrides = {overrides}\n");
        let lines = found(&main, &project);
        assert!(
            has(&lines, "conf/db/mysql.yaml", "[invalid-runtime-context]"),
            "{overrides}: {lines:?}"
        );
        assert!(
            !has(&lines, "conf/db/mysql.yaml", "[missing-argument]"),
            "{overrides}: {lines:?}"
        );
    }
}

#[test]
fn test_a_dict_node_supplies_values() {
    let app = app(
        "cs.store(name=\"base_schema\", node={\"db\": {\"port\": 1, \"_target_\": \"app.Missing\"}})\n",
    );
    let config = format!("{PRIMARY}db:\n  port: 2\n");
    assert_eq!(
        check(&[("app.py", &app), ("conf/config.yaml", &config)]),
        ["app.py:14:71: error: [unresolved-reference] Symbol 'Missing' not found in module 'app'"]
    );
    assert_eq!(
        call(
            &[("app.py", &app), ("conf/config.yaml", PRIMARY)],
            &["db.prt=1"]
        ),
        [
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `db.prt=1`: Could not override `db.prt`: the config has no such key. To add the key, use `+db.prt=1`"
        ]
    );
}

#[test]
fn test_a_yaml_file_merges_onto_the_stored_config_with_its_path() {
    let app = app("cs.store(group=\"train\", name=\"base\", node=TrainConfig)\n");
    let files = [
        ("app.py", app.as_str()),
        ("conf/config.yaml", "defaults:\n  - train: base\n"),
        ("conf/train/base.yaml", "epochs: many\nlr: 1\n"),
    ];
    assert_eq!(
        check(&files),
        [
            "conf/train/base.yaml:1:9: error: [invalid-runtime-context] Hydra rejects this runtime context: `epochs` has the type `int`, which does not accept `many`"
        ]
    );
}

#[test]
fn test_a_name_that_is_not_a_literal() {
    // A constant of the module is read.
    let constant = app("NAME = \"base_schema\"\ncs.store(name=NAME, node=TrainConfig)\n");
    let config = format!("{PRIMARY}epoch: 20\n");
    assert_eq!(
        check(&[("app.py", &constant), ("conf/config.yaml", &config)]),
        [NOT_IN_CLASS]
    );

    // A name from a loop can be the name of the entry.
    let built = app("for name in [\"base_schema\"]:\n    cs.store(name=name, node=TrainConfig)\n");
    assert_eq!(
        check(&[("app.py", &built), ("conf/config.yaml", &config)]),
        [
            "conf/config.yaml:2:5: hint: [incomplete-runtime-context] The composed config is not fully checked: hydrust does not find the config 'base_schema', and cannot read the name of the config that app.py:15 stores"
        ]
    );

    // It cannot be in another group.
    let grouped = app(
        "for name in [\"base\"]:\n    cs.store(group=\"train\", name=name, node=TrainConfig)\n",
    );
    assert_eq!(
        check(&[("app.py", &grouped), ("conf/config.yaml", &config)]),
        [
            "conf/config.yaml:2:5: error: [unresolved-default] Could not find the config `base_schema`: it is not in the config search path. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        ]
    );
    // The name of a file in the group is not affected.
    let files = [
        ("app.py", grouped.as_str()),
        ("conf/config.yaml", "defaults:\n  - train: small\n"),
        ("conf/train/small.yaml", "epoch: 1\n"),
    ];
    assert_eq!(check(&files), NONE);
}

#[test]
fn test_an_override_can_select_a_config_that_a_loop_stores() {
    let app = app(r#"
@dataclass
class DB:
    port: int = 1


@dataclass
class Main:
    db: DB = MISSING
    epochs: int = 1


cs.store(name="base_schema", node=Main)
for name, node in {"mysql": DB}.items():
    cs.store(group="db", name=name, node=node)
"#)
    .replace(
        "import hydra\n",
        "import hydra\nfrom omegaconf import MISSING\n",
    );
    let files = [("app.py", app.as_str()), ("conf/config.yaml", PRIMARY)];
    let hint = |item: &str| {
        format!(
            "conf/config.yaml:1:1: hint: [incomplete-runtime-context] 'db' is not checked in the composed config: hydrust does not know if the override '{item}' selects a config from `ConfigStore`"
        )
    };
    let not_converted = |item: &str, key: &str| {
        format!(
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `{item}`: `{key}` has the type `int`, which does not accept `many`"
        )
    };
    assert_eq!(call(&files, &["+db=mysql"]), [hint("+db=mysql")]);

    let mut found = call(&files, &["+db=mysql", "epochs=many"]);
    found.sort();
    assert_eq!(
        found,
        [not_converted("epochs=many", "epochs"), hint("+db=mysql")]
    );
    assert_eq!(
        call(&files, &["+db={port: many}"]),
        [not_converted("+db={port: many}", "db.port")]
    );
}

#[test]
fn test_a_store_call_with_an_unknown_group_does_not_hide_a_wrong_dotted_key() {
    let app = app(r#"cs.store(name="base_schema", node={"db": {"port": 1}})


def register(group, name, node):
    ConfigStore.instance().store(group=group, name=name, node=node)
"#);
    let files = [("app.py", app.as_str()), ("conf/config.yaml", PRIMARY)];
    assert_eq!(call(&files, &["db.port=2"]), NONE);
    assert_eq!(
        call(&files, &["db.prt=1"]),
        [
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `db.prt=1`: Could not override `db.prt`: the config has no such key. To add the key, use `+db.prt=1`"
        ]
    );
}

#[test]
fn test_a_content_that_cannot_be_read_gives_a_hint() {
    let app = app("cs.store(name=\"base_schema\", node=make())\n");
    let config = format!("{PRIMARY}epoch: 20\n");
    assert_eq!(
        check(&[("app.py", &app), ("conf/config.yaml", &config)]),
        [
            "conf/config.yaml:2:5: hint: [incomplete-runtime-context] The composed config is not fully checked: hydrust cannot read the content of the stored config 'base_schema' (app.py:14)"
        ]
    );
}

#[test]
fn test_a_stored_defaults_list_that_cannot_be_read_gives_a_hint() {
    let app = |factory: &str| {
        format!(
            r#"from dataclasses import dataclass, field
from typing import Any, List

import hydra
from hydra.core.config_store import ConfigStore

from other import DEFAULTS

BASE = ["_self_"]


def get_defaults():
    return ["_self_", {{"db": "mysql"}}]


@dataclass
class Main:
    defaults: List[Any] = field(default_factory={factory})
    db: Any = None


ConfigStore.instance().store("config", Main)


@hydra.main(config_path="conf", config_name="config", version_base=None)
def main(cfg): ...
"#
        )
    };
    let call_with = |factory: &str| {
        let app = app(factory);
        let files = [
            ("app.py", app.as_str()),
            ("other.py", "DEFAULTS = [\"_self_\", {\"db\": \"mysql\"}]\n"),
            ("conf/db/mysql.yaml", "port: 1\n"),
            ("conf/db/postgres.yaml", "port: 2\n"),
        ];
        call(&files, &["db=postgres", "db.port=1"])
    };
    for factory in [
        "get_defaults",
        "lambda: DEFAULTS",
        "lambda: [*BASE, {\"db\": \"mysql\"}]",
    ] {
        let found = call_with(factory);
        assert_eq!(found.len(), 1, "{factory}: {found:?}");
        assert!(
            found[0].contains("hint: [incomplete-runtime-context]")
                && found[0].contains("cannot read the content of the stored config 'config'"),
            "{factory}: {found:?}"
        );
    }
    assert_eq!(call_with("lambda: [\"_self_\", {\"db\": \"mysql\"}]"), NONE);
}

#[test]
fn test_each_stored_config_of_a_file_has_its_defaults_checked() {
    let app = app(
        r#"cs.store(name="config", node={"defaults": [{"db": "base"}, {"db@other": "base"}]})
cs.store(group="db", name="base", node={"defaults": ["missing"]})
"#,
    );
    let found = call(&[("app.py", &app), ("conf/db/other.yaml", "")], &[]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with(
            "app.py:15:55: error: [unresolved-default] Could not find the config `db/missing`"
        ),
        "{found:?}"
    );
}

#[test]
fn test_files_can_share_one_store_object() {
    let schemas = "from dataclasses import dataclass\n\nfrom my_app.store import registry as db\n\n\n@dataclass\nclass TrainConfig:\n    epochs: int = 10\n\n\ndb.store(name=\"base_schema\", node=TrainConfig)\n";
    let store =
        "from hydra.core.config_store import ConfigStore\n\nregistry = ConfigStore.instance()\n";
    let app = "import hydra\n\nimport my_app.schemas\n\n\n@hydra.main(config_path=\"conf\", config_name=\"config\", version_base=None)\ndef main(cfg): ...\n";
    let config = format!("{PRIMARY}epoch: 20\n");
    let files = [
        ("app.py", app),
        ("my_app/__init__.py", ""),
        ("my_app/store.py", store),
        ("my_app/schemas.py", schemas),
        ("conf/config.yaml", &config),
    ];
    assert_eq!(check(&files), [NOT_IN_CLASS]);
}

/// Stores [`TrainConfig`](APP) as `base_schema`.
const SCHEMAS: &str = "from dataclasses import dataclass\n\nfrom hydra.core.config_store import ConfigStore\n\n\n@dataclass\nclass TrainConfig:\n    epochs: int = 10\n\n\nConfigStore.instance().store(name=\"base_schema\", node=TrainConfig)\n";

#[test]
fn test_a_config_can_come_from_an_installed_package() {
    let config = format!("{PRIMARY}epoch: 20\n");
    let check = |import: &str, packages: &[(&str, &str)]| {
        let app = format!(
            "import hydra\n{import}\n\n@hydra.main(config_path=\"conf\", config_name=\"config\", version_base=None)\ndef main(cfg): ...\n"
        );
        let files = [("app.py", app.as_str()), ("conf/config.yaml", &config)];
        let dir = with_packages(&files, packages);
        lines(dir.path(), &["check", "conf", "--python", ".venv"])
    };
    let init = ("lib/__init__.py", "from .configs import schemas\n");
    let sub = ("lib/configs/__init__.py", "");
    let schemas = ("lib/configs/schemas.py", SCHEMAS);
    let unused = ("lib/other.py", "import numpy\n");
    assert_eq!(
        check("import lib", &[init, sub, schemas, unused]),
        [NOT_IN_CLASS]
    );
    let empty = ("lib/__init__.py", "");
    for import in [
        "import lib.configs.schemas",
        "from lib.configs import schemas",
    ] {
        assert_eq!(check(import, &[empty, sub, schemas]), [NOT_IN_CLASS]);
    }
    assert_eq!(
        check("import schemas", &[("schemas.py", SCHEMAS)]),
        [NOT_IN_CLASS]
    );

    let not_found = [
        "conf/config.yaml:2:5: error: [unresolved-default] Could not find the config `base_schema`: it is not in the config search path. If code that hydrust does not read stores it in `ConfigStore`, this is a false error",
    ];
    // No import of the package reaches the call.
    assert_eq!(check("import lib", &[empty, sub, schemas]), not_found);
    assert_eq!(check("import os", &[init, sub, schemas]), not_found);
    // Another package imports the one that stores the config.
    let other = ("other/__init__.py", "import lib\n# ConfigStore\n");
    assert_eq!(
        check("import other", &[other, init, sub, schemas]),
        not_found
    );
}

#[test]
fn test_a_store_call_of_an_installed_package_can_give_the_primary_config() {
    let app = "import hydra\nimport lib\n\n@hydra.main(config_path=\"conf\", config_name=\"base\", version_base=None)\ndef main(cfg): ...\n";
    let lib = "from hydra.core.config_store import ConfigStore\n\nConfigStore.instance().store(name=\"base\", node={\"defaults\": [{\"db\": \"mysql\"}]})\n";
    let files = [
        ("app.py", app),
        ("conf/db/mysql.yaml", "defaults:\n  - missing\n"),
    ];
    let dir = with_packages(&files, &[("lib/__init__.py", lib)]);
    let found = lines(dir.path(), &["check", "conf", "--python", ".venv"]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("conf/db/mysql.yaml:2:5: error: [unresolved-default]"),
        "{found:?}"
    );
}

#[test]
fn test_a_shared_store_object_can_come_from_an_installed_package() {
    let app = APP.replace(
        "from hydra.core.config_store import ConfigStore",
        "from lib.store import cs",
    );
    let app = app.replace("cs = ConfigStore.instance()\n", "");
    let config = format!("{PRIMARY}epoch: 20\n");
    let files = [("app.py", app.as_str()), ("conf/config.yaml", &config)];
    let store = "from hydra.core.config_store import ConfigStore\n\ncs = ConfigStore.instance()\n";
    let dir = with_packages(&files, &[("lib/__init__.py", ""), ("lib/store.py", store)]);
    assert_eq!(
        lines(dir.path(), &["check", "conf", "--python", ".venv"]),
        [NOT_IN_CLASS]
    );
}

#[test]
fn test_config_store_support_can_be_turned_off() {
    let config = format!("{PRIMARY}epoch: 20\n");
    let dir = workspace_with(&[("app.py", APP), ("conf/config.yaml", &config)]);
    let not_found = [
        "conf/config.yaml:2:5: error: [unresolved-default] Could not find the config `base_schema`: it is not in the config search path. `ConfigStore` support is off, so hydrust does not look for it in Python code",
    ];
    for args in [
        &["check", "conf", "--no-config-store"][..],
        &["check", "call", "--main", "app:main", "--no-config-store"],
    ] {
        assert_eq!(lines(dir.path(), args), not_found, "{args:?}");
    }
}

#[test]
fn test_the_last_call_that_the_launch_imports_wins() {
    let twice = app(
        "cs.store(name=\"base_schema\", node={})\ncs.store(name=\"base_schema\", node=TrainConfig)\n",
    );
    let config = format!("{PRIMARY}epoch: 20\n");
    assert_eq!(
        check(&[("app.py", &twice), ("conf/config.yaml", &config)]),
        [NOT_IN_CLASS]
    );

    let other = "from hydra.core.config_store import ConfigStore\n\nConfigStore.instance().store(name=\"base_schema\", node={\"epoch\": 1})\n";
    let check_with = |before: &str, after: &str| {
        let app = format!("{before}{APP}{after}");
        check(&[
            ("app.py", &app),
            ("other.py", other),
            ("conf/config.yaml", &config),
        ])
    };
    assert_eq!(check_with("", ""), [NOT_IN_CLASS]);
    assert_eq!(check_with("import other\n", ""), [NOT_IN_CLASS]);
    assert_eq!(check_with("", "\nimport other\n"), NONE);
    assert_eq!(
        check_with("", "\nif FAST:\n    import other\n"),
        [
            "conf/config.yaml:2:5: info: [not-statically-known] The composed config is not fully checked: hydrust does not know which call stores the config 'base_schema' last (app.py:14, other.py:3)"
        ]
    );
}

/// `C` with `first` in one branch and with `second` in the other one.
fn branches(test: &str) -> String {
    let class = |field: &str| format!("    @dataclass\n    class C:\n        {field}: int = 1\n");
    format!(
        "import sys\nfrom dataclasses import dataclass\n\n{test}:\n{}else:\n{}",
        class("first"),
        class("second")
    )
}

#[test]
fn test_a_class_of_an_unknown_branch_is_not_checked() {
    let app = |test: &str| {
        let store = "cs.store(name=\"base_schema\", node=C)\n";
        APP.replace("cs.store(name=\"base_schema\", node=TrainConfig)\n", store)
            .replace("cs =", &format!("{}\n\ncs =", branches(test)))
    };
    let unread = "conf/config.yaml:2:5: info: [not-statically-known] The composed config is not fully checked: hydrust does not know which definition of 'C' the stored config 'base_schema' uses (app.py:27)";
    for (test, key, expected) in [
        ("if len(sys.argv) > 1", "first", &[unread][..]),
        ("if len(sys.argv) > 1", "second", &[unread]),
        ("if len(sys.argv) > 1", "third", &[unread]),
        ("if sys.version_info >= (3, 8)", "first", &NONE),
        (
            "if sys.version_info >= (3, 8)",
            "second",
            &[
                "conf/config.yaml:4:1: error: [invalid-runtime-context] Hydra rejects this runtime context: `second` is not in the structured config `C`",
            ],
        ),
    ] {
        let config = format!("{PRIMARY}{key}: 20\n");
        assert_eq!(
            check(&[("app.py", &app(test)), ("conf/config.yaml", &config)]),
            expected,
            "{test} {key}"
        );
    }
}

#[test]
fn test_a_stored_class_that_python_can_define_in_two_ways_is_unclear() {
    let branches = branches("if len(sys.argv) > 1");
    let app = |code: &str, node: &str| {
        let store = format!("cs.store(name=\"base_schema\", node={node})\n");
        APP.replace("cs.store(name=\"base_schema\", node=TrainConfig)\n", &store)
            .replace("cs =", &format!("{branches}\n\n{code}\n\ncs ="))
    };
    let two_imports =
        "if len(sys.argv) > 1:\n    from fast import D\nelse:\n    from slow import D\n";
    let module = "from dataclasses import dataclass\n\n@dataclass\nclass D:\n    a: int = 1\n";
    for (code, node, expected) in [
        ("", "C()", "[not-statically-known]"),
        (two_imports, "D", "[not-statically-known]"),
        (
            "@dataclass\nclass Child(C):\n    own: int = 1\n",
            "Child",
            "[not-statically-known]",
        ),
        ("", "make()", "[incomplete-runtime-context]"),
    ] {
        let found = check(&[
            ("fast.py", module),
            ("slow.py", module),
            ("app.py", &app(code, node)),
            ("conf/config.yaml", PRIMARY),
        ]);
        assert_eq!(found.len(), 1, "{node}: {found:?}");
        assert!(found[0].contains(expected), "{node}: {found:?}");
    }
}

#[test]
fn test_the_arguments_of_an_unknown_branch_are_not_checked() {
    let lib = format!(
        "{}\n\nclass Child(C): ...\n\n\n@dataclass\nclass Data(C):\n    own: int = 1\n\n\nclass Own(C):\n    def __init__(self, own): ...\n\n\nclass Method:\n    if len(sys.argv) > 1:\n        @classmethod\n        def make(cls, first): ...\n    else:\n        @classmethod\n        def make(cls, second): ...\n\n\ntry:\n    import absent\n\n    def build(first): ...\nexcept ImportError:\n    def build(second): ...\n",
        branches("if len(sys.argv) > 1")
    );
    let check_target = |target: &str| {
        let config = format!("_target_: lib.{target}\nthird: a\n");
        check(&[("lib.py", &lib), ("conf/config.yaml", &config)])
    };
    for (target, unclear) in [
        ("C", "definition of 'lib.C' Python uses"),
        ("Child", "constructor of 'lib.Child' Python calls"),
        ("Data", "constructor of 'lib.Data' Python calls"),
        ("Method.make", "definition of 'lib.Method.make' Python uses"),
        ("build", "definition of 'lib.build' Python uses"),
    ] {
        let expected = format!(
            "conf/config.yaml:1:11: info: [not-statically-known] The arguments are not checked: hydrust does not know which {unclear}"
        );
        assert_eq!(check_target(target), [expected], "{target}");
    }
    assert_eq!(check_target("Own").len(), 2);
    // The name itself is still checked.
    assert_eq!(check_target("D").len(), 1);
}

#[test]
fn test_each_launch_has_the_configs_that_its_own_code_imports() {
    let other = APP
        .replace("epochs", "epoch")
        .replace("config_name=\"config\"", "config_name=\"other\"");
    let config = format!("{PRIMARY}epoch: 20\n");
    assert_eq!(
        check(&[
            ("app.py", APP),
            ("other.py", &other),
            ("conf/config.yaml", &config),
            ("conf/other.yaml", &config),
        ]),
        [NOT_IN_CLASS]
    );
}

#[test]
fn test_a_store_call_that_no_import_reaches_gives_a_hint() {
    let test = "from hydra import compose, initialize\n\ndef test_train():\n    with initialize(config_path=\"conf\", version_base=None):\n        compose(\"config\")\n";
    let store = APP.split("\n\n@hydra.main").next().unwrap();
    let config = format!("{PRIMARY}epoch: 20\n");
    let files = [
        ("test_train.py", test),
        ("conftest.py", store),
        ("conf/config.yaml", config.as_str()),
    ];
    assert_eq!(
        check(&files),
        [
            "conf/config.yaml:2:5: info: [not-statically-known] The composed config is not fully checked: hydrust does not know if test_train.py imports the code that stores the config 'base_schema' (conftest.py:14)"
        ]
    );
}

#[test]
fn test_a_frozen_dataclass_accepts_no_change() {
    let app = APP.replace("@dataclass\n", "@dataclass(frozen=True)\n");
    let config = format!("{PRIMARY}epochs: 20\n");
    assert_eq!(
        check(&[("app.py", &app), ("conf/config.yaml", &config)]),
        [
            "conf/config.yaml:4:9: error: [invalid-runtime-context] Hydra rejects this runtime context: Could not change `epochs`: the structured config `TrainConfig` is frozen"
        ]
    );
}

const CONVERT: &str = r#"from dataclasses import dataclass, field

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class TrainConfig:
    epochs: int = 10


@dataclass
class ModelConfig:
    _target_: str = "app.Model"
    _convert_: str = "none"
    train: TrainConfig = field(default_factory=TrainConfig)


class Model:
    def __init__(self, train: TrainConfig): ...


class Plain:
    def __init__(self, train: dict): ...


ConfigStore.instance().store(name="model", node=ModelConfig)


@hydra.main(config_path="conf", config_name="config", version_base=None)
def main(cfg): ...
"#;

const PASSED_AS_DICT_CONFIG: &str = "Invalid value for 'train' of 'Model.__init__': expected 'TrainConfig', found 'DictConfig'. Hydra passes this structured config as a 'DictConfig'. Set '_convert_: object' on this node or a parent, or '# hydrust: convert[object]' for the file, to pass an instance of its dataclass";

#[test]
fn test_convert_object_passes_an_instance_of_the_dataclass() {
    for (target, mode, expected) in [
        ("app.Model", "object", vec![]),
        ("app.Model", "none", vec![PASSED_AS_DICT_CONFIG]),
        ("app.Model", "partial", vec![PASSED_AS_DICT_CONFIG]),
        (
            "app.Model",
            "all",
            vec![
                "Invalid value for 'train' of 'Model.__init__': expected 'TrainConfig', found 'dict[str, int]'",
            ],
        ),
        (
            "app.Plain",
            "object",
            vec![
                "Invalid value for 'train' of 'Plain.__init__': expected 'dict[Unknown, Unknown]', found 'TrainConfig'",
            ],
        ),
        ("app.Plain", "all", vec![]),
    ] {
        let config =
            format!("defaults:\n  - model\n  - _self_\n_target_: {target}\n_convert_: {mode}\n");
        let files = [
            ("app.py", CONVERT),
            ("conf/config.yaml", config.as_str()),
            (
                "omegaconf/__init__.py",
                "class ListConfig: ...\nclass DictConfig: ...\n",
            ),
        ];
        let expected: Vec<String> = expected
            .iter()
            .map(|message| format!("app.py:16:5: error: [invalid-argument-type] {message}"))
            .collect();
        assert_eq!(check(&files), expected, "{target} {mode}");
    }
}
