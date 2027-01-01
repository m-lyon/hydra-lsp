mod common;

use crate::common::files::{LAUNCHER, PROJECT, write_venv};
use crate::common::rename::{launched, move_files, rename, shown, start, with_files, workspace};

const MYSQL: &str = "host: localhost\n";
const SQLITE: &str = "host: file\n";

#[tokio::test]
async fn a_new_config_name_changes_the_entries_and_the_overrides_that_select_it() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config db=mysql,sqlite]\ndefaults:\n  - db: mysql\n  - _self_\n",
        ),
        ("db/mysql.yaml", MYSQL),
        ("db/sqlite.yaml", SQLITE),
        (
            "experiment/big.yaml",
            "# @package _global_\ndefaults:\n  - override /db: mysql\n",
        ),
    ])
    .await;

    let changes = move_files(&mut ctx, &[("conf/db/mysql.yaml", "conf/db/maria.yaml")]).await;

    assert_eq!(
        changes,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config db=maria,sqlite]",
            "conf/config.yaml:3: - db: maria",
            "conf/experiment/big.yaml:3: - override /db: maria",
        ]
    );
}

#[tokio::test]
async fn a_config_in_another_group_keeps_its_package() {
    let config = "# hydrust: run[--main launch:main -cp . -cn config db=mysql]\ndefaults:\n  - db: mysql\n  - _self_\n";
    let moves = [("conf/db/mysql.yaml", "conf/store/mysql.yaml")];
    let mut ctx = launched(&[("config.yaml", config), ("db/mysql.yaml", MYSQL)]).await;
    assert_eq!(
        move_files(&mut ctx, &moves).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config store@db=mysql]",
            "conf/config.yaml:3: - store@db: mysql",
        ]
    );

    let with_header = format!("# @package db\n{MYSQL}");
    let mut ctx = launched(&[("config.yaml", config), ("db/mysql.yaml", &with_header)]).await;
    assert_eq!(
        move_files(&mut ctx, &moves).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config store=mysql]",
            "conf/config.yaml:3: - store: mysql",
        ]
    );
}

#[tokio::test]
async fn a_group_directory_moves_with_the_keys_of_its_nested_entries() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config server/db=sqlite]\ndefaults:\n  - server: a\n  - _self_\nname: ${hydra:runtime.choices.server/db}\n",
        ),
        ("server/a.yaml", "defaults:\n  - db: mysql\n"),
        ("server/db/mysql.yaml", MYSQL),
        ("server/db/sqlite.yaml", SQLITE),
    ])
    .await;

    assert_eq!(
        move_files(&mut ctx, &[("conf/server/db", "conf/store")]).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config store@server.db=sqlite]",
            "conf/server/a.yaml:2: - /store@db: mysql",
        ]
    );
    let message = "The new override key of a group has a `.`, and an interpolation cannot read such a key. Change the interpolation at conf/config.yaml:5 yourself.";
    assert_eq!(shown(&mut ctx).await, [message]);
    assert_eq!(
        move_files(&mut ctx, &[("conf/server", "conf/srv")]).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config srv/db@server.db=sqlite]",
            "conf/config.yaml:3: - srv@server: a",
        ]
    );
}

#[tokio::test]
async fn a_moved_config_still_finds_the_configs_that_it_selects() {
    let mut ctx = launched(&[
        ("config.yaml", "defaults:\n  - shared/two\n  - _self_\n"),
        ("shared/two.yaml", "defaults:\n  - three\n  - _self_\n"),
        ("shared/three.yaml", "a: 1\n"),
    ])
    .await;

    assert_eq!(
        move_files(&mut ctx, &[("conf/shared/two.yaml", "conf/lib/two.yaml")]).await,
        [
            "conf/config.yaml:2: - lib/two@shared",
            "conf/shared/two.yaml:2: - /shared/three@_here_",
        ]
    );
}

#[tokio::test]
async fn a_move_that_one_entry_cannot_follow_changes_nothing() {
    let files = [
        ("config.yaml", "defaults:\n  - db: mysql\n  - _self_\n"),
        ("db/mysql.yaml", MYSQL),
        ("db/sqlite.yaml", SQLITE),
        (
            "experiment/big.yaml",
            "# @package _global_\ndefaults:\n  - override /db: sqlite\n",
        ),
    ];
    for (new, reason) in [
        (
            "conf/store/mysql.yaml",
            "One entry selects from one group only. `override /db: sqlite` at conf/experiment/big.yaml:3 selects from `db`, and the moved config is in `store`",
        ),
        (
            "conf/mysql.yaml",
            "`db: mysql` at conf/config.yaml:2 selects from a group, and the moved config is in no group",
        ),
        (
            "old/mysql.yaml",
            "`db: mysql` at conf/config.yaml:2 selects a file that no launch can load at its new path",
        ),
        ("conf/db/1.yaml", "YAML does not read `1` as a string"),
    ] {
        let mut ctx = launched(&files).await;
        let changes = move_files(&mut ctx, &[("conf/db/mysql.yaml", new)]).await;
        assert_eq!(changes, ["none"], "{new}");
        let expected = format!("hydrust did not change the configs. {reason}");
        assert_eq!(shown(&mut ctx).await, [expected], "{new}");
    }
}

#[tokio::test]
async fn a_moved_module_changes_the_targets_and_the_launches() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let mut ctx = workspace(
        &[
            ("app/cli.py", &launcher),
            ("app/models.py", "class Net: ...\n"),
            ("app/other.py", "class Net: ...\n"),
            (
                "hydrust.toml",
                "[[context]]\nmain = \"app.cli:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"net._target_=app.models.Net\"]\n",
            ),
            (
                "conf/config.yaml",
                "net:\n  _target_: app.models.Net\nother:\n  _target_: app.other.Net\ntext: app.models.Net\n",
            ),
        ],
        true,
    )
    .await;

    assert_eq!(
        move_files(&mut ctx, &[("app/models.py", "app/nets/core.py")]).await,
        [
            "conf/config.yaml:2: _target_: app.nets.core.Net",
            "hydrust.toml:5: overrides = [\"net._target_=app.nets.core.Net\"]",
        ]
    );
    assert_eq!(
        move_files(&mut ctx, &[("app", "lib")]).await,
        [
            "conf/config.yaml:2: _target_: lib.models.Net",
            "conf/config.yaml:4: _target_: lib.other.Net",
            "hydrust.toml:2: main = \"lib.cli:main\"",
            "hydrust.toml:5: overrides = [\"net._target_=lib.models.Net\"]",
        ]
    );
    let changes = move_files(&mut ctx, &[("app/models.py", "app/my-nets.py")]).await;
    assert_eq!(changes, ["none"]);
    assert_eq!(
        shown(&mut ctx).await,
        [
            "hydrust did not change the configs. Python cannot import `app/my-nets`, and the configs use the module `app.models`"
        ]
    );
}

#[tokio::test]
async fn a_module_that_moves_to_another_source_root_gets_its_name_there() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let mut ctx = with_files(&[
        ("launch.py", &launcher),
        ("hydrust.toml", PROJECT),
        ("scripts/models.py", "class Net: ...\n"),
        ("src/app/layers.py", "class Layer: ...\n"),
        ("packages/my-pkg/src/my_pkg/__init__.py", ""),
        (
            "conf/config.yaml",
            "net:\n  _target_: scripts.models.Net\nlayer:\n  _target_: app.layers.Layer\n",
        ),
    ]);
    let root = ctx.workspace.path();
    let sources = ["src", "packages/my-pkg/src"].map(|path| root.join(path).display().to_string());
    write_venv(root, ".venv", &[("editable.pth", &sources.join("\n"))]);
    start(&mut ctx, true).await;

    for (moved, expected) in [
        (
            ("scripts/models.py", "src/app/models.py"),
            "2: _target_: app.models.Net",
        ),
        (
            ("src/app/layers.py", "packages/my-pkg/src/my_pkg/layers.py"),
            "4: _target_: my_pkg.layers.Layer",
        ),
        (
            ("src/app/layers.py", "src/app/nets/core.py"),
            "4: _target_: app.nets.core.Layer",
        ),
        (
            ("src/app/layers.py", "scripts/layers.py"),
            "4: _target_: scripts.layers.Layer",
        ),
    ] {
        let expected = format!("conf/config.yaml:{expected}");
        assert_eq!(
            move_files(&mut ctx, &[moved]).await,
            [expected],
            "{moved:?}"
        );
    }
    let changes = move_files(&mut ctx, &[("src", "source")]).await;
    assert_eq!(changes, Vec::<String>::new());
}

#[tokio::test]
async fn each_target_of_a_sweep_follows_its_module() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    for (before, after) in [("", ""), ("choice(", ")")] {
        let line = |models: &str, other: &str| {
            format!("overrides = ['net._target_={before}{models}.Net,{other}.Net{after}']")
        };
        let project = format!("{PROJECT}{}\n", line("app.models", "app.other"));
        let files = [
            ("launch.py", launcher.as_str()),
            ("app/models.py", "class Net: ...\n"),
            ("app/other.py", "class Net: ...\n"),
            ("hydrust.toml", &project),
            ("conf/config.yaml", "net:\n  _target_: ???\n"),
        ];
        let mut ctx = workspace(&files, true).await;
        for (moved, expected) in [
            (("app", "lib"), line("lib.models", "lib.other")),
            (
                ("app/other.py", "app/new.py"),
                line("app.models", "app.new"),
            ),
        ] {
            let expected = format!("hydrust.toml:5: {expected}");
            assert_eq!(
                move_files(&mut ctx, &[moved]).await,
                [expected],
                "{moved:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_target_in_the_sweeper_params_follows_its_module() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", PROJECT),
        ("app/models.py", "class Net: ...\n"),
        ("app/other.py", "class Net: ...\n"),
        (
            "conf/config.yaml",
            "hydra:\n  sweeper:\n    params:\n      net._target_: 'app.models.Net,app.other.Net'\n      text: app.models.Net\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    assert_eq!(
        move_files(&mut ctx, &[("app", "lib")]).await,
        ["conf/config.yaml:4: net._target_: 'lib.models.Net,lib.other.Net'"]
    );
}

#[tokio::test]
async fn a_group_reference_in_the_value_of_an_override_follows() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let line =
        |key: &str| format!("overrides = [\"hydra.run.dir=out/${{hydra:runtime.choices.{key}}}\"]");
    let project = format!("{PROJECT}{}\n", line("db"));
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", &project),
        ("conf/config.yaml", "defaults:\n  - db: mysql\n  - _self_\n"),
        ("conf/db/mysql.yaml", MYSQL),
    ];
    let mut ctx = workspace(&files, true).await;
    assert_eq!(
        move_files(&mut ctx, &[("conf/db", "conf/store")]).await,
        [
            "conf/config.yaml:2: - store@db: mysql".to_string(),
            format!("hydrust.toml:5: {}", line("store@db")),
        ]
    );
}

#[tokio::test]
async fn an_open_config_changes_as_it_is_in_the_editor() {
    let mut ctx = launched(&[
        ("config.yaml", "defaults:\n  - _self_\n"),
        ("db/mysql.yaml", MYSQL),
    ])
    .await;
    let edited = "defaults:\n  - db: mysql\n  - _self_\n";
    ctx.open_document("conf/config.yaml", edited.to_string())
        .await;
    ctx.write("conf/config.yaml", edited);

    assert_eq!(
        move_files(&mut ctx, &[("conf/db/mysql.yaml", "conf/db/maria.yaml")]).await,
        ["conf/config.yaml:2: - db: maria"]
    );
}

#[tokio::test]
async fn the_file_move_of_a_symbol_rename_gives_no_changes_and_no_message() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let project = format!("{PROJECT}overrides = [\"db=mysql\"]\n");
    let mut ctx = workspace(
        &[
            ("launch.py", &launcher),
            ("hydrust.toml", &project),
            ("conf/config.yaml", "defaults:\n  - db: mysql\n  - _self_\n"),
            ("conf/db/mysql.yaml", MYSQL),
        ],
        true,
    )
    .await;
    let moves = [("conf/db/mysql.yaml", "conf/db/maria.yaml")];
    assert_eq!(
        rename(&mut ctx, "conf/config.yaml", "db: my|sql", "maria")
            .await
            .unwrap(),
        [
            "conf/config.yaml:2: - db: maria",
            "hydrust.toml:5: overrides = [\"db=maria\"]",
            "conf/db/mysql.yaml -> conf/db/maria.yaml",
        ]
    );
    ctx.open_document("hydrust.toml", project.replace("mysql", "maria"))
        .await;

    assert_eq!(move_files(&mut ctx, &moves).await, ["none"]);
    assert!(ctx.shown.is_empty(), "{:?}", ctx.shown);

    // The same move in the file explorer.
    assert_eq!(move_files(&mut ctx, &moves).await, ["none"]);
    assert_eq!(
        shown(&mut ctx).await,
        ["hydrust did not change the configs. `hydrust.toml` has changes that are not saved"]
    );
}

#[tokio::test]
async fn a_launch_follows_its_config_directory() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let project = |directories: &str| {
        format!("[[context]]\nmain = \"app.cli:main\"\n{directories}\nconfig-name = \"config\"\n")
    };
    for (directories, moved, expected) in [
        (
            "config-path = \"pkg://app.conf\"",
            ("app", "lib"),
            vec![
                "main = \"lib.cli:main\"",
                "config-path = \"pkg://lib.conf\"",
            ],
        ),
        (
            "config-path = \"pkg://app/conf\"",
            ("app/conf", "app/configs"),
            vec!["config-path = \"pkg://app/configs\""],
        ),
        (
            "config-path = \"app/conf\"",
            ("app/conf", "configs"),
            vec!["config-path = \"configs\""],
        ),
        (
            "config-path = \"app/conf\"\nconfig-dir = \"extra/*/conf\"",
            ("extra", "more"),
            vec!["config-dir = \"more/*/conf\""],
        ),
        ("config-path = \"app/conf\"", ("extra", "more"), vec![]),
    ] {
        let project = project(directories);
        let files = [
            ("app/__init__.py", ""),
            ("app/cli.py", launcher.as_str()),
            ("app/conf/__init__.py", ""),
            ("app/conf/config.yaml", "a: 1\n"),
            ("extra/one/conf/db/mysql.yaml", MYSQL),
            ("hydrust.toml", &project),
        ];
        let mut ctx = workspace(&files, true).await;
        let changes = move_files(&mut ctx, &[moved]).await;
        let lines = changes.iter().map(|line| line.splitn(3, ':').nth(2));
        let lines: Vec<_> = lines.map(|line| line.unwrap().trim()).collect();
        assert_eq!(lines, expected, "{directories} {moved:?}");
        assert!(ctx.shown.is_empty(), "{:?}", ctx.shown);
    }
}

#[tokio::test]
async fn a_moved_directive_still_finds_its_config_directory() {
    let config = "# hydrust: run[--main launch:main -cp . -cn config]\na: 1\n";
    let mut ctx = launched(&[("config.yaml", config)]).await;
    assert_eq!(
        move_files(&mut ctx, &[("conf/config.yaml", "conf/sub/config.yaml")]).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp .. -cn sub/config]",
            "hydrust.toml:4: config-name = \"sub/config\"",
        ]
    );
    assert_eq!(
        move_files(&mut ctx, &[("conf", "configs")]).await,
        ["hydrust.toml:3: config-path = \"configs\""]
    );
}

#[tokio::test]
async fn a_config_name_with_a_space_follows_only_in_the_project_file() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let project = PROJECT.replace("\"config\"", "\"sub/config\"");
    let moved = ("conf/sub", "conf/my runs");
    let directive = "# hydrust: run[--main launch:main -cp .. -cn sub/config]\na: 1\n";
    for (config, expected) in [
        ("a: 1\n", "hydrust.toml:4: config-name = \"my runs/config\""),
        (directive, "none"),
    ] {
        let files = [
            ("launch.py", launcher.as_str()),
            ("hydrust.toml", &project),
            ("conf/sub/config.yaml", config),
        ];
        let mut ctx = workspace(&files, true).await;
        assert_eq!(move_files(&mut ctx, &[moved]).await, [expected]);
        if expected == "none" {
            assert_eq!(
                shown(&mut ctx).await,
                [
                    "hydrust did not change the configs. hydrust cannot write `my runs/config` in place of `sub/config` at conf/sub/config.yaml:1"
                ]
            );
        }
    }
}

#[tokio::test]
async fn an_option_that_an_override_cannot_have_changes_nothing() {
    let directive = "# hydrust: run[--main launch:main -cp . -cn config db=a/mysql]\n";
    let config = "defaults:\n  - db: a/mysql\n  - _self_\n";
    let with_directive = format!("{directive}{config}");
    let refused = |option: &str, line: u32| {
        format!(
            "hydrust did not change the configs. hydrust cannot write `{option}` in place of `a/mysql` at conf/config.yaml:{line}"
        )
    };
    for (config, new, expected, message) in [
        (
            &with_directive,
            "conf/db/b",
            vec![
                "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config db=b/mysql]",
                "conf/config.yaml:3: - db: b/mysql",
            ],
            None,
        ),
        (
            &with_directive,
            "conf/db/my a",
            vec!["none"],
            Some(refused("my a/mysql", 1)),
        ),
        (
            &with_directive,
            "conf/db/a,b",
            vec!["none"],
            Some(refused("a,b/mysql", 3)),
        ),
        (
            &config.to_string(),
            "conf/db/my a",
            vec!["conf/config.yaml:2: - db: my a/mysql"],
            None,
        ),
    ] {
        let mut ctx = launched(&[("config.yaml", config), ("db/a/mysql.yaml", MYSQL)]).await;
        assert_eq!(move_files(&mut ctx, &[("conf/db/a", new)]).await, expected);
        if let Some(message) = message {
            assert_eq!(shown(&mut ctx).await, [message]);
        }
    }
}

#[tokio::test]
async fn a_path_that_the_file_cannot_write_changes_nothing() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let entry = "defaults:\n  - db: a/mysql\n  - _self_\n";
    let project = PROJECT.replace("\"config\"", "\"a/config\"");
    let in_list = [("conf/config.yaml", entry), ("conf/db/a/mysql.yaml", MYSQL)];
    let in_project = [
        ("hydrust.toml", project.as_str()),
        ("conf/a/config.yaml", MYSQL),
    ];
    let list_line = "conf/config.yaml:2: - db: ";
    let project_line = "hydrust.toml:4: config-name = ";
    for (name, in_entry, in_string) in [
        ("x #y", false, true),
        ("[x", false, false),
        ("{x", false, true),
        ("it's", false, false),
        ("x@y", false, true),
        ("- x", false, false),
        ("x.y z", true, true),
    ] {
        for (files, old, is_valid) in [
            (in_list, "conf/db/a", in_entry),
            (in_project, "conf/a", in_string),
        ] {
            let mut files = files.to_vec();
            files.push(("launch.py", launcher.as_str()));
            if !files.iter().any(|(path, _)| *path == "hydrust.toml") {
                files.push(("hydrust.toml", PROJECT));
            }
            let mut ctx = workspace(&files, true).await;
            let new = format!("{}/{name}", old.rsplit_once('/').unwrap().0);
            let changes = move_files(&mut ctx, &[(old, &new)]).await;
            let expected = match (is_valid, old) {
                (false, _) => "none".to_string(),
                (true, "conf/a") => format!("{project_line}\"{name}/config\""),
                (true, _) => format!("{list_line}{name}/mysql"),
            };
            assert_eq!(changes, [expected], "{old} {name}");
        }
    }
}

#[tokio::test]
async fn a_directory_uri_with_a_slash_at_its_end_is_the_same_directory() {
    let mut ctx = launched(&[
        ("config.yaml", "defaults:\n  - db: mysql\n  - _self_\n"),
        ("db/mysql.yaml", MYSQL),
    ])
    .await;

    assert_eq!(
        move_files(&mut ctx, &[("conf/db/", "conf/store/")]).await,
        ["conf/config.yaml:2: - store@db: mysql"]
    );
}

#[tokio::test]
async fn a_primary_config_that_loses_its_package_gives_a_message() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let to_group = ("conf/config.yaml", "conf/sub/config.yaml");
    let in_group = ("conf/config.yaml", "conf/main.yaml");
    for (header, moved, has_message) in [
        ("", to_group, true),
        ("# @package _global_\n", to_group, false),
        ("", in_group, false),
    ] {
        let config = format!("{header}defaults:\n  - db: mysql\n  - _self_\n");
        let files = [
            ("launch.py", launcher.as_str()),
            ("hydrust.toml", PROJECT),
            ("conf/config.yaml", &config),
            ("conf/db/mysql.yaml", MYSQL),
        ];
        let mut ctx = workspace(&files, true).await;
        let changes = move_files(&mut ctx, &[moved]).await;
        let last = changes.last().unwrap();
        assert!(last.starts_with("hydrust.toml:4:"), "{changes:?}");
        if has_message {
            assert_eq!(
                shown(&mut ctx).await,
                [
                    "The package of the primary config changes with its group: `config` at hydrust.toml:4. To keep the package, add a `# @package` header with the old group, or with `_global_` if it had no group."
                ]
            );
        } else {
            assert!(ctx.shown.is_empty(), "{:?}", ctx.shown);
        }
    }
}

#[tokio::test]
async fn a_config_directory_that_leaves_its_pattern_gives_a_message() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        (
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-dir = \"extra/*/conf\"\nconfig-name = \"config\"\n",
        ),
        ("conf/config.yaml", "a: 1\n"),
        ("extra/one/conf/db/mysql.yaml", MYSQL),
    ];
    let mut ctx = workspace(&files, true).await;
    let moves = [("extra/one/conf", "extra/one/configs")];
    assert_eq!(move_files(&mut ctx, &moves).await, [""; 0]);
    assert_eq!(
        shown(&mut ctx).await,
        ["A config directory moves to a path that does not match `extra/*/conf`."]
    );
}

#[tokio::test]
async fn a_config_with_no_defaults_list_follows_if_no_launch_selects_it() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\n  - logger: csv\n  - _self_\n",
        ),
        ("db/mysql.yaml", MYSQL),
        ("db/sqlite.yaml", SQLITE),
        ("logger/csv.yaml", "a: 1\n"),
        ("logger/wandb.yaml", "group: ${hydra:runtime.choices.db}\n"),
        (
            "experiment/sweep.yaml",
            "# @package _global_\nhydra:\n  sweeper:\n    params:\n      db: mysql,sqlite\n",
        ),
    ])
    .await;
    assert_eq!(
        move_files(&mut ctx, &[("conf/db", "conf/store")]).await,
        [
            "conf/config.yaml:2: - store@db: mysql",
            "conf/experiment/sweep.yaml:5: store@db: mysql,sqlite",
            "conf/logger/wandb.yaml:1: group: ${hydra:runtime.choices.store@db}",
        ]
    );
}

#[tokio::test]
async fn a_config_of_a_hydra_group_changes_the_entries_that_select_it() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config hydra/launcher=custom]\ndefaults:\n  - hydra: default\n  - override hydra/launcher: custom\n  - override hydra/sweeper: optuna\n  - _self_\n",
        ),
        ("hydra/default.yaml", "a: 1\n"),
        ("hydra/launcher/custom.yaml", "a: 1\n"),
        ("hydra/sweeper/other.yaml", "a: 1\n"),
    ])
    .await;
    let launcher = "conf/hydra/launcher/custom.yaml";
    assert_eq!(
        move_files(&mut ctx, &[(launcher, "conf/hydra/launcher/slurm.yaml")]).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config hydra/launcher=slurm]",
            "conf/config.yaml:4: - override hydra/launcher: slurm",
        ]
    );
    assert_eq!(
        move_files(
            &mut ctx,
            &[("conf/hydra/default.yaml", "conf/hydra/own.yaml")]
        )
        .await,
        ["conf/config.yaml:3: - hydra: own"]
    );
    let moves = [("conf/hydra/sweeper", "conf/hydra/sweepers")];
    assert_eq!(move_files(&mut ctx, &moves).await, [""; 0]);
    assert_eq!(
        move_files(&mut ctx, &[(launcher, "conf/store/custom.yaml")]).await,
        ["none"]
    );
    assert!(shown(&mut ctx).await[0].contains("Hydra reads the group `hydra/launcher` only"));
}

#[tokio::test]
async fn a_config_in_another_group_still_selects_from_the_hydra_groups() {
    let config = |entries: &str| format!("# @package _global_\ndefaults:\n{entries}  - _self_\n");
    let relative = config(
        "  - hydra/job_logging/disabled\n  - hydra/own\n  - hydra/env: custom\n  - override hydra/launcher: joblib\n",
    );
    let absolute =
        config("  - /hydra/job_logging/disabled\n  - override /hydra/launcher: joblib\n");
    let to_group = ("conf/config.yaml", "conf/sub/config.yaml");
    let in_group = ("conf/config.yaml", "conf/main.yaml");
    for (config, moved, expected) in [
        (
            &relative,
            to_group,
            vec![
                "conf/config.yaml:3: - /hydra/job_logging/disabled",
                "conf/config.yaml:4: - /hydra/own",
                "conf/config.yaml:5: - /hydra/env: custom",
                "conf/config.yaml:6: - override /hydra/launcher: joblib",
                "hydrust.toml:4: config-name = \"sub/config\"",
            ],
        ),
        (
            &relative,
            in_group,
            vec!["hydrust.toml:4: config-name = \"main\""],
        ),
        (
            &absolute,
            to_group,
            vec!["hydrust.toml:4: config-name = \"sub/config\""],
        ),
    ] {
        let files = [
            ("config.yaml", config.as_str()),
            ("hydra/own.yaml", "a: 1\n"),
        ];
        let mut ctx = launched(&files).await;
        assert_eq!(move_files(&mut ctx, &[moved]).await, expected, "{moved:?}");
    }
}

#[tokio::test]
async fn a_config_name_that_leaves_the_config_directory_follows() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let sbc = "conf/full/benchmark/sbc.yaml";
    let files = [
        ("launch.py", launcher.as_str()),
        ("conf/benchmark/config.yaml", "a: 1\n"),
        (
            sbc,
            "# @package _global_\n# hydrust: run[--main launch:main -cp ../../benchmark -cn ../full/benchmark/sbc]\ndefaults:\n  - part\n  - _self_\n",
        ),
        ("conf/full/benchmark/part.yaml", "a: 1\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let directive = |name: &str| {
        format!("{sbc}:2: # hydrust: run[--main launch:main -cp ../../benchmark -cn {name}]")
    };
    for (moved, expected) in [
        (("conf", "configs"), vec![]),
        (
            (sbc, "conf/full/benchmark/sbc2.yaml"),
            vec![directive("../full/benchmark/sbc2")],
        ),
        (
            ("conf/full", "conf/all"),
            vec![directive("../all/benchmark/sbc")],
        ),
        (
            (
                "conf/full/benchmark/part.yaml",
                "conf/full/benchmark/piece.yaml",
            ),
            vec![format!("{sbc}:4: - piece")],
        ),
    ] {
        assert_eq!(move_files(&mut ctx, &[moved]).await, expected, "{moved:?}");
        assert!(ctx.shown.is_empty(), "{:?}", ctx.shown);
    }
}

#[tokio::test]
async fn a_config_name_pattern_follows_its_directory() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        (
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf/benchmark\"\nconfig-name = [\"*\", \"../full/benchmark/*\"]\n",
        ),
        ("conf/benchmark/config.yaml", "a: 1\n"),
        ("conf/full/benchmark/sbc.yaml", "a: 1\n"),
        ("conf/full/benchmark/other.yaml", "a: 1\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    for (moved, expected) in [
        (
            ("conf/full", "conf/all"),
            vec!["hydrust.toml:4: config-name = [\"*\", \"../all/benchmark/*\"]"],
        ),
        (
            ("conf/benchmark", "conf/sub/benchmark"),
            vec![
                "hydrust.toml:3: config-path = \"conf/sub/benchmark\"",
                "hydrust.toml:4: config-name = [\"*\", \"../../full/benchmark/*\"]",
            ],
        ),
        (
            (
                "conf/full/benchmark/sbc.yaml",
                "conf/full/benchmark/sbc2.yaml",
            ),
            vec![],
        ),
    ] {
        assert_eq!(move_files(&mut ctx, &[moved]).await, expected, "{moved:?}");
    }
}

#[tokio::test]
async fn a_launch_in_the_config_directory_of_another_launch_follows() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let project = format!("{PROJECT}\n{PROJECT}").replacen("\"conf\"", "\"conf/benchmark\"", 1);
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", &project),
        ("conf/config.yaml", "a: 1\n"),
        ("conf/db/mysql.yaml", MYSQL),
        (
            "conf/benchmark/config.yaml",
            "defaults:\n  - model: big\n  - /db: mysql\n  - _self_\n",
        ),
        ("conf/benchmark/model/big.yaml", "a: 1\n"),
        ("conf/benchmark/db/mysql.yaml", MYSQL),
    ];
    let mut ctx = workspace(&files, true).await;
    for (moved, expected) in [
        (
            (
                "conf/benchmark/model/big.yaml",
                "conf/benchmark/model/large.yaml",
            ),
            "conf/benchmark/config.yaml:2: - model: large",
        ),
        (
            ("conf/benchmark", "conf/bench"),
            "hydrust.toml:3: config-path = \"conf/bench\"",
        ),
    ] {
        assert_eq!(
            move_files(&mut ctx, &[moved]).await,
            [expected],
            "{moved:?}"
        );
    }

    let moved = ("conf/db/mysql.yaml", "conf/db/maria.yaml");
    assert_eq!(move_files(&mut ctx, &[moved]).await, ["none"]);
    assert_eq!(
        shown(&mut ctx).await,
        [
            "hydrust did not change the configs. Two launches read `conf/benchmark/config.yaml` in different ways"
        ]
    );
}

#[tokio::test]
async fn a_config_name_that_stays_is_not_checked() {
    let files = [
        ("config.yaml", "defaults:\n  - exp/2024\n  - _self_\n"),
        ("exp/2024.yaml", "# @package _global_\na: 1\n"),
    ];
    let mut ctx = launched(&files).await;
    assert_eq!(
        move_files(&mut ctx, &[("conf/exp", "conf/runs")]).await,
        ["conf/config.yaml:2: - runs/2024"]
    );
    for (new, name) in [("conf/exp/1.yaml", "1"), ("conf/2024.yaml", "2024")] {
        let mut ctx = launched(&files).await;
        let moved = ("conf/exp/2024.yaml", new);
        assert_eq!(move_files(&mut ctx, &[moved]).await, ["none"], "{new}");
        let expected =
            format!("hydrust did not change the configs. YAML does not read `{name}` as a string");
        assert_eq!(shown(&mut ctx).await, [expected], "{new}");
    }
}

#[tokio::test]
async fn the_roots_of_the_hydra_searchpath_follow() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", PROJECT),
        ("app/__init__.py", ""),
        ("app/conf/__init__.py", ""),
        ("extra/db/mysql.yaml", MYSQL),
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nhydra:\n  searchpath:\n    - pkg://app/conf\n    - pkg://app.conf\n    - file://extra\n    - extra/sub\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    for (moved, expected) in [
        (
            ("app", "lib"),
            vec![
                "conf/config.yaml:6: - pkg://lib/conf",
                "conf/config.yaml:7: - pkg://lib.conf",
            ],
        ),
        (
            ("app/conf", "app/configs"),
            vec![
                "conf/config.yaml:6: - pkg://app/configs",
                "conf/config.yaml:7: - pkg://app.configs",
            ],
        ),
        (
            ("extra", "more"),
            vec![
                "conf/config.yaml:8: - file://more",
                "conf/config.yaml:9: - more/sub",
            ],
        ),
        (
            ("conf", "configs"),
            vec!["hydrust.toml:3: config-path = \"configs\""],
        ),
    ] {
        assert_eq!(move_files(&mut ctx, &[moved]).await, expected, "{moved:?}");
    }
}

#[tokio::test]
async fn an_entry_of_a_nested_config_directory_changes_only_if_its_config_moves() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let project = format!("{PROJECT}config-dir = \"conf/extra\"\n");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", &project),
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - logger: csv\n  - _self_\n",
        ),
        ("conf/logger/csv.yaml", "a: 1\n"),
        ("conf/extra/db/mysql.yaml", MYSQL),
    ];
    let mut ctx = workspace(&files, true).await;
    for (moved, expected) in [
        (
            ("conf/logger/csv.yaml", "conf/logger/tsv.yaml"),
            vec!["conf/config.yaml:3: - logger: tsv"],
        ),
        (
            ("conf/extra/db/mysql.yaml", "conf/extra/db/maria.yaml"),
            vec!["conf/config.yaml:2: - db: maria"],
        ),
        (
            ("conf", "configs"),
            vec![
                "hydrust.toml:3: config-path = \"configs\"",
                "hydrust.toml:5: config-dir = \"configs/extra\"",
            ],
        ),
    ] {
        assert_eq!(move_files(&mut ctx, &[moved]).await, expected, "{moved:?}");
    }
}

#[tokio::test]
async fn a_group_with_no_known_option_keeps_the_package_of_its_configs() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let own = "# @package _global_\na: 1\n";
    let moves = [("conf/experiment", "conf/experiments")];
    let null = "defaults:\n  - experiment: null\n  - _self_\n";
    let wildcard = format!("{PROJECT}overrides = [\"+experiment=*\"]\n");
    for (project, config, place) in [
        (PROJECT, null, "conf/config.yaml:2: - KEY: null"),
        (
            &wildcard,
            "a: 1\n",
            "hydrust.toml:5: overrides = [\"+KEY=*\"]",
        ),
    ] {
        for (small, key) in [
            (own, Some("experiments")),
            ("a: 1\n", Some("experiments@experiment")),
            ("a: 1\n", None),
        ] {
            let big = match key {
                Some(_) => small,
                None => own,
            };
            let files = [
                ("launch.py", launcher.as_str()),
                ("hydrust.toml", project),
                ("conf/config.yaml", config),
                ("conf/experiment/big.yaml", big),
                ("conf/experiment/small.yaml", small),
            ];
            let mut ctx = workspace(&files, true).await;
            let changes = move_files(&mut ctx, &moves).await;
            match key {
                Some(key) => assert_eq!(changes, [place.replace("KEY", key)]),
                None => {
                    assert_eq!(changes, ["none"]);
                    let message = &shown(&mut ctx).await[0];
                    assert!(message.contains("Only some of the configs"), "{message}");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_group_with_no_known_option_follows_only_if_each_config_directory_moves_it() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let own = "# @package _global_\na: 1\n";
    for (directory, first, second) in [
        (
            "experiments/*/configs",
            "experiments/a/configs",
            "experiments/b/configs",
        ),
        ("experiments/a/configs", "experiments/a/configs", "conf"),
    ] {
        let project =
            format!("{PROJECT}config-dir = \"{directory}\"\noverrides = [\"+experiment=*\"]\n");
        let one = format!("{first}/experiment/one.yaml");
        let two = format!("{second}/experiment/two.yaml");
        let files = [
            ("launch.py", launcher.as_str()),
            ("hydrust.toml", &project),
            ("conf/config.yaml", "a: 1\n"),
            (&one, own),
            (&two, own),
            ("experiments/c/configs/other/three.yaml", "a: 1\n"),
        ];
        let mut ctx = workspace(&files, true).await;
        let (a, new_a) = (format!("{first}/experiment"), format!("{first}/exp"));
        let (b, new_b) = (format!("{second}/experiment"), format!("{second}/exp"));
        assert_eq!(
            move_files(&mut ctx, &[(&a, &new_a), (&b, &new_b)]).await,
            ["hydrust.toml:6: overrides = [\"+exp=*\"]"]
        );
        assert_eq!(move_files(&mut ctx, &[(&a, &new_a)]).await, ["none"]);
        assert_eq!(
            shown(&mut ctx).await,
            [
                "hydrust did not change the configs. `+experiment=*` at hydrust.toml:6 selects from the group `experiment` of several config directories, and only some of them move"
            ]
        );
    }
}
