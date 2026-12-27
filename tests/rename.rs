mod common;

use std::collections::BTreeMap;

use tower_lsp::lsp_types::request::{PrepareRenameRequest, Rename};
use tower_lsp::lsp_types::*;

use crate::common::files::{LAUNCHER, PROJECT, write_venv};
use crate::common::*;

/// A server for a workspace with `files`, with a client that can rename files if `rename_files`.
async fn workspace(files: &[(&str, &str)], rename_files: bool) -> TestContext {
    let mut ctx = with_files(files);
    start(&mut ctx, rename_files).await;
    ctx
}

fn with_files(files: &[(&str, &str)]) -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    for entry in std::fs::read_dir(ctx.workspace.path()).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => std::fs::remove_dir_all(path).unwrap(),
            false => std::fs::remove_file(path).unwrap(),
        }
    }
    for (path, text) in files {
        ctx.write(path, text);
    }
    ctx
}

async fn start(ctx: &mut TestContext, rename_files: bool) {
    let interpreter = ctx.workspace.path().join(".venv");
    let settings = serde_json::json!({ "pythonInterpreter": interpreter.to_str().unwrap() });
    let mut params = ctx.initialize_params(Default::default(), Some(settings));
    let workspace = params.capabilities.workspace.as_mut().unwrap();
    workspace.workspace_edit = Some(WorkspaceEditClientCapabilities {
        document_changes: Some(true),
        resource_operations: rename_files.then(|| vec![ResourceOperationKind::Rename]),
        ..Default::default()
    });
    params.capabilities.text_document.as_mut().unwrap().rename = Some(RenameClientCapabilities {
        prepare_support: Some(true),
        ..Default::default()
    });
    ctx.request::<request::Initialize>(params).await;
    ctx.notify::<notification::Initialized>(InitializedParams {})
        .await;
}

/// `PROJECT` and `LAUNCHER` with `files` in `conf`.
async fn launched(files: &[(&str, &str)]) -> TestContext {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let mut all = vec![
        ("launch.py".to_string(), launcher.as_str()),
        ("hydrust.toml".to_string(), PROJECT),
    ];
    all.extend(
        files
            .iter()
            .map(|(path, text)| (format!("conf/{path}"), *text)),
    );
    let all: Vec<_> = all
        .iter()
        .map(|(path, text)| (path.as_str(), *text))
        .collect();
    workspace(&all, true).await
}

/// The position of `|` in `cursor`, a part of the text of `path`.
fn position(text: &str, cursor: &str) -> Position {
    let before = cursor.find('|').expect("a cursor");
    let part = cursor.replace('|', "");
    let found: Vec<_> = text.match_indices(&part).collect();
    assert_eq!(found.len(), 1, "{part:?} in {text}");
    let offset = found[0].0 + before;
    let line = text[..offset].matches('\n').count();
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    Position::new(line as u32, (offset - start) as u32)
}

/// Open `path` and rename the name at `cursor`. Gives each line that changes, then each file
/// that gets a new name.
async fn rename(
    ctx: &mut TestContext,
    path: &str,
    cursor: &str,
    new_name: &str,
) -> Result<Vec<String>, String> {
    let text = ctx.read(path);
    ctx.open_document(path, text.clone()).await;
    let params = RenameParams {
        text_document_position: ctx.cursor(path, position(&text, cursor)),
        new_name: new_name.to_string(),
        work_done_progress_params: Default::default(),
    };
    let edit = ctx.try_request::<Rename>(params).await?;
    Ok(edit.map_or_else(|| vec!["none".to_string()], |edit| changes(ctx, edit)))
}

/// The messages that the server showed, after at least one.
async fn shown(ctx: &mut TestContext) -> &[String] {
    if ctx.shown.is_empty() {
        let shown = ctx.recv_until(|message| message["method"] == "window/showMessage");
        let shown = shown.await.pop().unwrap();
        ctx.shown
            .push(shown["params"]["message"].as_str().unwrap().to_string());
    }
    &ctx.shown
}

fn changes(ctx: &TestContext, edit: WorkspaceEdit) -> Vec<String> {
    let root = ctx.workspace.path().to_path_buf();
    let relative = |uri: &Url| {
        let path = uri.to_file_path().unwrap();
        let path = path.strip_prefix(&root).unwrap();
        path.to_str().unwrap().replace('\\', "/")
    };
    let mut changes = Vec::new();
    let mut files = Vec::new();
    let mut texts: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
    for (uri, edits) in edit.changes.unwrap_or_default() {
        texts.insert(relative(&uri), edits);
    }
    if let Some(operations) = edit.document_changes {
        let operations = match operations {
            DocumentChanges::Edits(edits) => edits
                .into_iter()
                .map(DocumentChangeOperation::Edit)
                .collect(),
            DocumentChanges::Operations(operations) => operations,
        };
        for operation in operations {
            match operation {
                DocumentChangeOperation::Edit(edit) => {
                    assert!(files.is_empty(), "text edits come before file renames");
                    let edits = edit.edits.into_iter().map(|edit| match edit {
                        OneOf::Left(edit) => edit,
                        OneOf::Right(edit) => edit.text_edit,
                    });
                    texts.insert(relative(&edit.text_document.uri), edits.collect());
                }
                DocumentChangeOperation::Op(ResourceOp::Rename(file)) => {
                    let (old, new) = (relative(&file.old_uri), relative(&file.new_uri));
                    files.push(format!("{old} -> {new}"));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    for (path, mut edits) in texts {
        let mut lines: Vec<String> = ctx.read(&path).lines().map(str::to_string).collect();
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
        let mut changed: Vec<usize> = Vec::new();
        for edit in edits {
            let line = edit.range.start.line as usize;
            let (start, end) = (edit.range.start.character, edit.range.end.character);
            lines[line].replace_range(start as usize..end as usize, &edit.new_text);
            changed.push(line);
        }
        changed.sort();
        changed.dedup();
        for line in changed {
            changes.push(format!("{path}:{}: {}", line + 1, lines[line].trim()));
        }
    }
    changes.extend(files);
    changes
}

const MYSQL: &str = "host: localhost\nport: 3306\nurl: ${.host}:${db.port}\n";

#[tokio::test]
async fn a_key_changes_in_every_config_of_the_launch_and_in_the_other_options() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nport: 1\nurl: ${db.port}/${port}\n",
        ),
        ("db/mysql.yaml", MYSQL),
        ("db/sqlite.yaml", "port: 0\npath: ${.port}\n"),
        ("server/a.yaml", "port: 80\n"),
        (
            "experiment/big.yaml",
            "# @package _global_\ndb:\n  port: 9\n",
        ),
    ])
    .await;
    let expected = vec![
        "conf/config.yaml:5: url: ${db.db_port}/${port}",
        "conf/db/mysql.yaml:2: db_port: 3306",
        "conf/db/mysql.yaml:3: url: ${.host}:${db.db_port}",
        "conf/db/sqlite.yaml:1: db_port: 0",
        "conf/db/sqlite.yaml:2: path: ${.db_port}",
        "conf/experiment/big.yaml:3: db_port: 9",
    ];
    for (path, cursor) in [
        ("conf/db/mysql.yaml", "po|rt: 3306"),
        ("conf/config.yaml", "db.port|"),
        ("conf/experiment/big.yaml", "|port"),
    ] {
        let found = rename(&mut ctx, path, cursor, "db_port").await.unwrap();
        assert_eq!(found, expected, "{path}");
    }
}

#[tokio::test]
async fn a_group_changes_with_its_directory_and_its_key() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nurl: ${db.port}\nkind: ${hydra:runtime.choices.db}\n",
        ),
        ("db/mysql.yaml", MYSQL),
        (
            "experiment/big.yaml",
            "# @package _global_\ndefaults:\n  - override /db: sqlite\ndb:\n  port: 9\n",
        ),
        ("db/sqlite.yaml", "port: 0\n"),
    ])
    .await;
    let expected = vec![
        "conf/config.yaml:2: - database: mysql",
        "conf/config.yaml:4: url: ${database.port}",
        "conf/config.yaml:5: kind: ${hydra:runtime.choices.database}",
        "conf/db/mysql.yaml:3: url: ${.host}:${database.port}",
        "conf/experiment/big.yaml:3: - override /database: sqlite",
        "conf/experiment/big.yaml:4: database:",
        "conf/db -> conf/database",
    ];
    for (path, cursor) in [
        ("conf/config.yaml", "d|b: mysql"),
        ("conf/config.yaml", "{d|b.port"),
        ("conf/experiment/big.yaml", "\ndb|:"),
    ] {
        let found = rename(&mut ctx, path, cursor, "database").await.unwrap();
        assert_eq!(found, expected, "{path} {cursor}");
    }
}

#[tokio::test]
async fn a_group_changes_in_the_runtime_choices_of_hydra_configs_and_overrides() {
    let project = format!(
        "{PROJECT}overrides = [\"hydra.run.dir=out/${{hydra:runtime.choices.db}}/${{oc.env:db}}\"]\n"
    );
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", &project),
        ("conf/config.yaml", "defaults:\n  - db: mysql\n"),
        ("conf/db/mysql.yaml", "port: 1\n"),
        (
            "conf/hydra/default.yaml",
            "run:\n  dir: 'out/${hydra:runtime.choices.db}/${oc.env:db}'\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "conf/config.yaml", "|db: mysql", "database").await;
    let expected = [
        "conf/config.yaml:2: - database: mysql",
        "conf/hydra/default.yaml:2: dir: 'out/${hydra:runtime.choices.database}/${oc.env:db}'",
        "hydrust.toml:5: overrides = [\"hydra.run.dir=out/${hydra:runtime.choices.database}/${oc.env:db}\"]",
        "conf/db -> conf/database",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn an_option_changes_with_its_file() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nname: mysql\n",
        ),
        ("db/mysql.yaml", MYSQL),
        ("db/local.yaml", "defaults:\n  - mysql\n  - _self_\n"),
    ])
    .await;
    let found = rename(&mut ctx, "conf/config.yaml", "db: my|sql", "maria.v2")
        .await
        .unwrap();
    assert_eq!(
        found,
        [
            "conf/config.yaml:2: - db: maria.v2",
            "conf/db/local.yaml:2: - maria.v2",
            "conf/db/mysql.yaml -> conf/db/maria.v2.yaml",
        ]
    );
}

#[tokio::test]
async fn a_package_keeps_the_key_of_a_renamed_group() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nurl: ${conn.port}\n",
        ),
        ("db/mysql.yaml", "# @package conn\nport: 1\n"),
    ])
    .await;
    let found = rename(&mut ctx, "conf/config.yaml", "|db: mysql", "database").await;
    let expected = [
        "conf/config.yaml:2: - database: mysql",
        "conf/db -> conf/database",
    ];
    assert_eq!(found.unwrap(), expected);

    let found = rename(&mut ctx, "conf/config.yaml", "c|onn", "link").await;
    let expected = [
        "conf/config.yaml:4: url: ${link.port}",
        "conf/db/mysql.yaml:1: # @package link",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn overrides_change_in_directives_and_in_the_project_file() {
    let project = format!(
        "{PROJECT}overrides = [\n  [\"db=sqlite\", 'db.port=1'],\n  [\"+extra={{port: ${{db.port}}}}\"],\n]\n"
    );
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", &project),
        (
            "conf/config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config db=mysql 'db.port=2']\ndefaults:\n  - db: mysql\n",
        ),
        ("conf/db/mysql.yaml", MYSQL),
        ("conf/db/sqlite.yaml", "port: 0\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "conf/db/mysql.yaml", "|port: 3306", "p").await;
    let expected = [
        "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config db=mysql 'db.p=2']",
        "conf/db/mysql.yaml:2: p: 3306",
        "conf/db/mysql.yaml:3: url: ${.host}:${db.p}",
        "conf/db/sqlite.yaml:1: p: 0",
        "hydrust.toml:6: [\"db=sqlite\", 'db.p=1'],",
        "hydrust.toml:7: [\"+extra={port: ${db.p}}\"],",
    ];
    assert_eq!(found.unwrap(), expected);

    let found = rename(&mut ctx, "conf/config.yaml", "config db=my|sql", "maria").await;
    let expected = [
        "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn config db=maria 'db.port=2']",
        "conf/config.yaml:3: - db: maria",
        "conf/db/mysql.yaml -> conf/db/maria.yaml",
    ];
    assert_eq!(found.unwrap(), expected);

    let found = rename(&mut ctx, "conf/config.yaml", "-cn con|fig", "main").await;
    let expected = [
        "conf/config.yaml:1: # hydrust: run[--main launch:main -cp . -cn main db=mysql 'db.port=2']",
        "hydrust.toml:4: config-name = \"main\"",
        "conf/config.yaml -> conf/main.yaml",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn a_name_that_python_or_hydra_defines_stays() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\n  - stored: a\n  - _self_\n\
             net:\n  _target_: net.Net\n  width: 1\n  extra: 2\nother: 1\nhydra:\n  verbose: true\n",
        ),
        ("db/mysql.yaml", MYSQL),
        ("db/other.yaml", "port: 1\n"),
    ])
    .await;
    ctx.write(
        "launch.py",
        &format!(
            "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store(group=\"stored\", name=\"a\", node={{\"x\": 1}})\n{}",
            LAUNCHER.replace("VERSION", "None")
        ),
    );
    ctx.write(
        "net.py",
        "class Net:\n    def __init__(self, width, **kwargs): ...\n",
    );
    let config = "conf/config.yaml";
    for (cursor, new_name, message) in [
        ("wid|th", "w", "`width` is an argument of `net.Net`"),
        ("net|.Net", "w", "`_target_` names Python code"),
        ("_tar|get_", "w", "Hydra defines `_target_`"),
        ("def|aults", "w", "Hydra defines `defaults`"),
        ("hyd|ra:", "w", "Hydra defines `hydra`"),
        ("verb|ose", "w", "Hydra defines the keys of its own config"),
        ("oth|er", "net", "already has the key `net`"),
        ("oth|er", "a.b", "`a.b` is not a valid name"),
        ("oth|er", "true", "YAML does not read `true` as a string"),
        ("oth|er", "_self_", "Hydra defines `_self_`"),
        ("my|sql", "other", "`conf/db/other.yaml` already exists"),
        ("stor|ed", "w", "in `ConfigStore`"),
    ] {
        let found = rename(&mut ctx, config, cursor, new_name).await;
        let error = found.expect_err(cursor);
        assert!(error.contains(message), "{cursor}: {error}");
    }
    let found = rename(&mut ctx, config, "ext|ra", "more").await;
    assert_eq!(found.unwrap(), ["conf/config.yaml:8: more: 2"]);
}

#[tokio::test]
async fn a_client_without_file_renames_renames_the_file_first() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", PROJECT),
        ("conf/config.yaml", "defaults:\n  - db: mysql\n"),
        ("conf/db/mysql.yaml", MYSQL),
    ];
    let mut ctx = workspace(&files, false).await;
    let found = rename(&mut ctx, "conf/config.yaml", "my|sql", "maria").await;
    let message = "Your editor does not support file renames. Rename `conf/db/mysql.yaml` first";
    assert_eq!(found.unwrap_err(), message);

    let root = ctx.workspace.path().join("conf/db");
    std::fs::rename(root.join("mysql.yaml"), root.join("maria.yaml")).unwrap();
    ctx.notify_watched("conf/db/mysql.yaml", FileChangeType::DELETED)
        .await;
    ctx.notify_watched("conf/db/maria.yaml", FileChangeType::CREATED)
        .await;
    let found = rename(&mut ctx, "conf/config.yaml", "my|sql", "maria").await;
    assert_eq!(found.unwrap(), ["conf/config.yaml:2: - db: maria"]);
}

#[tokio::test]
async fn a_compose_call_keeps_the_old_name_and_a_message_says_so() {
    let files = [
        (
            "test_app.py",
            "from hydra import compose, initialize\n\ndef test():\n    with initialize(version_base=None, config_path=\"conf\"):\n        compose(\"config\", overrides=[\"db.port=1\"])\n",
        ),
        ("conf/config.yaml", "defaults:\n  - db: mysql\n"),
        ("conf/db/mysql.yaml", MYSQL),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "conf/db/mysql.yaml", "|port: 3306", "p").await;
    let expected = [
        "conf/db/mysql.yaml:2: p: 3306",
        "conf/db/mysql.yaml:3: url: ${.host}:${db.p}",
    ];
    assert_eq!(found.unwrap(), expected);
    let message = "hydrust does not change Python code. Change `port` to `p` in the Hydra calls at test_app.py:5.";
    assert_eq!(shown(&mut ctx).await, [message]);
}

#[tokio::test]
async fn an_option_in_the_name_of_another_config_gives_a_message() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - dataset: imagenet\n  - model: resnet\n  - db: mysql\n  - optional dataset_model: ${dataset}_${model}\n",
        ),
        ("dataset/imagenet.yaml", "size: 1\n"),
        ("model/resnet.yaml", "depth: 1\n"),
        ("db/mysql.yaml", "port: 1\n"),
        ("dataset_model/imagenet_resnet.yaml", "lr: 1\n"),
    ])
    .await;
    let config = "conf/config.yaml";
    let expected = [
        "conf/config.yaml:4: - db: maria",
        "conf/db/mysql.yaml -> conf/db/maria.yaml",
    ];
    let found = rename(&mut ctx, config, "my|sql", "maria").await;
    assert_eq!(found.unwrap(), expected);
    let expected = [
        "conf/config.yaml:2: - dataset: imagenet1k",
        "conf/dataset/imagenet.yaml -> conf/dataset/imagenet1k.yaml",
    ];
    let found = rename(&mut ctx, config, "image|net", "imagenet1k").await;
    assert_eq!(found.unwrap(), expected);
    let message = "The defaults-list entries at conf/config.yaml:5 use `imagenet` in the name of a config. Check the files that they select.";
    assert_eq!(shown(&mut ctx).await, [message]);
}

#[tokio::test]
async fn a_group_changes_with_the_key_that_a_group_package_gives() {
    let files = [
        (
            "config.yaml",
            "defaults:\n  - db@_group_.main: mysql\n  - db@conn: mysql\n  - _self_\nurl: ${db.main.port} ${conn.port}\n",
        ),
        ("db/mysql.yaml", "port: 1\n"),
    ];
    let mut ctx = launched(&files).await;
    let expected: &[&str] = &[
        "conf/config.yaml:2: - database@_group_.main: mysql",
        "conf/config.yaml:3: - database@conn: mysql",
        "conf/config.yaml:5: url: ${database.main.port} ${conn.port}",
        "conf/db -> conf/database",
    ];
    let config = "conf/config.yaml";
    let renames = [
        (config, "d|b@_group_", "database", expected),
        (config, "{d|b.main", "database", expected),
    ];
    check(&mut ctx, &renames).await;
}

#[tokio::test]
async fn a_group_header_gives_the_key_of_the_group_only_below_1_2() {
    for (version, url) in [("'1.1'", "database"), ("'1.2'", "db")] {
        let launcher = LAUNCHER.replace("VERSION", version);
        let files = [
            ("launch.py", launcher.as_str()),
            ("hydrust.toml", PROJECT),
            (
                "conf/config.yaml",
                "defaults:\n  - db: mysql\n  - _self_\nurl: ${db.x.port}\n",
            ),
            ("conf/db/mysql.yaml", "# @package _group_.x\nport: 1\n"),
        ];
        let mut ctx = workspace(&files, true).await;
        let found = rename(&mut ctx, "conf/config.yaml", "d|b: mysql", "database").await;
        let mut expected = vec!["conf/config.yaml:2: - database: mysql".to_string()];
        if url == "database" {
            expected.push("conf/config.yaml:4: url: ${database.x.port}".to_string());
        }
        expected.push("conf/db -> conf/database".to_string());
        assert_eq!(found.unwrap(), expected, "{version}");
    }
}

#[tokio::test]
async fn an_interpolation_of_a_defaults_list_changes_with_each_part_of_its_group() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db/engine: inno\n  - db/engine@backup: my\n  - tuning: ${db/engine}_fast\n  - copies: ${db/engine@backup}\n  - combos/${db/engine}_x\n",
        ),
        ("db/engine/inno.yaml", "size: 1\n"),
        ("db/engine/my.yaml", "size: 2\n"),
        ("tuning/inno_fast.yaml", "a: 1\n"),
        ("copies/my.yaml", "b: 1\n"),
        ("combos/inno_x.yaml", "c: 1\n"),
    ])
    .await;
    let config = "conf/config.yaml";
    let motor: &[&str] = &[
        "conf/config.yaml:2: - db/motor: inno",
        "conf/config.yaml:3: - db/motor@backup: my",
        "conf/config.yaml:4: - tuning: ${db/motor}_fast",
        "conf/config.yaml:5: - copies: ${db/motor@backup}",
        "conf/config.yaml:6: - combos/${db/motor}_x",
        "conf/db/engine -> conf/db/motor",
    ];
    let data: &[&str] = &[
        "conf/config.yaml:2: - data/engine: inno",
        "conf/config.yaml:3: - data/engine@backup: my",
        "conf/config.yaml:4: - tuning: ${data/engine}_fast",
        "conf/config.yaml:5: - copies: ${data/engine@backup}",
        "conf/config.yaml:6: - combos/${data/engine}_x",
        "conf/db -> conf/data",
    ];
    let copy: &[&str] = &[
        "conf/config.yaml:3: - db/engine@copy: my",
        "conf/config.yaml:5: - copies: ${db/engine@copy}",
    ];
    let renames = [
        (config, "db/engi|ne: inno", "motor", motor),
        (config, "combos/${db/engi|ne", "motor", motor),
        (config, "d|b/engine: inno", "data", data),
        (config, "back|up: my", "copy", copy),
    ];
    check(&mut ctx, &renames).await;

    let found = rename(&mut ctx, config, "engine: in|no", "innodb").await;
    let expected = [
        "conf/config.yaml:2: - db/engine: innodb",
        "conf/db/engine/inno.yaml -> conf/db/engine/innodb.yaml",
    ];
    assert_eq!(found.unwrap(), expected);
    let message = "The defaults-list entries at conf/config.yaml:4, conf/config.yaml:5, conf/config.yaml:6 use `inno` in the name of a config. Check the files that they select.";
    assert_eq!(shown(&mut ctx).await, [message]);
}

#[tokio::test]
async fn a_group_changes_with_its_key_if_no_launch_selects_an_option() {
    for option in ["???", "null"] {
        let config = format!("defaults:\n  - db: {option}\n  - _self_\nurl: ${{db.port}}\n");
        let mut ctx = launched(&[("config.yaml", &config), ("db/mysql.yaml", "port: 1\n")]).await;
        let entry = format!("conf/config.yaml:2: - database: {option}");
        let expected: &[&str] = &[
            &entry,
            "conf/config.yaml:4: url: ${database.port}",
            "conf/db -> conf/database",
        ];
        let renames = [
            ("conf/config.yaml", "- d|b", "database", expected),
            ("conf/config.yaml", "{d|b.port", "database", expected),
        ];
        check(&mut ctx, &renames).await;
    }
}

#[tokio::test]
async fn a_group_changes_before_an_interpolation_of_a_defaults_list() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - dataset: imagenet\n  - model: resnet\n  - model/${dataset}_head\n  - db: engine/${dataset}\n  - ${dataset}_${model}\n",
        ),
        ("dataset/imagenet.yaml", "size: 1\n"),
        ("model/resnet.yaml", "depth: 1\n"),
        ("model/imagenet_head.yaml", "width: 1\n"),
        ("db/engine/imagenet.yaml", "port: 1\n"),
        ("imagenet_resnet.yaml", "lr: 1\n"),
    ])
    .await;
    let config = "conf/config.yaml";
    let model: &[&str] = &[
        "conf/config.yaml:3: - net: resnet",
        "conf/config.yaml:4: - net/${dataset}_head",
        "conf/config.yaml:6: - ${dataset}_${net}",
        "conf/model -> conf/net",
    ];
    let engine: &[&str] = &[
        "conf/config.yaml:5: - db: motor/${dataset}",
        "conf/db/engine -> conf/db/motor",
    ];
    let renames = [
        (config, "mod|el: resnet", "net", model),
        (config, "mod|el/", "net", model),
        (config, "engi|ne", "motor", engine),
    ];
    check(&mut ctx, &renames).await;
}

#[tokio::test]
async fn a_group_changes_with_its_key_if_only_a_dynamic_path_selects_from_it() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - dataset: imagenet\n  - model/${dataset}_head\n  - _self_\nw: ${model.width}\n",
        ),
        ("dataset/imagenet.yaml", "size: 1\n"),
        ("model/imagenet_head.yaml", "width: 1\n"),
    ])
    .await;
    let config = "conf/config.yaml";
    let expected: &[&str] = &[
        "conf/config.yaml:3: - net/${dataset}_head",
        "conf/config.yaml:5: w: ${net.width}",
        "conf/model -> conf/net",
    ];
    let renames = [
        (config, "mod|el/", "net", expected),
        (config, "{mod|el.width", "net", expected),
    ];
    check(&mut ctx, &renames).await;
}

#[tokio::test]
async fn an_option_changes_with_the_key_that_a_name_package_gives_only_below_1_2() {
    for (version, is_linked) in [("'1.1'", true), ("'1.2'", false)] {
        let launcher = LAUNCHER.replace("VERSION", version);
        let files = [
            ("launch.py", launcher.as_str()),
            ("hydrust.toml", PROJECT),
            (
                "conf/config.yaml",
                "defaults:\n  - model: vit\n  - db@_group_._name_.x: mysql\n  - _self_\na: ${model.vit.depth}\nb: ${db.mysql.x.port}\n",
            ),
            (
                "conf/model/vit.yaml",
                "# @package _group_._name_\ndepth: 1\n",
            ),
            ("conf/db/mysql.yaml", "port: 1\n"),
        ];
        let mut ctx = workspace(&files, true).await;
        let config = "conf/config.yaml";
        let vit: &[&str] = &[
            "conf/config.yaml:2: - model: vit2",
            "conf/config.yaml:5: a: ${model.vit2.depth}",
            "conf/model/vit.yaml -> conf/model/vit2.yaml",
        ];
        let mysql: &[&str] = &[
            "conf/config.yaml:3: - db@_group_._name_.x: maria",
            "conf/config.yaml:6: b: ${db.maria.x.port}",
            "conf/db/mysql.yaml -> conf/db/maria.yaml",
        ];
        if is_linked {
            let renames = [
                (config, "model: v|it", "vit2", vit),
                (config, "model.v|it", "vit2", vit),
                (config, "x: my|sql", "maria", mysql),
                (config, "db.my|sql", "maria", mysql),
            ];
            check(&mut ctx, &renames).await;
        } else {
            let renames = [
                (config, "model: v|it", "vit2", &[vit[0], vit[2]][..]),
                (config, "x: my|sql", "maria", &[mysql[0], mysql[2]][..]),
            ];
            check(&mut ctx, &renames).await;
        }
    }
}

#[tokio::test]
async fn a_key_changes_in_the_resolvers_that_read_it() {
    let project = format!("{PROJECT}overrides = [\"+o=${{oc.select:db.port,1}}\"]\n");
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", project.as_str()),
        (
            "conf/config.yaml",
            "db:\n  port: 1\n  own: ${oc.select:.port}\na: ${oc.select:db.port,3306}\nb: \"${oc.select:'db.port',${db.port}}\"\nc: ${oc.env:port}\nd: ${oc.dict.keys:db}\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    let config = "conf/config.yaml";
    let port: &[&str] = &[
        "conf/config.yaml:2: p: 1",
        "conf/config.yaml:3: own: ${oc.select:.p}",
        "conf/config.yaml:4: a: ${oc.select:db.p,3306}",
        "conf/config.yaml:5: b: \"${oc.select:'db.p',${db.p}}\"",
        "hydrust.toml:5: overrides = [\"+o=${oc.select:db.p,1}\"]",
    ];
    let db: &[&str] = &[
        "conf/config.yaml:1: conn:",
        "conf/config.yaml:4: a: ${oc.select:conn.port,3306}",
        "conf/config.yaml:5: b: \"${oc.select:'conn.port',${conn.port}}\"",
        "conf/config.yaml:7: d: ${oc.dict.keys:conn}",
        "hydrust.toml:5: overrides = [\"+o=${oc.select:conn.port,1}\"]",
    ];
    let renames = [
        (config, "|port: 1", "p", port),
        (config, "db.po|rt,3306", "p", port),
        (config, "keys:d|b", "conn", db),
    ];
    check(&mut ctx, &renames).await;
}

#[tokio::test]
async fn a_config_with_no_launch_changes_with_the_configs_around_it() {
    let files = [
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\nurl: ${db.port}\n",
        ),
        ("conf/db/mysql.yaml", MYSQL),
        ("other/single.yaml", "# @hydra\nport: 1\nurl: ${port}\n"),
        ("plain.yaml", "port: 1\nurl: ${port}\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "conf/db/mysql.yaml", "|port: 3306", "p").await;
    let expected = [
        "conf/config.yaml:3: url: ${db.p}",
        "conf/db/mysql.yaml:2: p: 3306",
        "conf/db/mysql.yaml:3: url: ${.host}:${db.p}",
    ];
    assert_eq!(found.unwrap(), expected);
    let found = rename(&mut ctx, "other/single.yaml", "|port: 1", "p").await;
    let expected = [
        "other/single.yaml:2: p: 1",
        "other/single.yaml:3: url: ${p}",
    ];
    assert_eq!(found.unwrap(), expected);
    let found = rename(&mut ctx, "plain.yaml", "|port: 1", "p").await;
    assert_eq!(found.unwrap(), ["none"]);
}

#[tokio::test]
async fn a_config_of_an_installed_package_stays() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", PROJECT),
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nhydra:\n  searchpath: [pkg://shared.conf]\n",
        ),
    ];
    let mut ctx = with_files(&files);
    write_venv(
        ctx.workspace.path(),
        ".venv",
        &[
            ("shared/__init__.py", ""),
            ("shared/conf/__init__.py", ""),
            ("shared/conf/db/mysql.yaml", "port: 1\n"),
        ],
    );
    start(&mut ctx, true).await;
    let found = rename(&mut ctx, "conf/config.yaml", "my|sql", "maria").await;
    let error = found.unwrap_err();
    assert!(error.contains("is not a file of the workspace"), "{error}");
}

#[tokio::test]
async fn prepare_gives_the_range_of_the_name() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db: mysql\nurl: \"${db.port}\"\n'a': 1\n",
        ),
        ("db/mysql.yaml", MYSQL),
    ])
    .await;
    let text = ctx.read("conf/config.yaml");
    ctx.open_document("conf/config.yaml", text.clone()).await;
    for (cursor, name) in [
        ("db.po|rt", Some("port")),
        ("'|a'", Some("a")),
        ("'a': |1", None),
    ] {
        let at = ctx.cursor("conf/config.yaml", position(&text, cursor));
        let found = ctx.try_request::<PrepareRenameRequest>(at).await.unwrap();
        let found = found.map(|found| match found {
            PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
                assert_eq!(
                    (range.end.character - range.start.character) as usize,
                    placeholder.len()
                );
                placeholder
            }
            other => panic!("unexpected {other:?}"),
        });
        assert_eq!(found.as_deref(), name, "{cursor}");
    }
}

/// Rename each `(path, cursor, new name)` in one workspace, and check the changes.
async fn check(ctx: &mut TestContext, renames: &[(&str, &str, &str, &[&str])]) {
    for (path, cursor, new_name, expected) in renames {
        let found = rename(ctx, path, cursor, new_name).await;
        assert_eq!(found.unwrap(), *expected, "{path} {cursor}");
    }
}

#[tokio::test]
async fn nested_groups_and_packages_change_where_an_entry_writes_them() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "defaults:\n  - db/engine: inno\n  - db/engine@backup: [inno, my]\n  - optional server: apache\n  - _self_\nx: ${db.engine.size} ${backup.size} ${server.port}\n",
        ),
        ("db/engine/inno.yaml", "size: 1\n"),
        ("db/engine/my.yaml", "size: 2\n"),
        (
            "server/apache.yaml",
            "defaults:\n  - tls: strict\n  - /db/engine@eng: my\nport: 1\nz: ${.eng.size}\n",
        ),
        ("server/tls/strict.yaml", "up: ${..port}\n"),
    ])
    .await;
    let config = "conf/config.yaml";
    check(
        &mut ctx,
        &[
            (
                config,
                "db/engi|ne: inno",
                "motor",
                &[
                    "conf/config.yaml:2: - db/motor: inno",
                    "conf/config.yaml:3: - db/motor@backup: [inno, my]",
                    "conf/config.yaml:6: x: ${db.motor.size} ${backup.size} ${server.port}",
                    "conf/server/apache.yaml:3: - /db/motor@eng: my",
                    "conf/db/engine -> conf/db/motor",
                ],
            ),
            (
                config,
                "back|up:",
                "copy",
                &[
                    "conf/config.yaml:3: - db/engine@copy: [inno, my]",
                    "conf/config.yaml:6: x: ${db.engine.size} ${copy.size} ${server.port}",
                ],
            ),
            (
                "conf/server/apache.yaml",
                "t|ls",
                "ssl",
                &[
                    "conf/server/apache.yaml:2: - ssl: strict",
                    "conf/server/tls -> conf/server/ssl",
                ],
            ),
            (
                "conf/server/apache.yaml",
                "@e|ng",
                "e",
                &[
                    "conf/server/apache.yaml:3: - /db/engine@e: my",
                    "conf/server/apache.yaml:5: z: ${.e.size}",
                ],
            ),
            (
                "conf/server/tls/strict.yaml",
                "..|port",
                "p",
                &[
                    "conf/config.yaml:6: x: ${db.engine.size} ${backup.size} ${server.p}",
                    "conf/server/apache.yaml:4: p: 1",
                    "conf/server/tls/strict.yaml:1: up: ${..p}",
                ],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn quoted_and_merged_keys_change() {
    let mut ctx = launched(&[
        (
            "config.yaml",
            "'db':\n  \"port\": 1\nurl: \"a \\t ${db.port}\"\nm: &m\n  q: 1\nn:\n  <<: *m\n  w: ${n.q}\nlist: [{r: 1}]\nl: ${list.0.r}\n",
        ),
    ])
    .await;
    let config = "conf/config.yaml";
    check(
        &mut ctx,
        &[
            (
                config,
                "\"po|rt\"",
                "p",
                &[
                    "conf/config.yaml:2: \"p\": 1",
                    "conf/config.yaml:3: url: \"a \\t ${db.p}\"",
                ],
            ),
            (
                config,
                "|q: 1",
                "k",
                &["conf/config.yaml:5: k: 1", "conf/config.yaml:8: w: ${n.k}"],
            ),
            (
                config,
                "|r: 1",
                "k",
                &[
                    "conf/config.yaml:9: list: [{k: 1}]",
                    "conf/config.yaml:10: l: ${list.0.k}",
                ],
            ),
        ],
    )
    .await;
    let found = rename(&mut ctx, config, "list.|0", "k").await;
    assert!(found.unwrap_err().contains("is a position in a list"));
}

#[tokio::test]
async fn a_stored_config_keeps_its_names() {
    let app = "from dataclasses import dataclass, field\nimport hydra\nfrom hydra.core.config_store import ConfigStore\n\n@dataclass\nclass Db:\n    port: int = 1\n\n@dataclass\nclass Config:\n    db: Db = field(default_factory=Db)\n\ncs = ConfigStore.instance()\ncs.store(name='schema', node=Config)\n\n@hydra.main(version_base=None, config_path='conf', config_name='config')\ndef main(cfg): ...\n";
    let files = [
        ("app.py", app),
        (
            "conf/config.yaml",
            "defaults:\n  - schema\n  - _self_\ndb:\n  port: 2\nhydra:\n  sweeper:\n    params:\n      srv.own: 1,2\n",
        ),
        ("conf/srv/mine.yaml", "own: 3\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    for cursor in ["d|b:", "po|rt: 2", "sche|ma"] {
        let error = rename(&mut ctx, "conf/config.yaml", cursor, "new").await;
        let error = error.unwrap_err();
        assert!(error.contains("The call at app.py:14 stores"), "{error}");
    }
    let expected: &[&str] = &[
        "conf/config.yaml:9: new: 1,2",
        "conf/srv/mine.yaml:1: new: 3",
    ];
    let found = rename(&mut ctx, "conf/srv/mine.yaml", "ow|n", "new").await;
    assert_eq!(
        found.unwrap(),
        [
            expected[0].replace("new:", "srv.new:"),
            expected[1].to_string()
        ]
    );
}

#[tokio::test]
async fn an_override_with_escapes_stops_the_rename() {
    let project = format!("{PROJECT}overrides = [\"++q=\\\"${{x}}\\\"\"]\n");
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", &project),
        ("conf/config.yaml", "x: 1\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let error = rename(&mut ctx, "conf/config.yaml", "|x: 1", "y").await;
    let message = "Cannot rename `x`. hydrust cannot change `x` at hydrust.toml:5, because of its quotes or escapes";
    assert_eq!(error.unwrap_err(), message);
}

#[tokio::test]
async fn an_unsaved_config_changes_as_the_editor_shows_it() {
    let mut ctx = launched(&[
        ("config.yaml", "defaults:\n  - db: mysql\nurl: ${db.port}\n"),
        ("db/mysql.yaml", "port: 1\n"),
    ])
    .await;
    let unsaved = "# new line\ndefaults:\n  - db: mysql\nurl: ${db.port}\n";
    ctx.open_document("conf/config.yaml", unsaved).await;
    let params = RenameParams {
        text_document_position: ctx.cursor("conf/config.yaml", position(unsaved, "db.p|ort")),
        new_name: "p".to_string(),
        work_done_progress_params: Default::default(),
    };
    let edit = ctx.try_request::<Rename>(params).await.unwrap().unwrap();
    let Some(DocumentChanges::Edits(edits)) = edit.document_changes else {
        panic!("no edits");
    };
    let places = edits.iter().map(|edit| {
        let OneOf::Left(text) = &edit.edits[0] else {
            panic!("an annotation");
        };
        (edit.text_document.version, text.range.start.line)
    });
    assert_eq!(places.collect::<Vec<_>>(), [(Some(0), 3), (None, 0)]);
}
