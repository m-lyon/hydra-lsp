//! End-to-end tests for stored configs through the server: go to definition on an entry
//! of a defaults list, and a change to the Python file.

mod common;

use std::fs;

use tower_lsp::lsp_types::notification::DidChangeWatchedFiles;
use tower_lsp::lsp_types::request::GotoDefinition;
use tower_lsp::lsp_types::*;

use crate::common::*;

const APP: &str = r#"from dataclasses import dataclass

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class TrainConfig:
    epochs: int = 10


cs = ConfigStore.instance()
cs.store(name="base_schema", node=TrainConfig)
cs.store(group="db", name="mysql", node={"port": 3306})


@hydra.main(config_path="conf", config_name="config", version_base=None)
def main(cfg): ...
"#;

const PRIMARY: &str = "defaults:\n  - base_schema\n  - db: mysql\n  - _self_\nepoch: 20\n";

fn write(ctx: &TestContext, path: &str, contents: &str) {
    let path = ctx.workspace.path().join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let previous = fs::metadata(&path).and_then(|data| data.modified()).ok();
    fs::write(&path, contents).unwrap();
    // The server sees a change through the modification time.
    if let Some(previous) = previous {
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(previous + std::time::Duration::from_secs(1)))
            .unwrap();
    }
}

fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    write(&ctx, "app.py", APP);
    write(&ctx, "conf/config.yaml", PRIMARY);
    ctx
}

/// The definitions at a position of the primary config, as `(file, line, character)`.
async fn definitions(ctx: &mut TestContext, line: u32, character: u32) -> Vec<(String, u32, u32)> {
    let uri = ctx.doc_uri("conf/config.yaml");
    let response = ctx
        .request::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(line, character),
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
    locations
        .into_iter()
        .map(|location| {
            let name = location.uri.path_segments().unwrap().next_back().unwrap();
            let start = location.range.start;
            (name.to_string(), start.line, start.character)
        })
        .collect()
}

#[tokio::test]
async fn an_entry_opens_the_dataclass_or_the_store_call() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;

    // `- base_schema`, a dataclass.
    assert_eq!(
        definitions(&mut ctx, 1, 6).await,
        [("app.py".to_string(), 7, 6)]
    );
    // `- db: mysql`, a dict.
    assert_eq!(
        definitions(&mut ctx, 2, 9).await,
        [("app.py".to_string(), 13, 0)]
    );
    assert_eq!(definitions(&mut ctx, 3, 6).await, []);

    // Two files can store the config, so both are given.
    write(
        &ctx,
        "app.py",
        &format!("{APP}\nif FAST:\n    import other\n"),
    );
    changed(&mut ctx, "app.py", FileChangeType::CHANGED).await;
    write(
        &ctx,
        "other.py",
        "from hydra.core.config_store import ConfigStore\n\nConfigStore.instance().store(name=\"base_schema\", node={})\n",
    );
    changed(&mut ctx, "other.py", FileChangeType::CREATED).await;
    assert_eq!(
        definitions(&mut ctx, 1, 6).await,
        [("app.py".to_string(), 7, 6), ("other.py".to_string(), 2, 0)]
    );
}

async fn changed(ctx: &mut TestContext, path: &str, typ: FileChangeType) {
    let uri = ctx.doc_uri(path);
    ctx.notify::<DidChangeWatchedFiles>(DidChangeWatchedFilesParams {
        changes: vec![FileEvent { uri, typ }],
    })
    .await;
}

async fn next_messages(ctx: &mut TestContext) -> Vec<String> {
    let published: PublishDiagnosticsParams = ctx.recv().await;
    let messages = published.diagnostics.into_iter();
    messages.map(|diagnostic| diagnostic.message).collect()
}

#[tokio::test]
async fn a_change_to_the_dataclass_refreshes_the_open_config() {
    let mut ctx = context();
    // Hydra rejects the key `db` too, because the dataclass has no such field.
    let config = PRIMARY.replace("  - db: mysql\n", "");
    write(&ctx, "conf/config.yaml", &config);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", config).await;
    assert_eq!(
        next_messages(&mut ctx).await,
        [
            "Hydra rejects this runtime context: `epoch` is not in the structured config `TrainConfig`"
        ]
    );

    write(&ctx, "app.py", &APP.replace("epochs", "epoch"));
    changed(&mut ctx, "app.py", FileChangeType::CHANGED).await;
    assert_eq!(next_messages(&mut ctx).await, [""; 0]);
}

#[tokio::test]
async fn a_change_to_an_installed_package_refreshes_the_open_config() {
    let mut ctx = context();
    let site_packages = match cfg!(windows) {
        true => ".venv/Lib/site-packages",
        false => ".venv/lib/python3.12/site-packages",
    };
    let home = ctx.workspace.path().join("base/bin");
    fs::create_dir_all(&home).unwrap();
    let settings = format!("home = {}\nversion = 3.12.0\n", home.display());
    write(&ctx, ".venv/pyvenv.cfg", &settings);
    let library = format!("{site_packages}/lib.py");
    write(&ctx, &library, "");
    write(
        &ctx,
        "app.py",
        &APP.replace("import hydra\n", "import hydra\nimport lib\n"),
    );
    let config = "defaults:\n  - extra\n  - _self_\n";
    write(&ctx, "conf/config.yaml", config);
    let interpreter = ctx.workspace.path().join(".venv");
    ctx.initialize_with_settings(serde_json::json!({
        "pythonInterpreter": interpreter.to_str().unwrap()
    }))
    .await;
    ctx.open_document("conf/config.yaml", config.to_string())
        .await;
    let found = next_messages(&mut ctx).await;
    assert!(
        found[0].starts_with("Could not find the config `extra`"),
        "{found:?}"
    );

    write(
        &ctx,
        &library,
        "from hydra.core.config_store import ConfigStore\n\nConfigStore.instance().store(name=\"extra\", node={})\n",
    );
    // The server knows an installed file by its canonical path.
    let library = fs::canonicalize(ctx.workspace.path().join(&library)).unwrap();
    ctx.notify::<DidChangeWatchedFiles>(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: Url::from_file_path(library).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    })
    .await;
    assert_eq!(next_messages(&mut ctx).await, [""; 0]);
}

#[tokio::test]
async fn a_setting_turns_the_support_off() {
    let mut ctx = context();
    ctx.initialize_with_settings(serde_json::json!({ "enableConfigStore": false }))
        .await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    let found = next_messages(&mut ctx).await;
    assert_eq!(found.len(), 2, "{found:?}");
    for message in &found {
        assert!(
            message.contains("`ConfigStore` support is off"),
            "{message}"
        );
    }
}
