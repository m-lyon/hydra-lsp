mod common;

use crate::common::files::LAUNCHER;
use crate::common::rename::{launched, move_files, shown, workspace};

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
            "conf/config.yaml:5: name: ${hydra:runtime.choices.store@server.db}",
            "conf/server/a.yaml:2: - /store@db: mysql",
        ]
    );
    assert_eq!(
        move_files(&mut ctx, &[("conf/server", "conf/srv")]).await,
        [
            "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config srv/db@server.db=sqlite]",
            "conf/config.yaml:3: - srv@server: a",
            "conf/config.yaml:5: name: ${hydra:runtime.choices.srv/db@server.db}",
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
