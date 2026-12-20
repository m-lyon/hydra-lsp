//! End-to-end tests for the composition of a launch through the server: the
//! `invalid-launch` and `unsupported-override` rules, files that change on disk, and open
//! documents.

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use tower_lsp::lsp_types::notification::{DidChangeTextDocument, DidChangeWatchedFiles};
use tower_lsp::lsp_types::request::DocumentDiagnosticRequest;
use tower_lsp::lsp_types::*;

use crate::common::*;

const PRIMARY: &str = "# hydrust: run[-cp . -cn config db.port=7]\ndefaults:\n  - db: mysql\n";

const NO_PORT: &str = "0: invalid-launch: Hydra rejects the override `db.port=7`: Could not override `db.port`: the config has no such key. To add the key, use `+db.port=7`";

/// Set the modification time of `path`, a file or a directory, to a later time that no
/// earlier call gave it.
///
/// The server sees a change on disk through the modification time. A change inside
/// one tick of the file system clock keeps the time, so a test that changes a
/// directory sets the time itself and does not wait for the clock.
fn advance_modified(path: &Path) {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let step = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let current = std::fs::metadata(path)
        .and_then(|data| data.modified())
        .expect("read the modification time");
    let mut options = std::fs::File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS: Windows opens a directory only with it.
        options.write(true).custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    options.read(true);
    options
        .open(path)
        .and_then(|file| file.set_modified(current + std::time::Duration::from_secs(step)))
        .expect("set the modification time");
}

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
            .and_then(|file| file.set_modified(previous + Duration::from_secs(1)))
            .unwrap();
    }
}

/// A context whose workspace has the config root `conf`.
fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    write(ctx.workspace.path(), "conf/config.yaml", PRIMARY);
    write(ctx.workspace.path(), "conf/db/mysql.yaml", "port: 3306\n");
    write(
        ctx.workspace.path(),
        "conf/db/postgres.yaml",
        "host: remote\n",
    );
    ctx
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

async fn next_publish(ctx: &mut TestContext) -> PublishDiagnosticsParams {
    tokio::time::timeout(
        Duration::from_secs(10),
        ctx.recv::<PublishDiagnosticsParams>(),
    )
    .await
    .expect("the server must publish diagnostics")
}

async fn notify_watched(ctx: &mut TestContext, path: &str, typ: FileChangeType) {
    ctx.notify::<DidChangeWatchedFiles>(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: ctx.doc_uri(path),
            typ,
        }],
    })
    .await;
}

async fn change(ctx: &mut TestContext, path: &str, version: i32, text: &str) {
    ctx.notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: ctx.doc_uri(path),
            version,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    })
    .await;
}

#[tokio::test]
async fn test_a_run_directive_and_an_entry_get_the_errors_of_the_launch() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    let primary = "# hydrust: run[-cp . -cn config]\n# hydrust: run[-cp . -cn config +db=postgres]\n# hydrust: run[-cp . -cn config db=oracle]\n# hydrust: run[-cp . -cn config db.port=range(1,5)]\ndefaults:\n  - db: mysql\n  - override cache: redis\n";
    write(ctx.workspace.path(), "conf/cache/redis.yaml", "ttl: 60\n");
    ctx.open_document("conf/config.yaml", primary.to_string())
        .await;

    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        [
            "1: invalid-launch: Hydra rejects the override `+db=postgres`: The defaults list selects the config group `db` more than once. To change its option, use `db=postgres`",
            "2: invalid-launch: Hydra rejects the override `db=oracle`: Could not find the config `db/oracle`: the config group `db` has no such option",
            "3: unsupported-override: The override `db.port=range(1,5)` calls the sweep function `range()`, which hydrust does not read: this launch is not composed",
            "6: invalid-launch: Hydra rejects this launch: Could not override `cache`: no defaults list selects this config group",
        ]
    );
}

#[tokio::test]
async fn test_invalid_launch_is_an_error_and_unsupported_override_is_information() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = "# hydrust: run[-cp . -cn config db=oracle]\n# hydrust: run[-cp . -cn config db=glob(*)]\ndefaults:\n  - db: mysql\n";
    ctx.open_document("conf/config.yaml", primary.to_string())
        .await;

    let published = next_publish(&mut ctx).await;

    let found: Vec<(Option<DiagnosticSeverity>, Range)> = published
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.severity, diagnostic.range))
        .collect();
    assert_eq!(
        found,
        [
            (
                Some(DiagnosticSeverity::ERROR),
                Range::new(Position::new(0, 11), Position::new(0, 42))
            ),
            (
                Some(DiagnosticSeverity::INFORMATION),
                Range::new(Position::new(1, 11), Position::new(1, 43))
            ),
        ]
    );
}

#[tokio::test]
async fn test_a_project_context_reports_at_the_start_of_the_document() {
    let mut ctx = context();
    write(
        ctx.workspace.path(),
        "hydrust.toml",
        "[[context]]\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"experiment=baseline\"]\n",
    );
    write(
        ctx.workspace.path(),
        "conf/experiment/baseline.yaml",
        "a: 1\n",
    );
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", "defaults:\n  - db: mysql\n".to_string())
        .await;

    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        [
            "0: invalid-launch: Hydra rejects the override `experiment=baseline`: Could not override `experiment`: no defaults list selects this config group. To add the group, use `+experiment=baseline`"
        ]
    );
}

#[tokio::test]
async fn test_a_document_with_no_context_gets_no_launch_diagnostics() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    let primary = "defaults:\n  - db: mysql\n  - db: postgres\n  - override cache: redis\n";
    ctx.open_document("conf/config.yaml", primary.to_string())
        .await;

    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );
}

/// The launch reads `db/mysql` from disk. A change to that file is a new composition.
#[tokio::test]
async fn test_a_change_on_disk_to_a_config_of_the_launch_is_read() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);

    write(ctx.workspace.path(), "conf/db/mysql.yaml", "host: local\n");
    notify_watched(&mut ctx, "conf/db/mysql.yaml", FileChangeType::CHANGED).await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_PORT]
    );

    write(ctx.workspace.path(), "conf/db/mysql.yaml", "port: 1\n");
    notify_watched(&mut ctx, "conf/db/mysql.yaml", FileChangeType::CHANGED).await;
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);
}

/// An open document is composed in place of its file, also while it is edited.
#[tokio::test]
async fn test_an_open_buffer_is_composed_in_place_of_its_file() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );

    ctx.open_document("conf/db/mysql.yaml", "host: local\n".to_string())
        .await;
    assert_eq!(pull(&mut ctx, "conf/config.yaml").await, [NO_PORT]);

    change(&mut ctx, "conf/db/mysql.yaml", 2, "port: 9\n").await;
    assert_eq!(
        pull(&mut ctx, "conf/config.yaml").await,
        Vec::<String>::new()
    );
}

/// A project file writes `+experiment=*`: the primary config is checked once for each
/// file of the group, and a file that is created in the group or deleted from it changes
/// the launches.
#[tokio::test]
async fn test_a_wildcard_option_follows_the_files_of_the_group() {
    const NO_SEED: &str = "0: invalid-launch: Hydra rejects the override `seed=1`: Could not override `seed`: the config has no such key. To add the key, use `+seed=1`";

    let mut ctx = context();
    write(
        ctx.workspace.path(),
        "hydrust.toml",
        "[[context]]\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"+experiment=*\", \"seed=1\"]\n",
    );
    write(
        ctx.workspace.path(),
        "conf/experiment/baseline.yaml",
        "# @package _global_\nseed: 0\n",
    );
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", "defaults:\n  - db: mysql\n".to_string())
        .await;
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);

    // The launch of the new file has no `seed` key.
    let group = ctx.workspace.path().join("conf/experiment");
    write(
        ctx.workspace.path(),
        "conf/experiment/unseeded.yaml",
        "# @package _global_\nname: unseeded\n",
    );
    advance_modified(&group);
    notify_watched(
        &mut ctx,
        "conf/experiment/unseeded.yaml",
        FileChangeType::CREATED,
    )
    .await;
    assert_eq!(
        described(&next_publish(&mut ctx).await.diagnostics),
        [NO_SEED]
    );

    fs::remove_file(group.join("unseeded.yaml")).unwrap();
    advance_modified(&group);
    notify_watched(
        &mut ctx,
        "conf/experiment/unseeded.yaml",
        FileChangeType::DELETED,
    )
    .await;
    assert_eq!(next_publish(&mut ctx).await.diagnostics, []);
}
