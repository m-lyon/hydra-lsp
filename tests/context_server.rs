//! End-to-end tests for the contexts a config runs in, through the server: the project
//! file, the `run` directive, open documents, and the `unresolved-default` rule.

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use tower_lsp::lsp_types::notification::{DidChangeWatchedFiles, DidCloseTextDocument};
use tower_lsp::lsp_types::request::DocumentDiagnosticRequest;
use tower_lsp::lsp_types::*;

use crate::common::*;

/// A primary config that selects one option that exists and one that does not.
const PRIMARY: &str = "defaults:\n  - db@main: mysql\n  - db: oracle\n";

const PROJECT: &str =
    "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n";

/// Code that launches a config. hydrust does not read its `version_base`.
const LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=VERSION, config_path=None)\ndef main(cfg): ...\n";

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let previous = fs::metadata(&path).and_then(|data| data.modified()).ok();
    fs::write(&path, contents).unwrap();
    // The server sees a change through the modification time, and a rewrite inside one
    // tick of the file system clock keeps the time.
    if let Some(previous) = previous {
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(previous + std::time::Duration::from_secs(1)))
            .unwrap();
    }
}

/// A context whose workspace has the config root `conf`, with no project file.
fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    write(ctx.workspace.path(), "launch.py", LAUNCHER);
    write(ctx.workspace.path(), "conf/config.yaml", PRIMARY);
    write(ctx.workspace.path(), "conf/db/mysql.yaml", "port: 3306\n");
    ctx
}

/// The diagnostics of `path` as `line: code: message`, by a pull request.
async fn pull(ctx: &mut TestContext, path: &str) -> Vec<String> {
    let report = ctx
        .request::<DocumentDiagnosticRequest>(DocumentDiagnosticParams {
            text_document: TextDocumentIdentifier {
                uri: ctx.doc_uri(path),
            },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await;
    let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) = report
    else {
        panic!("expected a full report, got {report:?}");
    };
    described(&full.full_document_diagnostic_report.items)
}

fn described(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            let code = match &diagnostic.code {
                Some(NumberOrString::String(code)) => code.as_str(),
                _ => "none",
            };
            format!(
                "{}: {code}: {}",
                diagnostic.range.start.line, diagnostic.message
            )
        })
        .collect()
}

const NO_CONTEXT: &str =
    "0: no-runtime-context: No runtime context: the defaults list is not checked";

const ORACLE: &str = "2: unresolved-default: Could not find the config `db/oracle`: the config group `db` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error";

async fn notify_watched(ctx: &mut TestContext, path: &str, typ: FileChangeType) {
    ctx.notify::<DidChangeWatchedFiles>(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: ctx.doc_uri(path),
            typ,
        }],
    })
    .await;
}

async fn next_publish(ctx: &mut TestContext) -> PublishDiagnosticsParams {
    tokio::time::timeout(
        Duration::from_secs(10),
        ctx.recv::<PublishDiagnosticsParams>(),
    )
    .await
    .expect("the server must publish diagnostics")
}

#[tokio::test]
async fn test_no_declaration_reports_no_unresolved_default_and_a_hint() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;

    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [NO_CONTEXT]);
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
        write(ctx.workspace.path(), name, &contents);
        ctx.initialize_with_pull_support().await;
        ctx.open_document("conf/config.yaml", PRIMARY.to_string())
            .await;

        assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [ORACLE], "{name}");
    }
}

#[tokio::test]
async fn test_unresolved_default_is_an_error_that_can_be_suppressed() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize().await;

    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    let published = next_publish(&mut ctx).await;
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
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);

    let inline =
        "defaults:\n  - db: mysql\n  - db: oracle  # hydrust: ignore[unresolved-default]\n";
    ctx.open_document("conf/config.yaml", inline.to_string())
        .await;
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);
}

#[tokio::test]
async fn test_unresolved_default_can_be_turned_off_in_settings() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize_with_settings(serde_json::json!({
        "rules": { "unresolved-default": "off" }
    }))
    .await;

    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;

    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);
}

#[tokio::test]
async fn test_run_directive_gives_a_context_and_reports_its_errors() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;

    let primary = format!("# hydrust: run[--main launch:main -cp . -cn config]\n{PRIMARY}");
    ctx.open_document("conf/config.yaml", primary).await;
    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        [ORACLE.replacen("2:", "3:", 1)]
    );

    let unreached = "# hydrust: run[--main launch:main -cp .. -cn config]\nport: 5432\n";
    ctx.open_document("conf/db/postgres.yaml", unreached.to_string())
        .await;
    assert_eq!(
        pull(&mut ctx, "conf/db/postgres.yaml").await,
        [
            "0: invalid-hydra-parameter: Invalid 'run' directive: the runtime context does not reach this file"
        ]
    );
}

#[tokio::test]
async fn test_an_open_buffer_wins_over_the_disk() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [ORACLE]);

    // A buffer with no file on disk yet supplies the option.
    ctx.open_document("conf/db/oracle.yaml", "port: 1521\n".to_string())
        .await;
    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );

    // A closed document keeps its input with no text; it is not read.
    ctx.notify::<DidCloseTextDocument>(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier {
            uri: ctx.doc_uri("conf/db/oracle.yaml"),
        },
    })
    .await;
    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [ORACLE]);
}

/// The next diagnostics published for `path`, skipping those of other documents.
async fn next_publish_for(ctx: &mut TestContext, path: &str) -> Vec<String> {
    let uri = ctx.doc_uri(path);
    loop {
        let published = next_publish(ctx).await;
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
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(
        next_publish_for(&mut ctx, "conf/config.yaml").await,
        [ORACLE]
    );

    // A buffer with no file on disk yet supplies the option.
    ctx.open_document("conf/db/oracle.yaml", "port: 1521\n".to_string())
        .await;
    assert_eq!(
        next_publish_for(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );

    ctx.notify::<DidCloseTextDocument>(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier {
            uri: ctx.doc_uri("conf/db/oracle.yaml"),
        },
    })
    .await;
    assert_eq!(
        next_publish_for(&mut ctx, "conf/config.yaml").await,
        [ORACLE]
    );
}

#[tokio::test]
async fn test_an_open_primary_config_supplies_its_search_path() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    write(
        ctx.workspace.path(),
        "shared/db/oracle.yaml",
        "port: 1521\n",
    );
    ctx.initialize_with_pull_support().await;

    // On disk the primary config has no `hydra.searchpath`; the buffer adds one.
    let with_searchpath = format!("{PRIMARY}hydra:\n  searchpath:\n    - file://shared\n");
    ctx.open_document("conf/config.yaml", with_searchpath).await;

    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn test_the_project_file_is_reloaded_when_it_changes() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_CONTEXT]
    );

    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    notify_watched(&mut ctx, "hydrust.toml", FileChangeType::CREATED).await;
    let created = next_publish(&mut ctx).await;
    assert_eq!(created.uri, ctx.doc_uri("conf/config.yaml"));
    assert_eq!(described(&created.diagnostics), [ORACLE]);

    write(
        ctx.workspace.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"elsewhere\"\nconfig-name = \"config\"\n",
    );
    notify_watched(&mut ctx, "hydrust.toml", FileChangeType::CHANGED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_CONTEXT]
    );

    // A file that cannot be read gives no context, and the server keeps running.
    write(ctx.workspace.path(), "hydrust.toml", "[[context]\n");
    notify_watched(&mut ctx, "hydrust.toml", FileChangeType::CHANGED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_CONTEXT]
    );

    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    notify_watched(&mut ctx, "hydrust.toml", FileChangeType::CHANGED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );

    fs::remove_file(ctx.workspace.path().join("hydrust.toml")).unwrap();
    notify_watched(&mut ctx, "hydrust.toml", FileChangeType::DELETED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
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
    use tower_lsp::lsp_types::notification::DidChangeTextDocument;

    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    // Many entries, so the job looks up many configs.
    let mut primary = String::from("defaults:\n");
    for index in 0..200 {
        write(
            ctx.workspace.path(),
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
            ctx.notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: ctx.doc_uri("conf/config.yaml"),
                    version: version as i32,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: format!("{primary}# edit {version}\n"),
                }],
            })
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
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );

    write(ctx.workspace.path(), "conf/db/oracle.yaml", "port: 1521\n");
    notify_watched(&mut ctx, "conf/db/oracle.yaml", FileChangeType::CREATED).await;
    let created = next_publish(&mut ctx).await;
    assert_eq!(created.uri, ctx.doc_uri("conf/config.yaml"));
    assert_eq!(created.diagnostics, []);

    fs::remove_file(ctx.workspace.path().join("conf/db/oracle.yaml")).unwrap();
    notify_watched(&mut ctx, "conf/db/oracle.yaml", FileChangeType::DELETED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );
}

/// A new group directory: the message changes once a file in the group exists.
#[tokio::test]
async fn test_a_group_created_on_disk_is_seen() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize().await;
    let primary = "defaults:\n  - model: resnet\n";
    ctx.open_document("conf/config.yaml", primary.to_string())
        .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [
            "1: unresolved-default: Could not find the config `model/resnet`: it is not in the config search path. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error"
        ]
    );

    write(ctx.workspace.path(), "conf/model/vit.yaml", "depth: 12\n");
    notify_watched(&mut ctx, "conf/model/vit.yaml", FileChangeType::CREATED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [
            "1: unresolved-default: Could not find the config `model/resnet`: the config group `model` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error"
        ]
    );
}

/// A change on disk to a config that is not open is read: here the primary config
/// of a `run` directive gains the defaults-list entry that reaches the open file.
#[tokio::test]
async fn test_a_config_changed_on_disk_is_read_again() {
    let mut ctx = context();
    write(ctx.workspace.path(), "conf/db/postgres.yaml", "");
    ctx.initialize().await;
    let fragment = "# hydrust: run[--main launch:main -cp .. -cn config]\nport: 5432\n";
    ctx.open_document("conf/db/postgres.yaml", fragment.to_string())
        .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [
            "0: invalid-hydra-parameter: Invalid 'run' directive: the runtime context does not reach this file"
        ]
    );

    write(
        ctx.workspace.path(),
        "conf/config.yaml",
        "defaults:\n  - db: postgres\n",
    );
    notify_watched(&mut ctx, "conf/config.yaml", FileChangeType::CHANGED).await;
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);
}

/// The file of an open document changes on disk: the buffer still gives the text.
#[tokio::test]
async fn test_an_open_buffer_wins_over_its_changed_file() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );

    // On disk the entry is gone; the buffer still has it.
    write(
        ctx.workspace.path(),
        "conf/config.yaml",
        "defaults:\n  - db: mysql\n",
    );
    notify_watched(&mut ctx, "conf/config.yaml", FileChangeType::CHANGED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );
}

/// A client with refresh support is asked for the tokens and the diagnostics again.
#[tokio::test]
async fn test_a_config_change_asks_a_pull_client_to_refresh() {
    let mut ctx = context();
    write(ctx.workspace.path(), "hydrust.toml", PROJECT);
    ctx.initialize_with_capabilities(hydrust::NegotiatedFeatures {
        pull_diagnostics: true,
        diagnostic_refresh: true,
        semantic_tokens_refresh: true,
        ..hydrust::NegotiatedFeatures::default()
    })
    .await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [ORACLE]);

    write(ctx.workspace.path(), "conf/db/oracle.yaml", "port: 1521\n");
    notify_watched(&mut ctx, "conf/db/oracle.yaml", FileChangeType::CREATED).await;

    for refresh in [
        "workspace/semanticTokens/refresh",
        "workspace/diagnostic/refresh",
    ] {
        let (id, _) = tokio::time::timeout(Duration::from_secs(10), ctx.recv_request(refresh))
            .await
            .unwrap_or_else(|_| panic!("the server must send {refresh}"));
        ctx.reply_ok(id).await;
    }
    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );
}

/// A `hydrust.toml` in the `pyproject.toml` form gives no context, and it still wins
/// over a `pyproject.toml`, so the mistake is not hidden.
#[tokio::test]
async fn test_a_tool_table_in_hydrust_toml_gives_no_context() {
    let block = PROJECT.replace("[[context]]", "[[tool.hydrust.context]]");

    let mut ctx = context();
    write(ctx.workspace.path(), "pyproject.toml", &block);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [ORACLE]);

    let mut ctx = context();
    write(ctx.workspace.path(), "pyproject.toml", &block);
    write(ctx.workspace.path(), "hydrust.toml", &block);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [NO_CONTEXT]);
}

#[tokio::test]
async fn test_a_python_call_gives_a_context_and_is_read_again_when_it_changes() {
    const RUN: &str = "import hydra\n\n\n@hydra.main(config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n";
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_CONTEXT]
    );

    write(
        ctx.workspace.path(),
        "scripts/run.py",
        &RUN.replace("conf\"", "../conf\""),
    );
    notify_watched(&mut ctx, "scripts/run.py", FileChangeType::CREATED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );

    write(ctx.workspace.path(), "scripts/run.py", RUN);
    notify_watched(&mut ctx, "scripts/run.py", FileChangeType::CHANGED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_CONTEXT]
    );

    write(ctx.workspace.path(), "run.py", RUN);
    notify_watched(&mut ctx, "run.py", FileChangeType::CREATED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [ORACLE]
    );

    fs::remove_file(ctx.workspace.path().join("run.py")).unwrap();
    notify_watched(&mut ctx, "run.py", FileChangeType::DELETED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_CONTEXT]
    );
}

#[tokio::test]
async fn test_a_rejected_override_is_reported_in_a_config_with_no_hydra_marker() {
    const PLAIN: &str = "db:\n  host: x\n";
    let mut ctx = context();
    write(ctx.workspace.path(), "conf/config.yaml", PLAIN);
    write(
        ctx.workspace.path(),
        "run.py",
        "from hydra import compose, initialize\n\nwith initialize(\"conf\"):\n    compose(\"config\", overrides=[\"db.host=a,b\"])\n",
    );
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PLAIN.to_string())
        .await;
    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        [
            "0: invalid-runtime-context: Hydra rejects the override `db.host=a,b`: it is a sweep, which `compose` does not accept (from run.py:4)"
        ]
    );
}
