//! End-to-end tests for go to definition, hover, completion and semantic tokens on `${...}`.

mod common;

use std::fs;

use tower_lsp::lsp_types::request::{
    Completion, GotoDefinition, HoverRequest, SemanticTokensFullRequest,
};
use tower_lsp::lsp_types::*;

use crate::common::*;

const LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=None, config_path=None)\ndef main(cfg): ...\n";

const CONFIG: &str = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - _self_\nname: app\nurl: ${db.host}:${db.port}\nall: ${db}\nhydra:\n  run:\n    dir: out/${name}\n";
/// None of its lines marks it as a Hydra file.
const MYSQL: &str = "host: localhost\nport: 3306\ntitle: ${name} ${.port}\n";

async fn context(files: &[(&str, &str)]) -> TestContext {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    fs::write(ctx.workspace.path().join("launch.py"), LAUNCHER).unwrap();
    for (path, contents) in files {
        let path = ctx.workspace.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    ctx.initialize().await;
    for (path, contents) in files {
        ctx.open_document(path, contents.to_string()).await;
    }
    ctx
}

/// The position of the cursor `|` in `text`, a part of the config `path`.
fn cursor(ctx: &TestContext, path: &str, text: &str) -> TextDocumentPositionParams {
    let contents = fs::read_to_string(ctx.workspace.path().join(path)).unwrap();
    let start = contents.find(&text.replace('|', "")).unwrap() + text.find('|').unwrap();
    let line_start = contents[..start].rfind('\n').map_or(0, |at| at + 1);
    let line = contents[..start].matches('\n').count();
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier {
            uri: ctx.doc_uri(path),
        },
        position: Position::new(line as u32, (start - line_start) as u32),
    }
}

/// Each place that opens, as `file:line:column`.
async fn definitions(ctx: &mut TestContext, path: &str, text: &str) -> Vec<String> {
    let response = ctx
        .request::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: cursor(ctx, path, text),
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
    let shown = locations.into_iter().map(|location| {
        let file = location.uri.as_str().strip_prefix(root.as_str()).unwrap();
        let start = location.range.start;
        let file = file.trim_start_matches('/');
        format!("{file}:{}:{}", start.line + 1, start.character + 1)
    });
    shown.collect()
}

async fn hover(ctx: &mut TestContext, path: &str, text: &str) -> Option<String> {
    let hover = ctx
        .request::<HoverRequest>(HoverParams {
            text_document_position_params: cursor(ctx, path, text),
            work_done_progress_params: Default::default(),
        })
        .await?;
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markup, got {hover:?}");
    };
    Some(markup.value)
}

/// Each completion as `label = detail`.
async fn completions(ctx: &mut TestContext, path: &str, text: &str) -> Vec<String> {
    let response = ctx
        .request::<Completion>(CompletionParams {
            text_document_position: cursor(ctx, path, text),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .await;
    let Some(CompletionResponse::Array(items)) = response else {
        return Vec::new();
    };
    let shown = items.into_iter().map(|item| match item.detail {
        Some(detail) => format!("{} = {detail}", item.label),
        None => item.label,
    });
    shown.collect()
}

#[tokio::test]
async fn a_key_opens_the_line_that_sets_it_in_the_launch() {
    let mut ctx = context(&[("conf/config.yaml", CONFIG), ("conf/db/mysql.yaml", MYSQL)]).await;

    let (config, mysql) = ("conf/config.yaml", "conf/db/mysql.yaml");
    let opens = [
        (config, "${db.h|ost}", "conf/db/mysql.yaml:1:1"),
        (config, "${db.port|}", "conf/db/mysql.yaml:2:1"),
        (config, "out/${na|me}", "conf/config.yaml:5:1"),
        (mysql, "${na|me}", "conf/config.yaml:5:1"),
        (mysql, "${.po|rt}", "conf/db/mysql.yaml:2:1"),
    ];
    for (path, text, place) in opens {
        assert_eq!(definitions(&mut ctx, path, text).await, [place], "{text}");
    }
    assert_eq!(definitions(&mut ctx, config, "url|:").await, [""; 0]);
}

#[tokio::test]
async fn a_key_that_an_override_sets_opens_the_config_that_has_it() {
    let run = CONFIG.replace("-cn config]", "-cn config db.port=1 +added=2]");
    let config = format!("{run}extra: ${{added}}\n");
    let mut ctx = context(&[("conf/config.yaml", &config), ("conf/db/mysql.yaml", MYSQL)]).await;

    let path = "conf/config.yaml";
    assert_eq!(
        definitions(&mut ctx, path, "${db.po|rt}").await,
        ["conf/db/mysql.yaml:2:1"]
    );
    assert_eq!(definitions(&mut ctx, path, "${ad|ded}").await, [""; 0]);
    assert_eq!(
        hover(&mut ctx, path, "${ad|ded}").await.unwrap(),
        "```yaml\nadded: 2\n```\n\nSet by an override"
    );
}

#[tokio::test]
async fn hover_shows_the_value_in_the_launch() {
    let config = format!("{CONFIG}again: ${{url}}\n");
    let mut ctx = context(&[("conf/config.yaml", &config), ("conf/db/mysql.yaml", MYSQL)]).await;

    let path = "conf/config.yaml";
    assert_eq!(
        hover(&mut ctx, path, "${db.po|rt}").await.unwrap(),
        "```yaml\ndb.port: 3306\n```\n\nSet in `conf/db/mysql.yaml`"
    );
    assert_eq!(
        hover(&mut ctx, path, "${d|b}").await.unwrap(),
        "```yaml\ndb:\n  host: localhost\n  port: 3306\n  title: ${name} ${.port}\n```"
    );
    assert_eq!(hover(&mut ctx, path, "na|me: app").await, None);
}

#[tokio::test]
async fn launches_that_disagree_are_all_shown() {
    let run = "# hydrust: run[--main launch:main -cp . -cn config]\n";
    let other = run.replace("config]", "config db=postgres]");
    let config = CONFIG.replace(run, &format!("{run}{other}"));
    let postgres = "port: 5432\n";
    let mut ctx = context(&[
        ("conf/config.yaml", &config),
        ("conf/db/mysql.yaml", MYSQL),
        ("conf/db/postgres.yaml", postgres),
    ])
    .await;

    let path = "conf/config.yaml";
    assert_eq!(
        definitions(&mut ctx, path, "${db.po|rt}").await,
        ["conf/db/mysql.yaml:2:1", "conf/db/postgres.yaml:1:1"]
    );
    assert_eq!(
        hover(&mut ctx, path, "${db.po|rt}").await.unwrap(),
        "Runtime context: `config`\n\n```yaml\ndb.port: 3306\n```\n\nSet in `conf/db/mysql.yaml`\n\n---\n\nRuntime context: `config db=postgres`\n\n```yaml\ndb.port: 5432\n```\n\nSet in `conf/db/postgres.yaml`"
    );
}

#[tokio::test]
async fn completion_gives_the_keys_of_the_composed_config() {
    let config =
        format!("{CONFIG}one: ${{\ntwo: ${{db.po}}\nthree: {{four: \"${{.}}\", five: 5}}\n");
    let mut ctx = context(&[("conf/config.yaml", &config), ("conf/db/mysql.yaml", MYSQL)]).await;

    let path = "conf/config.yaml";
    assert_eq!(
        completions(&mut ctx, path, "one: ${|").await,
        [
            "db",
            "name = app",
            "url = ${db.host}:${db.port}",
            "all = ${db}",
            "one = ${",
            "two = ${db.po}",
            "three"
        ]
    );
    assert_eq!(
        completions(&mut ctx, path, "${db.p|o}").await,
        [
            "host = localhost",
            "port = 3306",
            "title = ${name} ${.port}"
        ]
    );
    assert_eq!(
        completions(&mut ctx, path, "${.|}").await,
        ["four = ${.}", "five = 5"]
    );
    assert_eq!(
        completions(&mut ctx, "conf/db/mysql.yaml", "${.p|ort}")
            .await
            .len(),
        3
    );
    assert_eq!(completions(&mut ctx, path, "app|").await, [""; 0]);
}

#[tokio::test]
async fn with_no_launch_the_keys_of_the_file_itself_are_used() {
    let model =
        "_target_: my_module.function_with_params\nwidth: 3\narg1: ${width}\narg2: ${gone}\n";
    let plain = "width: 3\nother: ${width}\n";
    let mut ctx = context(&[("lone/model.yaml", model), ("lone/plain.yaml", plain)]).await;

    let path = "lone/model.yaml";
    assert_eq!(
        definitions(&mut ctx, path, "${wi|dth}").await,
        ["lone/model.yaml:2:1"]
    );
    assert_eq!(definitions(&mut ctx, path, "${go|ne}").await, [""; 0]);
    assert!(
        hover(&mut ctx, path, "${wi|dth}")
            .await
            .unwrap()
            .contains("width: 3")
    );
    assert_eq!(completions(&mut ctx, path, "${w|idth}").await.len(), 4);

    // It is not a Hydra file.
    let path = "lone/plain.yaml";
    assert_eq!(definitions(&mut ctx, path, "${wi|dth}").await, [""; 0]);
    assert_eq!(completions(&mut ctx, path, "${w|idth}").await, [""; 0]);
}

#[tokio::test]
async fn a_config_that_only_a_launch_makes_a_hydra_file_has_tokens() {
    let mut ctx = context(&[("conf/config.yaml", CONFIG), ("conf/db/mysql.yaml", MYSQL)]).await;

    let result = ctx
        .request::<SemanticTokensFullRequest>(SemanticTokensParams {
            text_document: TextDocumentIdentifier {
                uri: ctx.doc_uri("conf/db/mysql.yaml"),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await;
    let Some(SemanticTokensResult::Tokens(tokens)) = result else {
        panic!("expected tokens");
    };
    let variable = 5;
    let found: Vec<_> = tokens
        .data
        .iter()
        .map(|token| {
            (
                token.delta_line,
                token.delta_start,
                token.length,
                token.token_type,
            )
        })
        .collect();
    assert_eq!(found, [(2, 9, 4, variable), (0, 9, 4, variable)]);
}
