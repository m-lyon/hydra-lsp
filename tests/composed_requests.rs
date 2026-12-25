//! End-to-end tests for hover, signature help and semantic tokens in a runtime context.

mod common;

use std::fs;

use hydrust::NegotiatedFeatures;
use tower_lsp::lsp_types::notification::DidChangeTextDocument;
use tower_lsp::lsp_types::request::{
    HoverRequest, SemanticTokensFullRequest, SignatureHelpRequest,
};
use tower_lsp::lsp_types::*;

use crate::common::*;

const PRIMARY: &str = "# hydrust: run[-cp . -cn config]\ndefaults:\n  - model: small\n  - _self_\nmodel:\n  _target_: calls.Small\n";

const SMALL: &str = "width: 3\nnames: [a, 1]\n";

/// A workspace with a fragment, `conf/model/small.yaml`, whose `_target_` is in the primary
/// config.
fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    write(
        &ctx,
        "calls.py",
        "class Small:\n    def __init__(self, width: int, names: list):\n        pass\n\n\nclass Large:\n    def __init__(self, depth: int, width: int):\n        pass\n",
    );
    write(&ctx, "conf/config.yaml", PRIMARY);
    write(&ctx, "conf/model/small.yaml", SMALL);
    ctx
}

fn write(ctx: &TestContext, path: &str, contents: &str) {
    let path = ctx.workspace.path().join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn at(ctx: &TestContext, path: &str, line: u32, character: u32) -> TextDocumentPositionParams {
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier {
            uri: ctx.doc_uri(path),
        },
        position: Position::new(line, character),
    }
}

/// The hover text, with the workspace directory as `<root>`.
async fn hover(ctx: &mut TestContext, path: &str, line: u32, character: u32) -> Option<String> {
    let hover = ctx
        .request::<HoverRequest>(HoverParams {
            text_document_position_params: at(ctx, path, line, character),
            work_done_progress_params: Default::default(),
        })
        .await?;
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markup, got {hover:?}");
    };
    let root = Url::from_file_path(ctx.workspace.path()).unwrap();
    Some(markup.value.replace(root.as_str(), "<root>"))
}

/// Each signature as `label [active parameter] documentation`.
async fn signatures(
    ctx: &mut TestContext,
    path: &str,
    line: u32,
    character: u32,
) -> Option<Vec<String>> {
    let help = ctx
        .request::<SignatureHelpRequest>(SignatureHelpParams {
            context: None,
            text_document_position_params: at(ctx, path, line, character),
            work_done_progress_params: Default::default(),
        })
        .await?;
    let shown = help.signatures.into_iter().map(|signature| {
        let documentation = match signature.documentation {
            Some(Documentation::MarkupContent(markup)) => format!(" {}", markup.value),
            _ => String::new(),
        };
        let active = signature.active_parameter.unwrap();
        format!("{} [{active}]{documentation}", signature.label)
    });
    Some(shown.collect())
}

/// Each token as `(line, start, length, type)`.
async fn tokens(ctx: &mut TestContext, path: &str) -> Option<Vec<(u32, u32, u32, u32)>> {
    let result = ctx
        .request::<SemanticTokensFullRequest>(SemanticTokensParams {
            text_document: TextDocumentIdentifier {
                uri: ctx.doc_uri(path),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await?;
    let SemanticTokensResult::Tokens(tokens) = result else {
        panic!("expected all tokens");
    };
    let (mut line, mut start) = (0, 0);
    let absolute = tokens.data.into_iter().map(|token| {
        if token.delta_line > 0 {
            start = 0;
        }
        line += token.delta_line;
        start += token.delta_start;
        (line, start, token.length, token.token_type)
    });
    Some(absolute.collect())
}

const PARAMETER: u32 = 3;
const PROPERTY: u32 = 4;
const STRING: u32 = 6;
const NUMBER: u32 = 7;

#[tokio::test]
async fn a_fragment_takes_the_target_of_the_config_that_loads_it() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/model/small.yaml", SMALL.to_string())
        .await;
    // No open document gives a launch that loads the fragment.
    assert_eq!(hover(&mut ctx, "conf/model/small.yaml", 0, 2).await, None);
    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 0, 8).await,
        None
    );
    assert_eq!(tokens(&mut ctx, "conf/model/small.yaml").await, None);

    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;

    assert_eq!(
        hover(&mut ctx, "conf/model/small.yaml", 0, 2)
            .await
            .unwrap(),
        "```python\nclass Small:\n\n    def __init__(self, width: int, names: list):\n```\n\n`_target_` from [conf/config.yaml:6](<root>/conf/config.yaml#L6)"
    );
    // The value of an argument has no hover.
    assert_eq!(hover(&mut ctx, "conf/model/small.yaml", 0, 7).await, None);
    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 1, 8)
            .await
            .unwrap(),
        ["Small(width: int, names: list) [1]"]
    );
    assert_eq!(
        tokens(&mut ctx, "conf/model/small.yaml").await.unwrap(),
        [
            (0, 0, 5, PARAMETER),
            (0, 7, 1, NUMBER),
            (1, 0, 5, PARAMETER),
            (1, 8, 1, STRING),
            (1, 11, 1, NUMBER),
        ]
    );
}

#[tokio::test]
async fn contexts_that_disagree_are_named() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = PRIMARY.replace(
        "\ndefaults",
        "\n# hydrust: run[-cp . -cn config model._target_=calls.Large]\ndefaults",
    );
    ctx.open_document("conf/config.yaml", primary).await;
    ctx.open_document("conf/model/small.yaml", SMALL.to_string())
        .await;

    assert_eq!(
        hover(&mut ctx, "conf/model/small.yaml", 0, 2)
            .await
            .unwrap(),
        "Runtime context: `config`\n\n```python\nclass Small:\n\n    def __init__(self, width: int, names: list):\n```\n\n`_target_` from [conf/config.yaml:7](<root>/conf/config.yaml#L7)\n\n---\n\nRuntime context: `config model._target_=calls.Large`\n\n```python\nclass Large:\n\n    def __init__(self, depth: int, width: int):\n```\n\n`_target_` from the override `model._target_=calls.Large`"
    );
    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 0, 7)
            .await
            .unwrap(),
        [
            "Small(width: int, names: list) [0] Runtime context: `config`",
            "Large(depth: int, width: int) [1] Runtime context: `config model._target_=calls.Large`",
        ]
    );
    // The hover on a `_target_` value describes that value.
    assert_eq!(
        hover(&mut ctx, "conf/config.yaml", 6, 20).await.unwrap(),
        "```python\nclass Small:\n\n    def __init__(self, width: int, names: list):\n```"
    );
}

#[tokio::test]
async fn an_overload_is_chosen_from_the_merged_arguments() {
    let mut ctx = context();
    write(
        &ctx,
        "pair.py",
        "from typing import overload\n\n@overload\ndef f(a: int) -> int: ...\n@overload\ndef f(a: int, b: str) -> str: ...\ndef f(a, b=None): ...\n",
    );
    write(&ctx, "conf/model/small.yaml", "b: x\n");
    ctx.initialize().await;
    let alone = "defaults:\n  - model: small\n  - _self_\nmodel:\n  _target_: pair.f\n  a: 1\n";
    ctx.open_document("conf/config.yaml", alone.to_string())
        .await;
    let hovered = hover(&mut ctx, "conf/config.yaml", 4, 14).await.unwrap();
    assert!(!hovered.contains("b: str"), "{hovered}");

    let launched = format!("# hydrust: run[-cp . -cn config]\n{alone}");
    ctx.open_document("conf/config.yaml", launched).await;
    let hovered = hover(&mut ctx, "conf/config.yaml", 5, 14).await.unwrap();
    assert!(hovered.contains("b: str"), "{hovered}");
    assert!(!hovered.contains("-> int"), "{hovered}");
}

#[tokio::test]
async fn a_file_loaded_at_two_packages_names_both() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = "# hydrust: run[-cp . -cn config]\ndefaults:\n  - model@first: small\n  - model@second: small\n  - _self_\nfirst:\n  _target_: calls.Small\nsecond:\n  _target_: calls.Large\n";
    ctx.open_document("conf/config.yaml", primary.to_string())
        .await;
    ctx.open_document("conf/model/small.yaml", SMALL.to_string())
        .await;

    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 0, 7)
            .await
            .unwrap(),
        [
            "Small(width: int, names: list) [0] Runtime context: `config` at `first`",
            "Large(depth: int, width: int) [1] Runtime context: `config` at `second`",
        ]
    );
}

#[tokio::test]
async fn args_and_hydra_keywords_of_a_fragment_are_read() {
    let mut ctx = context();
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    let fragment = "_args_: [3, [a]]\n_partial_: true\n_convert_: all\n";
    ctx.open_document("conf/model/small.yaml", fragment.to_string())
        .await;

    for (character, active) in [(9, 0), (12, 1)] {
        assert_eq!(
            signatures(&mut ctx, "conf/model/small.yaml", 0, character)
                .await
                .unwrap(),
            [format!("Small(width: int, names: list) [{active}]")]
        );
    }
    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 1, 12).await,
        None
    );
    assert_eq!(
        tokens(&mut ctx, "conf/model/small.yaml").await.unwrap(),
        [
            (0, 0, 6, PROPERTY),
            (1, 0, 9, PROPERTY),
            (1, 11, 4, PROPERTY),
            (2, 0, 9, PROPERTY),
            (2, 11, 3, STRING),
        ]
    );
}

/// The tokens of a fragment change when the primary config changes, also with diagnostics off.
#[tokio::test]
async fn an_edit_of_the_primary_config_refreshes_the_tokens() {
    let mut ctx = context();
    ctx.initialize_with(
        NegotiatedFeatures {
            semantic_tokens_refresh: true,
            ..NegotiatedFeatures::default()
        },
        Some(serde_json::json!({ "enableDiagnostics": false })),
    )
    .await;
    ctx.open_document("conf/model/small.yaml", SMALL.to_string())
        .await;
    ctx.open_document("conf/config.yaml", PRIMARY.to_string())
        .await;
    let (id, _) = ctx.recv_request("workspace/semanticTokens/refresh").await;
    ctx.reply_ok(id).await;

    let uri = ctx.doc_uri("conf/config.yaml");
    ctx.notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier { uri, version: 1 },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: PRIMARY.replace("  _target_: calls.Small\n", "  other: 1\n"),
        }],
    })
    .await;
    let (id, _) = ctx.recv_request("workspace/semanticTokens/refresh").await;
    ctx.reply_ok(id).await;
    assert_eq!(tokens(&mut ctx, "conf/model/small.yaml").await.unwrap(), []);
}
