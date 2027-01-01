//! The quick fixes for the diagnostics of a config.

mod common;

use tower_lsp::lsp_types::request::CodeActionRequest;
use tower_lsp::lsp_types::*;

use crate::common::rename::workspace;
use crate::common::*;

const MAIN: &str = "import hydra\n\n@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n";

async fn actions(
    ctx: &mut TestContext,
    path: &str,
    diagnostics: Vec<Diagnostic>,
    only: Option<Vec<CodeActionKind>>,
) -> Vec<CodeAction> {
    let params = CodeActionParams {
        text_document: TextDocumentIdentifier {
            uri: ctx.doc_uri(path),
        },
        range: diagnostics[0].range,
        context: CodeActionContext {
            diagnostics,
            only,
            trigger_kind: None,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let actions = ctx.request::<CodeActionRequest>(params).await;
    let actions = actions.unwrap_or_default().into_iter();
    actions
        .map(|action| match action {
            CodeActionOrCommand::CodeAction(action) => action,
            CodeActionOrCommand::Command(command) => panic!("{command:?}"),
        })
        .collect()
}

/// Open the config `path` of a workspace with `files` and [`MAIN`], and ask for the fixes of all
/// its diagnostics. Each one is the title, and the line that it writes.
async fn fixes(files: &[(&str, &str)], path: &str) -> Vec<String> {
    let mut all = vec![("main.py", MAIN)];
    all.extend(files);
    let mut ctx = workspace(&all, false).await;
    let text = ctx.read(path);
    let diagnostics = ctx.open_and_check(path, text.clone()).await;
    assert!(!diagnostics.is_empty());
    let uri = ctx.doc_uri(path);
    let found = actions(&mut ctx, path, diagnostics, None).await;
    let shown = found.into_iter().map(|action| {
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        let changes = action.edit.unwrap().changes.unwrap();
        let [edit] = changes[&uri].as_slice() else {
            panic!("one edit");
        };
        let Range { start, end } = edit.range;
        let line = text.lines().nth(start.line as usize).unwrap();
        let (before, after) = (
            &line[..start.character as usize],
            &line[end.character as usize..],
        );
        let changed = format!("{before}{}{after}", edit.new_text);
        let changed = changed.lines().next().unwrap().trim();
        format!("{} -> {}: {changed}", action.title, start.line)
    });
    shown.collect()
}

#[tokio::test]
async fn an_unknown_option_changes_to_the_closest_ones() {
    let options = [
        ("conf/db/mysql.yaml", "a: 1\n"),
        ("conf/db/mssql.yaml", "a: 1\n"),
        ("conf/db/sqlite.yaml", "a: 1\n"),
        ("conf/db/fast/redis.yaml", "a: 1\n"),
    ];
    for (entry, expected) in [
        ("db: mysq", &["Change to `mysql` -> 1: - db: mysql"][..]),
        (
            "db: msql",
            &[
                "Change to `mssql` -> 1: - db: mssql",
                "Change to `mysql` -> 1: - db: mysql",
            ],
        ),
        ("db: 'mysq'", &["Change to `mysql` -> 1: - db: 'mysql'"]),
        (
            "db@store: [sqlite, mysq]",
            &["Change to `mysql` -> 1: - db@store: [sqlite, mysql]"],
        ),
        (
            "db: fast/reds",
            &["Change to `redis` -> 1: - db: fast/redis"],
        ),
        ("db/mysq", &["Change to `mysql` -> 1: - db/mysql"]),
        ("db: postgres", &[]),
    ] {
        let config = format!("defaults:\n  - {entry}\n");
        let mut files = vec![("conf/config.yaml", config.as_str())];
        files.extend(options);
        assert_eq!(fixes(&files, "conf/config.yaml").await, expected, "{entry}");
    }
}

#[tokio::test]
async fn an_unknown_key_of_an_interpolation_changes_to_the_closest_ones() {
    for (value, expected) in [
        ("${db.prt}", &["Change to `port` -> 2: url: ${db.port}"][..]),
        (
            "http://${db.host}:${bd.port}",
            &["Change to `db` -> 2: url: http://${db.host}:${db.port}"],
        ),
        ("${.bd.port}", &["Change to `db` -> 2: url: ${.db.port}"]),
        ("${db[prt]}", &["Change to `port` -> 2: url: ${db[port]}"]),
        ("${db.password}", &[]),
    ] {
        let config = format!("defaults:\n  - db: mysql\nurl: {value}\n");
        let files = [
            ("conf/config.yaml", config.as_str()),
            ("conf/db/mysql.yaml", "host: h\nport: 1\n"),
        ];
        assert_eq!(fixes(&files, "conf/config.yaml").await, expected, "{value}");
    }
}

#[tokio::test]
async fn a_config_with_no_launch_gets_a_run_directive() {
    let list = "defaults:\n  - _self_\na: 1\n";
    let with_package = format!("# A config\n# @package _global_\n{list}");
    let with_blank_line = format!("\n# @package db\n  # @package _global_\n{list}");
    let primary = ("conf/config.yaml", "defaults:\n  - db: mysql\n");
    let mysql = ("conf/db/mysql.yaml", "b: 1\n");
    for (path, text, expected) in [
        (
            "conf/db/sqlite.yaml",
            list,
            "0: # hydrust: run[--main main:main db=sqlite]",
        ),
        (
            "conf/experiment/big.yaml",
            with_package.as_str(),
            "2: # hydrust: run[--main main:main +experiment=big]",
        ),
        (
            "conf/experiment/big.yaml",
            with_blank_line.as_str(),
            "3: # hydrust: run[--main main:main +experiment=big]",
        ),
        (
            "conf/other.yaml",
            list,
            "0: # hydrust: run[--main main:main -cn other]",
        ),
        (
            "extra/one.yaml",
            list,
            "0: # hydrust: run[--main main:main -cp . -cn one]",
        ),
    ] {
        let found = fixes(&[primary, mysql, (path, text)], path).await;
        let directive = expected.split_once(' ').unwrap().1;
        assert_eq!(found, [format!("Add `{directive}` -> {expected}")]);
    }
}

#[tokio::test]
async fn a_run_directive_selects_from_a_relative_search_path_of_the_workspace() {
    let config = "defaults:\n  - db: mysql\nhydra:\n  searchpath: [file://extra]\n";
    let files = [
        ("conf/config.yaml", config),
        ("conf/db/mysql.yaml", "b: 1\n"),
        ("extra/db/sqlite.yaml", "defaults:\n  - _self_\na: 1\n"),
    ];
    let directive = "# hydrust: run[--main main:main db=sqlite]";
    assert_eq!(
        fixes(&files, "extra/db/sqlite.yaml").await,
        [format!("Add `{directive}` -> 0: {directive}")]
    );
}

#[tokio::test]
async fn two_main_functions_give_no_run_directive() {
    let list = "defaults:\n  - _self_\na: 1\n";
    let files = [("other.py", MAIN), ("conf/other.yaml", list)];
    assert!(fixes(&files, "conf/other.yaml").await.is_empty());
}

#[tokio::test]
async fn a_request_for_another_kind_gives_no_fix() {
    let config = "defaults:\n  - db: mysq\n";
    let files = [
        ("main.py", MAIN),
        ("conf/config.yaml", config),
        ("conf/db/mysql.yaml", "a: 1\n"),
    ];
    let mut ctx = workspace(&files, false).await;
    let path = "conf/config.yaml";
    let diagnostics = ctx.open_and_check(path, config).await;

    let only = Some(vec![CodeActionKind::REFACTOR]);
    let found = actions(&mut ctx, path, diagnostics.clone(), only).await;
    assert_eq!(found, []);

    let only = Some(vec![CodeActionKind::QUICKFIX]);
    let found = actions(&mut ctx, path, diagnostics, only).await;
    assert_eq!(found.len(), 1);
}
