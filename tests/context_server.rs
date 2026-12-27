//! End-to-end tests for the contexts a config runs in, through the server: the project
//! file, the `run` directive, open documents, and the `unresolved-default` rule.

mod common;

use std::fs;
use std::time::Duration;

use tower_lsp::lsp_types::*;

use crate::common::files::{LAUNCHER, PROJECT};
use crate::common::*;

/// A primary config that selects one option that exists and one that does not.
const PRIMARY: &str = "defaults:\n  - db@main: mysql\n  - db: oracle\n";

/// A context whose workspace has the config root `conf`, with no project file.
fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    ctx.write("launch.py", LAUNCHER);
    ctx.write("conf/config.yaml", PRIMARY);
    ctx.write("conf/db/mysql.yaml", "port: 3306\n");
    ctx
}

const NO_CONTEXT: &str =
    "0: no-runtime-context: No runtime context: the defaults list is not checked";

const ORACLE: &str = "2: unresolved-default: Could not find the config `db/oracle`: the config group `db` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error";

#[tokio::test]
async fn test_no_declaration_reports_no_unresolved_default_and_a_hint() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;

    assert_eq!(ctx.pull("conf/config.yaml").await, [NO_CONTEXT]);
}

#[tokio::test]
async fn test_project_file_context_reports_unresolved_default() {
    for (name, contents) in [
        ("hydrust.toml", PROJECT.to_string()),
        (
            "pyproject.toml",
            PROJECT.replace("[[context]]", "[[tool.hydrust.context]]"),
        ),
    ] {
        let mut ctx = context();
        ctx.write(name, &contents);
        ctx.initialize_with_pull_support().await;
        ctx.open_document("conf/config.yaml", PRIMARY).await;

        assert_eq!(ctx.pull("conf/config.yaml").await, [ORACLE], "{name}");
    }
}

#[tokio::test]
async fn test_unresolved_default_is_an_error_that_can_be_suppressed() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize().await;

    ctx.open_document("conf/config.yaml", PRIMARY).await;
    let published = ctx.next_publish().await;
    assert_eq!(described(&published.diagnostics), [ORACLE]);
    assert_eq!(
        published.diagnostics[0].severity,
        Some(DiagnosticSeverity::ERROR)
    );
    assert_eq!(
        published.diagnostics[0].range,
        Range::new(Position::new(2, 8), Position::new(2, 14))
    );

    let suppressed = format!("# hydrust: ignore[unresolved-default]\n{PRIMARY}");
    ctx.open_document("conf/config.yaml", suppressed).await;
    assert_eq!(ctx.next_publish().await.diagnostics, []);

    let inline =
        "defaults:\n  - db: mysql\n  - db: oracle  # hydrust: ignore[unresolved-default]\n";
    ctx.open_document("conf/config.yaml", inline).await;
    assert_eq!(ctx.next_publish().await.diagnostics, []);
}

#[tokio::test]
async fn test_unresolved_default_can_be_turned_off_in_settings() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize_with_settings(serde_json::json!({
        "rules": { "unresolved-default": "off" }
    }))
    .await;

    ctx.open_document("conf/config.yaml", PRIMARY).await;

    assert_eq!(ctx.next_publish().await.diagnostics, []);
}

#[tokio::test]
async fn test_run_directive_gives_a_context_and_reports_its_errors() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;

    let primary = format!("# hydrust: run[--main launch:main -cp . -cn config]\n{PRIMARY}");
    ctx.open_document("conf/config.yaml", primary).await;
    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [ORACLE.replacen("2:", "3:", 1)]
    );

    let unreached = "# hydrust: run[--main launch:main -cp .. -cn config]\nport: 5432\n";
    ctx.open_document("conf/db/postgres.yaml", unreached).await;
    assert_eq!(
        ctx.pull("conf/db/postgres.yaml").await,
        [
            "0: invalid-hydra-parameter: Invalid 'run' directive: the runtime context does not reach this file"
        ]
    );
}

#[tokio::test]
async fn test_an_open_buffer_wins_over_the_disk() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.pull("conf/config.yaml").await, [ORACLE]);

    // A buffer with no file on disk yet supplies the option.
    ctx.open_document("conf/db/oracle.yaml", "port: 1521\n")
        .await;
    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());

    // A closed document keeps its input with no text; it is not read.
    ctx.close_document("conf/db/oracle.yaml").await;
    assert_eq!(ctx.pull("conf/config.yaml").await, [ORACLE]);
}

/// The next diagnostics published for `path`, skipping those of other documents.
async fn next_publish_for(ctx: &mut TestContext, path: &str) -> Vec<String> {
    let uri = ctx.doc_uri(path);
    loop {
        let published = ctx.next_publish().await;
        if published.uri == uri {
            return described(&published.diagnostics);
        }
    }
}

/// A push client is not told to re-pull, so opening or closing a config that another
/// open document reads must republish that document.
#[tokio::test]
async fn test_opening_and_closing_a_buffer_republishes_the_others() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(
        next_publish_for(&mut ctx, "conf/config.yaml").await,
        [ORACLE]
    );

    // A buffer with no file on disk yet supplies the option.
    ctx.open_document("conf/db/oracle.yaml", "port: 1521\n")
        .await;
    assert_eq!(
        next_publish_for(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );

    ctx.close_document("conf/db/oracle.yaml").await;
    assert_eq!(
        next_publish_for(&mut ctx, "conf/config.yaml").await,
        [ORACLE]
    );
}

#[tokio::test]
async fn test_an_open_primary_config_supplies_its_search_path() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.write("shared/db/oracle.yaml", "port: 1521\n");
    ctx.initialize_with_pull_support().await;

    // On disk the primary config has no `hydra.searchpath`; the buffer adds one.
    let with_searchpath = format!("{PRIMARY}hydra:\n  searchpath:\n    - file://shared\n");
    ctx.open_document("conf/config.yaml", with_searchpath).await;

    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());
}

#[tokio::test]
async fn test_the_project_file_is_reloaded_when_it_changes() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );

    ctx.write("hydrust.toml", PROJECT);
    ctx.notify_watched("hydrust.toml", FileChangeType::CREATED)
        .await;
    let created = ctx.next_publish().await;
    assert_eq!(created.uri, ctx.doc_uri("conf/config.yaml"));
    assert_eq!(described(&created.diagnostics), [ORACLE]);

    ctx.write("hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"elsewhere\"\nconfig-name = \"config\"\n",
    );
    ctx.notify_watched("hydrust.toml", FileChangeType::CHANGED)
        .await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );

    // A file that cannot be read gives no context, and the server keeps running.
    ctx.write("hydrust.toml", "[[context]\n");
    ctx.notify_watched("hydrust.toml", FileChangeType::CHANGED)
        .await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );

    ctx.write("hydrust.toml", PROJECT);
    ctx.notify_watched("hydrust.toml", FileChangeType::CHANGED)
        .await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);

    fs::remove_file(ctx.workspace.path().join("hydrust.toml")).unwrap();
    ctx.notify_watched("hydrust.toml", FileChangeType::DELETED)
        .await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );
}

#[tokio::test]
async fn test_the_project_file_is_watched() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize_with_watched_files_support().await;

    let (id, params) = ctx.recv_request("client/registerCapability").await;
    ctx.reply_ok(id).await;

    let params: RegistrationParams = serde_json::from_value(params).unwrap();
    let globs: Vec<String> = params
        .registrations
        .iter()
        .filter_map(|registration| {
            serde_json::from_value::<DidChangeWatchedFilesRegistrationOptions>(
                registration.register_options.clone()?,
            )
            .ok()
        })
        .flat_map(|options| options.watchers)
        .filter_map(|watcher| match watcher.glob_pattern {
            GlobPattern::String(glob) => Some(glob),
            GlobPattern::Relative(_) => None,
        })
        .collect();

    assert!(
        globs.contains(&"**/{hydrust.toml,pyproject.toml}".to_string()),
        "got {globs:?}"
    );
}

/// The project file search goes up from the workspace root, so the server watches the
/// project file names in each ancestor directory.
#[tokio::test]
async fn test_the_project_file_is_watched_above_the_workspace() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize_with_relative_watchers().await;

    let (id, params) = ctx.recv_request("client/registerCapability").await;
    ctx.reply_ok(id).await;

    let params: RegistrationParams = serde_json::from_value(params).unwrap();
    let bases: Vec<Url> = params
        .registrations
        .iter()
        .filter_map(|registration| {
            serde_json::from_value::<DidChangeWatchedFilesRegistrationOptions>(
                registration.register_options.clone()?,
            )
            .ok()
        })
        .flat_map(|options| options.watchers)
        .filter_map(|watcher| match watcher.glob_pattern {
            GlobPattern::Relative(RelativePattern {
                base_uri: OneOf::Right(base),
                pattern,
            }) if pattern == "{hydrust.toml,pyproject.toml}" => Some(base),
            _ => None,
        })
        .collect();

    for ancestor in ctx.workspace.path().ancestors().skip(1) {
        let base = Url::from_directory_path(ancestor).unwrap();
        assert!(
            bases.contains(&base),
            "{base} is not watched, got {bases:?}"
        );
    }
    let workspace = Url::from_directory_path(ctx.workspace.path()).unwrap();
    assert!(!bases.contains(&workspace), "got {bases:?}");
}

/// Edits arrive while the diagnostics job of the last edit reads open documents. The
/// server must keep answering.
#[tokio::test]
async fn test_edits_during_diagnostics_do_not_block_the_server() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    // Many entries, so the job looks up many configs.
    let mut primary = String::from("defaults:\n");
    for index in 0..200 {
        ctx.write(
            &format!("conf/db/option{index}.yaml"),
            "defaults:\n  - /db: mysql\n",
        );
        primary.push_str(&format!("  - db@copy{index}: option{index}\n"));
    }
    primary.push_str("  - db: oracle\n");
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", primary.clone()).await;

    let answered = tokio::time::timeout(Duration::from_secs(60), async {
        for version in 1..=40 {
            // Start a job, then edit before it can finish.
            let request = tower_lsp::jsonrpc::Request::build("textDocument/diagnostic")
                .id(10_000 + version)
                .params(serde_json::json!({
                    "textDocument": { "uri": ctx.doc_uri("conf/config.yaml") }
                }))
                .finish();
            ctx.send(&request).await;
            ctx.change_document(
                "conf/config.yaml",
                version as i32,
                format!("{primary}# edit {version}\n"),
            )
            .await;
        }
        // The last message read must be the answer to this request: the pulls above
        // are answered first, some as cancelled.
        let marker = tower_lsp::jsonrpc::Request::build("textDocument/diagnostic")
            .id(99_999)
            .params(serde_json::json!({
                "textDocument": { "uri": ctx.doc_uri("conf/config.yaml") }
            }))
            .finish();
        ctx.send(&marker).await;
        ctx.recv_until(|message| message["id"] == 99_999).await
    })
    .await
    .expect("the server must answer after edits that overlap diagnostics jobs");

    let last = answered.last().unwrap();
    let items = &last["result"]["items"];
    assert_eq!(items.as_array().map(Vec::len), Some(1), "got: {last}");
}

/// A config that is not open is read from disk, so a change to it on disk must reach
/// the diagnostics of the open config that selects it.
#[tokio::test]
async fn test_a_config_created_on_disk_resolves_a_default() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);

    ctx.write("conf/db/oracle.yaml", "port: 1521\n");
    ctx.notify_watched("conf/db/oracle.yaml", FileChangeType::CREATED)
        .await;
    let created = ctx.next_publish().await;
    assert_eq!(created.uri, ctx.doc_uri("conf/config.yaml"));
    assert_eq!(created.diagnostics, []);

    fs::remove_file(ctx.workspace.path().join("conf/db/oracle.yaml")).unwrap();
    ctx.notify_watched("conf/db/oracle.yaml", FileChangeType::DELETED)
        .await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);
}

/// A new group directory: the message changes once a file in the group exists.
#[tokio::test]
async fn test_a_group_created_on_disk_is_seen() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize().await;
    let primary = "defaults:\n  - model: resnet\n";
    ctx.open_document("conf/config.yaml", primary).await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [
            "1: unresolved-default: Could not find the config `model/resnet`: it is not in the config search path. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        ]
    );

    ctx.write("conf/model/vit.yaml", "depth: 12\n");
    ctx.notify_watched("conf/model/vit.yaml", FileChangeType::CREATED)
        .await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [
            "1: unresolved-default: Could not find the config `model/resnet`: the config group `model` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        ]
    );
}

/// A change on disk to a config that is not open is read: here the primary config
/// of a `run` directive gains the defaults-list entry that reaches the open file.
#[tokio::test]
async fn test_a_config_changed_on_disk_is_read_again() {
    let mut ctx = context();
    ctx.write("conf/db/postgres.yaml", "");
    ctx.initialize().await;
    let fragment = "# hydrust: run[--main launch:main -cp .. -cn config]\nport: 5432\n";
    ctx.open_document("conf/db/postgres.yaml", fragment).await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [
            "0: invalid-hydra-parameter: Invalid 'run' directive: the runtime context does not reach this file"
        ]
    );

    ctx.write("conf/config.yaml", "defaults:\n  - db: postgres\n");
    ctx.notify_watched("conf/config.yaml", FileChangeType::CHANGED)
        .await;
    assert_eq!(ctx.next_publish().await.diagnostics, []);
}

/// The file of an open document changes on disk: the buffer still gives the text.
#[tokio::test]
async fn test_an_open_buffer_wins_over_its_changed_file() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);

    // On disk the entry is gone; the buffer still has it.
    ctx.write("conf/config.yaml", "defaults:\n  - db: mysql\n");
    ctx.notify_watched("conf/config.yaml", FileChangeType::CHANGED)
        .await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);
}

/// A client with refresh support is asked for the tokens and the diagnostics again.
#[tokio::test]
async fn test_a_config_change_asks_a_pull_client_to_refresh() {
    let mut ctx = context();
    ctx.write("hydrust.toml", PROJECT);
    ctx.initialize_with_capabilities(hydrust::NegotiatedFeatures {
        pull_diagnostics: true,
        diagnostic_refresh: true,
        semantic_tokens_refresh: true,
        ..hydrust::NegotiatedFeatures::default()
    })
    .await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.pull("conf/config.yaml").await, [ORACLE]);

    ctx.write("conf/db/oracle.yaml", "port: 1521\n");
    ctx.notify_watched("conf/db/oracle.yaml", FileChangeType::CREATED)
        .await;

    for refresh in [
        "workspace/semanticTokens/refresh",
        "workspace/diagnostic/refresh",
    ] {
        let (id, _) = tokio::time::timeout(Duration::from_secs(10), ctx.recv_request(refresh))
            .await
            .unwrap_or_else(|_| panic!("the server must send {refresh}"));
        ctx.reply_ok(id).await;
    }
    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());
}

/// A `hydrust.toml` in the `pyproject.toml` form gives no context, and it still wins
/// over a `pyproject.toml`, so the mistake is not hidden.
#[tokio::test]
async fn test_a_tool_table_in_hydrust_toml_gives_no_context() {
    let block = PROJECT.replace("[[context]]", "[[tool.hydrust.context]]");

    let mut ctx = context();
    ctx.write("pyproject.toml", &block);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.pull("conf/config.yaml").await, [ORACLE]);

    let mut ctx = context();
    ctx.write("pyproject.toml", &block);
    ctx.write("hydrust.toml", &block);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.pull("conf/config.yaml").await, [NO_CONTEXT]);
}

#[tokio::test]
async fn test_a_python_call_gives_a_context_and_is_read_again_when_it_changes() {
    const RUN: &str = "import hydra\n\n\n@hydra.main(config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n";
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );

    ctx.write("scripts/run.py", &RUN.replace("conf\"", "../conf\""));
    ctx.notify_watched("scripts/run.py", FileChangeType::CREATED)
        .await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);

    ctx.write("scripts/run.py", RUN);
    ctx.notify_watched("scripts/run.py", FileChangeType::CHANGED)
        .await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );

    ctx.write("run.py", RUN);
    ctx.notify_watched("run.py", FileChangeType::CREATED).await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [ORACLE]);

    fs::remove_file(ctx.workspace.path().join("run.py")).unwrap();
    ctx.notify_watched("run.py", FileChangeType::DELETED).await;
    assert_eq!(
        described(&ctx.next_publish().await.diagnostics),
        [NO_CONTEXT]
    );
}

#[tokio::test]
async fn test_a_rejected_override_is_reported_in_a_config_with_no_hydra_marker() {
    const PLAIN: &str = "db:\n  host: x\n";
    let mut ctx = context();
    ctx.write("conf/config.yaml", PLAIN);
    ctx.write("run.py",
        "from hydra import compose, initialize\n\nwith initialize(\"conf\"):\n    compose(\"config\", overrides=[\"db.host=a,b\"])\n",
    );
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PLAIN).await;
    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [
            "0: invalid-runtime-context: Hydra rejects the override `db.host=a,b`: it is a sweep, which `compose` does not accept (from run.py:4)"
        ]
    );
}
