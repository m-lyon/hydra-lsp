//! End-to-end tests for the composition of a launch through the server: the
//! `invalid-runtime-context` and `unsupported-override` rules, files that change on disk, and open
//! documents.

mod common;

use std::time::Duration;

use tower_lsp::lsp_types::*;

use crate::common::files::{LAUNCHER, PROJECT};
use crate::common::*;

const PRIMARY: &str =
    "# hydrust: run[--main launch:main -cp . -cn config db.port=7]\ndefaults:\n  - db: mysql\n";

const NO_PORT: &str = "0: invalid-runtime-context: Hydra rejects the override `db.port=7`: Could not override `db.port`: the config has no such key. To add the key, use `+db.port=7`";

/// A context whose workspace has the config root `conf`.
fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    ctx.write("launch.py", LAUNCHER);
    ctx.write("conf/config.yaml", PRIMARY);
    ctx.write("conf/db/mysql.yaml", "port: 3306\n");
    ctx.write("conf/db/postgres.yaml", "host: remote\n");
    ctx
}

#[tokio::test]
async fn test_a_run_directive_and_an_entry_get_the_errors_of_the_launch() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    let primary = "# hydrust: run[--main launch:main -cp . -cn config]\n# hydrust: run[--main launch:main -cp . -cn config +db=postgres]\n# hydrust: run[--main launch:main -cp . -cn config db=oracle]\n# hydrust: run[--main launch:main -cp . -cn config db.port=range(1,5)]\ndefaults:\n  - db: mysql\n  - override cache: redis\n";
    ctx.write("conf/cache/redis.yaml", "ttl: 60\n");
    ctx.open_document("conf/config.yaml", primary).await;

    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [
            "1: invalid-runtime-context: Hydra rejects the override `+db=postgres`: The defaults list selects the config group `db` more than once. To change its option, use `db=postgres`",
            "2: invalid-runtime-context: Hydra rejects the override `db=oracle`: Could not find the config `db/oracle`: the config group `db` has no such option",
            "3: unsupported-override: The override `db.port=range(1,5)` calls the sweep function `range()`, which hydrust does not read: this runtime context is not composed",
            "6: invalid-runtime-context: Hydra rejects this runtime context: Could not override `cache`: no defaults list selects this config group",
        ]
    );
}

#[tokio::test]
async fn test_invalid_launch_is_an_error_and_unsupported_override_is_information() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = "# hydrust: run[--main launch:main -cp . -cn config db=oracle]\n# hydrust: run[--main launch:main -cp . -cn config db=glob(*)]\ndefaults:\n  - db: mysql\n";
    ctx.open_document("conf/config.yaml", primary).await;

    let published = ctx.next_publish().await;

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
                Range::new(Position::new(0, 11), Position::new(0, 61))
            ),
            (
                Some(DiagnosticSeverity::INFORMATION),
                Range::new(Position::new(1, 11), Position::new(1, 62))
            ),
        ]
    );
}

#[tokio::test]
async fn test_a_project_context_reports_at_the_start_of_the_document() {
    let mut ctx = context();
    ctx.write(
        "hydrust.toml",
        &format!("{PROJECT}overrides = [\"experiment=baseline\"]\n"),
    );
    ctx.write("conf/experiment/baseline.yaml", "a: 1\n");
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", "defaults:\n  - db: mysql\n")
        .await;

    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [
            "0: invalid-runtime-context: Hydra rejects the override `experiment=baseline`: Could not override `experiment`: no defaults list selects this config group. To add the group, use `+experiment=baseline`"
        ]
    );
}

#[tokio::test]
async fn test_a_document_with_no_context_gets_no_launch_diagnostics() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    let primary = "defaults:\n  - db: mysql\n  - db: postgres\n  - override cache: redis\n";
    ctx.open_document("conf/config.yaml", primary).await;

    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        ["0: no-runtime-context: No runtime context: the defaults list is not checked"]
    );
}

/// The launch reads `db/mysql` from disk. A change to that file is a new composition.
#[tokio::test]
async fn test_a_change_on_disk_to_a_config_of_the_launch_is_read() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.next_publish().await.diagnostics, []);

    ctx.write("conf/db/mysql.yaml", "host: local\n");
    ctx.notify_watched("conf/db/mysql.yaml", FileChangeType::CHANGED)
        .await;
    assert_eq!(described(&ctx.next_publish().await.diagnostics), [NO_PORT]);

    ctx.write("conf/db/mysql.yaml", "port: 1\n");
    ctx.notify_watched("conf/db/mysql.yaml", FileChangeType::CHANGED)
        .await;
    assert_eq!(ctx.next_publish().await.diagnostics, []);
}

/// An open document is composed in place of its file, also while it is edited.
#[tokio::test]
async fn test_an_open_buffer_is_composed_in_place_of_its_file() {
    let mut ctx = context();
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());

    ctx.open_document("conf/db/mysql.yaml", "host: local\n")
        .await;
    assert_eq!(ctx.pull("conf/config.yaml").await, [NO_PORT]);

    ctx.change_document("conf/db/mysql.yaml", 2, "port: 9\n")
        .await;
    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());
}

/// A project file writes `+experiment=*`: an experiment file is checked in its own launch
/// when it is opened, and the primary config does not get the errors of that launch.
#[tokio::test]
async fn test_a_wildcard_option_checks_the_experiment_file_that_is_opened() {
    const NO_SEED: &str = "0: invalid-runtime-context: Hydra rejects the override `seed=1`: Could not override `seed`: the config has no such key. To add the key, use `+seed=1`";
    const UNSEEDED: &str = "# @package _global_\nname: unseeded\n";

    let mut ctx = context();
    ctx.write(
        "hydrust.toml",
        &format!("{PROJECT}overrides = [\"+experiment=*\", \"seed=1\"]\n"),
    );
    ctx.write("conf/experiment/unseeded.yaml", UNSEEDED);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", "defaults:\n  - db: mysql\n")
        .await;
    ctx.open_document("conf/experiment/unseeded.yaml", UNSEEDED)
        .await;

    assert_eq!(ctx.pull("conf/experiment/unseeded.yaml").await, [NO_SEED]);
    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [
            "0: incomplete-runtime-context: The composed config is not fully checked: the override '+experiment=*' is not expanded. To check the config files that it matches together with this config, open them"
        ]
    );
}

/// The composed config of an opened experiment file has the primary config, also when that
/// is open too.
#[tokio::test]
async fn test_an_opened_experiment_file_is_checked_together_with_the_primary_config() {
    const PRIMARY: &str = "model:\n  _target_: my_module.ClassWithInit\n  value: 1\n  name: main\n";
    const ADDS: &str = "# @package _global_\nmodel:\n  size: 2\n";

    let mut ctx = context();
    ctx.write(
        "hydrust.toml",
        &format!("{PROJECT}overrides = [\"+experiment=*\"]\n"),
    );
    ctx.write("conf/config.yaml", PRIMARY);
    ctx.write("conf/experiment/adds.yaml", ADDS);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    ctx.open_document("conf/experiment/adds.yaml", ADDS).await;

    assert_eq!(
        ctx.pull("conf/experiment/adds.yaml").await,
        [format!("2: {UNKNOWN_SIZE}")]
    );
}

const MODEL_PRIMARY: &str = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - _self_\ndb:\n  name: main\n";

const MODEL_FRAGMENT: &str = "_target_: my_module.ClassWithInit\nvalue: 1\nsize: 2\n";

const UNKNOWN_SIZE: &str =
    "unknown-argument: Unknown parameter 'size' for 'ClassWithInit.__init__'";

/// The arguments are checked after the merge. A problem in a closed fragment is shown on the
/// defaults-list entry that loads it, and in the fragment once it is open.
#[tokio::test]
async fn test_a_problem_in_a_fragment_moves_to_the_fragment_when_it_is_opened() {
    let mut ctx = context();
    ctx.write("conf/db/mysql.yaml", MODEL_FRAGMENT);
    ctx.initialize_with_pull_support().await;
    ctx.open_document("conf/config.yaml", MODEL_PRIMARY).await;

    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [format!("2: {UNKNOWN_SIZE} (in conf/db/mysql.yaml:3)")]
    );

    ctx.open_document("conf/db/mysql.yaml", MODEL_FRAGMENT)
        .await;
    assert_eq!(
        ctx.pull("conf/db/mysql.yaml").await,
        [format!("2: {UNKNOWN_SIZE}")]
    );
    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());
}

#[tokio::test]
async fn test_a_missing_argument_of_a_fragment_is_reported_with_the_launch_that_lacks_it() {
    let mut ctx = context();
    let fragment = "# hydrust: fragment\n_target_: my_module.ClassWithInit\nvalue: 1\n";
    let missing =
        "missing-argument: Missing required parameter 'name' for 'ClassWithInit.__init__'";
    let primary = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n";
    ctx.write("conf/db/mysql.yaml", fragment);
    ctx.initialize_with_pull_support().await;

    ctx.open_document("conf/config.yaml", primary).await;
    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [format!("2: {missing} (in conf/db/mysql.yaml:2)")]
    );

    ctx.open_document("conf/db/mysql.yaml", fragment).await;
    assert_eq!(
        ctx.pull("conf/db/mysql.yaml").await,
        [format!("1: {missing}")]
    );

    ctx.change_document("conf/config.yaml", 2, "a: 1\n").await;
    assert_eq!(ctx.pull("conf/db/mysql.yaml").await, Vec::<String>::new());
}

#[tokio::test]
async fn test_a_client_with_related_information_gets_a_link_to_the_fragment() {
    let mut ctx = context();
    ctx.write("conf/db/mysql.yaml", MODEL_FRAGMENT);
    let mut initialize = ctx.initialize_params(
        hydrust::NegotiatedFeatures {
            pull_diagnostics: true,
            ..hydrust::NegotiatedFeatures::default()
        },
        None,
    );
    if let Some(text_document) = initialize.capabilities.text_document.as_mut() {
        text_document.publish_diagnostics = Some(PublishDiagnosticsClientCapabilities {
            related_information: Some(true),
            ..Default::default()
        });
    }
    ctx.request::<request::Initialize>(initialize).await;
    ctx.notify::<notification::Initialized>(InitializedParams {})
        .await;
    ctx.open_document("conf/config.yaml", MODEL_PRIMARY).await;

    let diagnostics = ctx.pull_diagnostics("conf/config.yaml").await;
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("expected one diagnostic, got {diagnostics:?}");
    };
    assert_eq!(
        described(std::slice::from_ref(diagnostic)),
        [format!("2: {UNKNOWN_SIZE}")]
    );
    let related = diagnostic
        .related_information
        .as_deref()
        .unwrap_or_default();
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].location.uri, ctx.doc_uri("conf/db/mysql.yaml"));
    assert_eq!(related[0].location.range.start, Position::new(2, 0));
}

/// An edit to the primary config is published again in the open fragment, for a push client.
#[tokio::test]
async fn test_an_edit_to_the_primary_config_refreshes_the_open_fragment() {
    let mut ctx = context();
    ctx.write("conf/db/mysql.yaml", MODEL_FRAGMENT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", MODEL_PRIMARY).await;
    ctx.open_document("conf/db/mysql.yaml", MODEL_FRAGMENT)
        .await;

    let without_name = MODEL_PRIMARY.replace("db:\n  name: main\n", "");
    ctx.change_document("conf/config.yaml", 2, &without_name)
        .await;

    let fragment = ctx.doc_uri("conf/db/mysql.yaml");
    let missing =
        "0: missing-argument: Missing required parameter 'name' for 'ClassWithInit.__init__'";
    let published = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let params = ctx.recv::<PublishDiagnosticsParams>().await;
            if params.uri == fragment && described(&params.diagnostics).iter().any(|d| d == missing)
            {
                return described(&params.diagnostics);
            }
        }
    })
    .await
    .expect("the fragment must be published again");
    assert_eq!(
        published,
        [missing.to_string(), format!("2: {UNKNOWN_SIZE}")]
    );
}

/// Wait until the fragment `conf/db/mysql.yaml` is published with the diagnostics
/// `expected`.
async fn wait_for_fragment(ctx: &mut TestContext, expected: &[String]) {
    let fragment = ctx.doc_uri("conf/db/mysql.yaml");
    let mut last = None;
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let params = ctx.recv::<PublishDiagnosticsParams>().await;
            if params.uri == fragment {
                let published = described(&params.diagnostics);
                if published == expected {
                    return;
                }
                last = Some(published);
            }
        }
    })
    .await;
    assert!(found.is_ok(), "expected {expected:?}, last got {last:?}");
}

/// A fragment that the primary config stops loading loses the diagnostics of the launch.
#[tokio::test]
async fn test_a_fragment_is_refreshed_when_no_launch_loads_it_any_more() {
    let mut ctx = context();
    ctx.write("conf/db/mysql.yaml", MODEL_FRAGMENT);
    ctx.initialize().await;
    ctx.open_document("conf/db/mysql.yaml", MODEL_FRAGMENT)
        .await;
    let alone = described(&ctx.next_publish().await.diagnostics);
    let launched = [format!("2: {UNKNOWN_SIZE}")];
    assert_ne!(alone, launched);

    ctx.open_document("conf/config.yaml", MODEL_PRIMARY).await;
    wait_for_fragment(&mut ctx, &launched).await;

    let postgres = MODEL_PRIMARY.replace("mysql", "postgres");
    ctx.change_document("conf/config.yaml", 2, &postgres).await;
    wait_for_fragment(&mut ctx, &alone).await;

    ctx.change_document("conf/config.yaml", 3, MODEL_PRIMARY)
        .await;
    wait_for_fragment(&mut ctx, &launched).await;

    ctx.close_document("conf/config.yaml").await;
    wait_for_fragment(&mut ctx, &alone).await;
}

/// The files that are published until the server sends nothing for a second.
async fn published_until_quiet(ctx: &mut TestContext) -> Vec<Url> {
    let mut published = Vec::new();
    while let Ok(params) = tokio::time::timeout(
        Duration::from_secs(1),
        ctx.recv::<PublishDiagnosticsParams>(),
    )
    .await
    {
        published.push(params.uri);
    }
    published
}

#[tokio::test]
async fn test_an_edit_refreshes_only_the_documents_of_its_launches() {
    let mut ctx = context();
    ctx.write("conf/db/mysql.yaml", MODEL_FRAGMENT);
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", MODEL_PRIMARY).await;
    ctx.open_document("conf/db/mysql.yaml", MODEL_FRAGMENT)
        .await;
    ctx.open_document("conf/other.yaml", MODEL_FRAGMENT).await;
    ctx.open_document("conf/unrelated.yaml", "a: 1\n").await;
    published_until_quiet(&mut ctx).await;

    ctx.change_document("conf/unrelated.yaml", 2, "a: 2\n")
        .await;
    let unrelated = ctx.doc_uri("conf/unrelated.yaml");
    assert_eq!(published_until_quiet(&mut ctx).await, [unrelated]);

    let postgres = MODEL_PRIMARY.replace("mysql", "postgres");
    let primary = ctx.doc_uri("conf/config.yaml");
    let fragment = ctx.doc_uri("conf/db/mysql.yaml");
    ctx.change_document("conf/config.yaml", 2, &postgres).await;
    assert_eq!(
        published_until_quiet(&mut ctx).await,
        [primary.clone(), fragment]
    );

    ctx.change_document("conf/config.yaml", 3, &format!("{postgres}# end\n"))
        .await;
    assert_eq!(published_until_quiet(&mut ctx).await, [primary]);
}

/// A fragment can declare the launch that loads another fragment. Without the directive
/// no open document gives that launch.
#[tokio::test]
async fn test_a_fragment_is_refreshed_when_another_fragment_drops_the_launch() {
    let mut ctx = context();
    ctx.write("conf/db/mysql.yaml", MODEL_FRAGMENT);
    let primary = format!("{MODEL_PRIMARY}extra: 1\n")
        .lines()
        .filter(|line| !line.starts_with("# hydrust"))
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .replace("defaults:\n", "defaults:\n  - side\n");
    ctx.write("conf/config.yaml", &primary);
    ctx.initialize().await;
    ctx.open_document("conf/db/mysql.yaml", MODEL_FRAGMENT)
        .await;
    let alone = described(&ctx.next_publish().await.diagnostics);
    let launched = [format!("2: {UNKNOWN_SIZE}")];
    assert_ne!(alone, launched);

    let side = "# hydrust: run[--main launch:main -cp . -cn config]\nside: 1\n";
    ctx.open_document("conf/side.yaml", side).await;
    wait_for_fragment(&mut ctx, &launched).await;

    ctx.change_document("conf/side.yaml", 2, "side: 1\n").await;
    wait_for_fragment(&mut ctx, &alone).await;
}

/// The hint of a closed fragment is on the defaults-list entry that loads it.
#[tokio::test]
async fn test_the_incomplete_hint_moves_to_the_fragment_when_it_is_opened() {
    const HINT: &str = "incomplete-runtime-context: 'val' is not checked in the composed config: it merges onto '${my_resolver:1}', which hydrust does not resolve";
    const FRAGMENT: &str = "# @package _global_\nval: {n: 1}\n";

    let mut ctx = context();
    ctx.write("conf/exp/fast.yaml", FRAGMENT);
    ctx.initialize_with_pull_support().await;
    ctx.open_document(
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - _self_\n  - exp: fast\nval: ${my_resolver:1}\n"
            ,
    )
    .await;
    assert_eq!(
        ctx.pull("conf/config.yaml").await,
        [format!("3: {HINT} (in conf/exp/fast.yaml:2)")]
    );

    ctx.open_document("conf/exp/fast.yaml", FRAGMENT).await;
    assert_eq!(ctx.pull("conf/exp/fast.yaml").await, [format!("1: {HINT}")]);
    assert_eq!(ctx.pull("conf/config.yaml").await, Vec::<String>::new());
}
