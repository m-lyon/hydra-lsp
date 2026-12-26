//! End-to-end tests for go to definition on the entries of a defaults list.

mod common;

use std::fs;

use tower_lsp::lsp_types::request::GotoDefinition;
use tower_lsp::lsp_types::*;

use crate::common::*;

const LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=None, config_path=None)\ndef main(cfg): ...\n";

/// A workspace with `files`, each with no content.
async fn context(files: &[&str]) -> TestContext {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    write(&ctx, "launch.py", LAUNCHER);
    for file in files {
        write(&ctx, file, "");
    }
    ctx.initialize().await;
    ctx
}

fn write(ctx: &TestContext, path: &str, contents: &str) {
    let path = ctx.workspace.path().join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

async fn open(ctx: &mut TestContext, path: &str, contents: &str) {
    write(ctx, path, contents);
    ctx.open_document(path, contents.to_string()).await;
}

/// The files that open from the first `text` in the config `path`, from the workspace.
async fn files(ctx: &mut TestContext, path: &str, text: &str) -> Vec<String> {
    let contents = fs::read_to_string(ctx.workspace.path().join(path)).unwrap();
    let (line, column) = contents
        .lines()
        .enumerate()
        .find_map(|(line, content)| Some((line, content.find(text)?)))
        .unwrap();
    let response = ctx
        .request::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri(path),
                },
                position: Position::new(line as u32, column as u32 + 1),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await;
    let locations = match response {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
        Some(GotoDefinitionResponse::Array(locations)) => locations,
        Some(other) => panic!("unexpected {other:?}"),
    };
    let root = ctx.doc_uri("");
    locations
        .into_iter()
        .map(|location| {
            assert_eq!(location.range, Range::default());
            let file = location.uri.as_str().strip_prefix(root.as_str());
            file.unwrap().trim_start_matches('/').to_string()
        })
        .collect()
}

#[tokio::test]
async fn an_entry_opens_its_file_in_a_runtime_context() {
    let mut ctx = context(&[
        "conf/base.yaml",
        "conf/db/mysql.yaml",
        "conf/db/postgres.yaml",
        "conf/hydra/launcher/custom.yaml",
        "extra/model/large.yaml",
        "extra/model/small.yaml",
    ])
    .await;
    let config = "conf/config.yaml";
    let run =
        "# hydrust: run[--main launch:main -cp . -cn config -cd ../extra db=postgres size=small]";
    let defaults = "defaults:\n  - base\n  - db: mysql\n  - model: [small, large]\n  - model@size: absent\n  - override hydra/launcher: custom\n  - _self_\n";
    open(&mut ctx, config, &format!("{run}\n{defaults}")).await;

    assert_eq!(files(&mut ctx, config, "base").await, ["conf/base.yaml"]);
    // The entry names `mysql`, also in a launch that selects `postgres`.
    assert_eq!(
        files(&mut ctx, config, "mysql").await,
        ["conf/db/mysql.yaml"]
    );
    assert_eq!(
        files(&mut ctx, config, "large").await,
        ["extra/model/large.yaml"]
    );
    assert_eq!(
        files(&mut ctx, config, "custom").await,
        ["conf/hydra/launcher/custom.yaml"]
    );
    for text in ["absent", "_self_", "defaults"] {
        assert_eq!(files(&mut ctx, config, text).await, [""; 0], "{text}");
    }
}

#[tokio::test]
async fn a_missing_option_opens_the_one_that_the_launch_selects() {
    let mut ctx = context(&["conf/db/mysql.yaml", "conf/db/postgres.yaml"]).await;
    let config = "conf/config.yaml";
    let run = |db: &str| format!("# hydrust: run[--main launch:main -cp . -cn config db={db}]\n");
    let contents = format!(
        "{}{}defaults:\n  - db: ???\n",
        run("mysql"),
        run("postgres")
    );
    open(&mut ctx, config, &contents).await;

    assert_eq!(
        files(&mut ctx, config, "???").await,
        ["conf/db/mysql.yaml", "conf/db/postgres.yaml"]
    );
}

#[tokio::test]
async fn an_entry_opens_its_file_with_no_runtime_context() {
    let mut ctx = context(&[
        "conf/db/mysql.yaml",
        "conf/db/engine/innodb.yaml",
        "conf/server/apache.yaml",
    ])
    .await;
    let nested = "conf/db/nested.yaml";
    let contents = "defaults:\n  - mysql\n  - engine: innodb\n  - ../server/apache\n  - override /server: apache2\n  - db: ???\n";
    open(&mut ctx, nested, contents).await;
    let experiment = "conf/experiment/fast.yaml";
    let contents = "# @package _global_\ndefaults:\n  - override /db: mysql\n  - db: postgres\n";
    open(&mut ctx, experiment, contents).await;

    assert_eq!(
        files(&mut ctx, nested, "mysql").await,
        ["conf/db/mysql.yaml"]
    );
    assert_eq!(
        files(&mut ctx, nested, "innodb").await,
        ["conf/db/engine/innodb.yaml"]
    );
    assert_eq!(
        files(&mut ctx, nested, "../server").await,
        ["conf/server/apache.yaml"]
    );
    for text in ["apache2", "???"] {
        assert_eq!(files(&mut ctx, nested, text).await, [""; 0], "{text}");
    }
    assert_eq!(
        files(&mut ctx, experiment, "mysql").await,
        ["conf/db/mysql.yaml"]
    );
    assert_eq!(files(&mut ctx, experiment, "postgres").await, [""; 0]);
}

/// `/db: mysql` starts at the root of the search path, which only a launch gives.
#[tokio::test]
async fn an_absolute_entry_with_no_runtime_context_opens_each_possible_file() {
    let mut ctx = context(&["conf/db/mysql.yaml", "conf/experiment/db/mysql.yaml"]).await;
    let experiment = "conf/experiment/fast.yaml";
    open(&mut ctx, experiment, "defaults:\n  - /db: mysql\n").await;

    assert_eq!(
        files(&mut ctx, experiment, "mysql").await,
        ["conf/experiment/db/mysql.yaml", "conf/db/mysql.yaml"]
    );
}
