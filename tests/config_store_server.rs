//! End-to-end tests for stored configs through the server: go to definition on an entry
//! of a defaults list, and a change to the Python file.

mod common;

use std::fs;

use tower_lsp::lsp_types::notification::DidChangeWatchedFiles;
use tower_lsp::lsp_types::*;

use crate::common::files::{installed, write_venv};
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

fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    ctx.write("app.py", APP);
    ctx.write("conf/config.yaml", PRIMARY);
    ctx
}

/// The definitions at a position of the primary config, as `(file, line, character)`.
async fn definitions(ctx: &mut TestContext, line: u32, character: u32) -> Vec<(String, u32, u32)> {
    let position = Position::new(line, character);
    let locations = ctx.definitions("conf/config.yaml", position).await;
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
    ctx.open_document("conf/config.yaml", PRIMARY).await;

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
    ctx.write("app.py", &format!("{APP}\nif FAST:\n    import other\n"));
    ctx.notify_watched("app.py", FileChangeType::CHANGED).await;
    ctx.write("other.py",
        "from hydra.core.config_store import ConfigStore\n\nConfigStore.instance().store(name=\"base_schema\", node={})\n",
    );
    ctx.notify_watched("other.py", FileChangeType::CREATED)
        .await;
    assert_eq!(
        definitions(&mut ctx, 1, 6).await,
        [("app.py".to_string(), 7, 6), ("other.py".to_string(), 2, 0)]
    );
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
    ctx.write("conf/config.yaml", &config);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", config).await;
    assert_eq!(
        next_messages(&mut ctx).await,
        [
            "Hydra rejects this runtime context: `epoch` is not in the structured config `TrainConfig`"
        ]
    );

    ctx.write("app.py", &APP.replace("epochs", "epoch"));
    ctx.notify_watched("app.py", FileChangeType::CHANGED).await;
    assert_eq!(next_messages(&mut ctx).await, [""; 0]);
}

/// Diagnostics come before the search of the installed packages ends, and again after it.
async fn messages_until(ctx: &mut TestContext, is_last: impl Fn(&[String]) -> bool) {
    let wait = async { while !is_last(&next_messages(ctx).await) {} };
    tokio::time::timeout(std::time::Duration::from_secs(20), wait)
        .await
        .expect("the server must publish the last diagnostics");
}

/// A project whose code imports the installed module `lib`, and the settings to find it.
fn context_with_library() -> (TestContext, String, serde_json::Value) {
    let ctx = context();
    write_venv(ctx.workspace.path(), ".venv", &[("lib.py", "")]);
    ctx.write(
        "app.py",
        &APP.replace("import hydra\n", "import hydra\nimport lib\n"),
    );
    ctx.write("conf/config.yaml", EXTRA);
    let interpreter = ctx.workspace.path().join(".venv");
    let settings = serde_json::json!({ "pythonInterpreter": interpreter.to_str().unwrap() });
    (ctx, installed(".venv", "lib.py"), settings)
}

const EXTRA: &str = "defaults:\n  - extra\n  - _self_\n";

const STORES_EXTRA: &str = "from hydra.core.config_store import ConfigStore\n\nConfigStore.instance().store(name=\"extra\", node={})\n";

fn is_extra_missing(messages: &[String]) -> bool {
    let first = messages.first();
    first.is_some_and(|first| first.starts_with("Could not find the config `extra`"))
}

#[tokio::test]
async fn a_pull_client_pulls_again_after_the_search_of_the_installed_packages() {
    let (mut ctx, _, settings) = context_with_library();
    let features = hydrust::NegotiatedFeatures {
        pull_diagnostics: true,
        diagnostic_refresh: true,
        ..hydrust::NegotiatedFeatures::default()
    };
    ctx.initialize_with(features, Some(settings)).await;
    ctx.open_document("conf/config.yaml", EXTRA).await;
    let (id, _) = ctx.recv_request("workspace/diagnostic/refresh").await;
    ctx.reply_ok(id).await;
    let messages = ctx.pull("conf/config.yaml").await;
    assert!(
        messages
            .iter()
            .any(|message| message.contains("Could not find the config `extra`")),
        "{messages:?}"
    );
}

#[tokio::test]
async fn a_change_to_an_installed_package_refreshes_the_open_config() {
    let (mut ctx, library, settings) = context_with_library();
    ctx.initialize_with_settings(settings).await;
    ctx.open_document("conf/config.yaml", EXTRA).await;
    messages_until(&mut ctx, is_extra_missing).await;

    ctx.write(&library, STORES_EXTRA);
    // The server knows an installed file by its canonical path.
    let library = fs::canonicalize(ctx.workspace.path().join(&library)).unwrap();
    ctx.notify::<DidChangeWatchedFiles>(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: Url::from_file_path(library).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    })
    .await;
    messages_until(&mut ctx, <[String]>::is_empty).await;
}

#[tokio::test]
async fn a_setting_turns_the_support_off() {
    let mut ctx = context();
    ctx.initialize_with_settings(serde_json::json!({ "enableConfigStore": false }))
        .await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    let found = next_messages(&mut ctx).await;
    assert_eq!(found.len(), 2, "{found:?}");
    for message in &found {
        assert!(
            message.contains("`ConfigStore` support is off"),
            "{message}"
        );
    }
}
