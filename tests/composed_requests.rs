//! End-to-end tests for hover, signature help and semantic tokens in a runtime context.

mod common;

use std::time::Duration;

use hydrust::NegotiatedFeatures;
use tower_lsp::lsp_types::*;

use crate::common::files::LAUNCHER;
use crate::common::*;

const PRIMARY: &str = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - model: small\n  - _self_\nmodel:\n  _target_: calls.Small\n";

const SMALL: &str = "width: 3\nnames: [a, 1]\n";

/// A workspace with a fragment, `conf/model/small.yaml`, whose `_target_` is in the primary
/// config.
fn context() -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    ctx.write("calls.py",
        "class Small:\n    def __init__(self, width: int, names: list):\n        \"\"\"Make it.\n\n        Args:\n            width: How wide it is.\n        \"\"\"\n\n\nclass Large:\n    def __init__(self, depth: int, width: int):\n        pass\n",
    );
    ctx.write("launch.py", LAUNCHER);
    ctx.write("conf/config.yaml", PRIMARY);
    ctx.write("conf/model/small.yaml", SMALL);
    ctx
}

async fn hover(ctx: &mut TestContext, path: &str, line: u32, character: u32) -> Option<String> {
    ctx.hover_text(path, Position::new(line, character)).await
}

/// The hover text on the parameter `label`, whose `_target_` is on the line `line` of
/// `conf/config.yaml`.
fn parameter(ctx: &TestContext, label: &str, line: u32) -> String {
    let url = ctx.doc_uri("conf/config.yaml");
    format!(
        "```python\n(parameter) {label}\n```\n\n`_target_` from [conf/config.yaml:{line}]({url}#L{line})"
    )
}

/// Each signature as `label [active parameter] documentation`.
async fn signatures(
    ctx: &mut TestContext,
    path: &str,
    line: u32,
    character: u32,
) -> Option<Vec<String>> {
    let help = ctx
        .signature_help(path, Position::new(line, character))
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
    let result = ctx.semantic_tokens(path).await?;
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
    ctx.open_document("conf/model/small.yaml", SMALL).await;
    // No open document gives a launch that loads the fragment. Only the tokens need one.
    assert_eq!(tokens(&mut ctx, "conf/model/small.yaml").await, None);

    ctx.open_document("conf/config.yaml", PRIMARY).await;

    let width = parameter(&ctx, "width: int", 6).replace("```\n\n", "```\nHow wide it is.\n\n");
    for character in [2, 7] {
        let hovered = hover(&mut ctx, "conf/model/small.yaml", 0, character).await;
        assert_eq!(hovered.as_ref(), Some(&width));
    }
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
        "\n# hydrust: run[--main launch:main -cp . -cn config model._target_=calls.Large]\ndefaults",
    ) + "  names: []\n";
    ctx.open_document("conf/config.yaml", primary).await;
    ctx.open_document("conf/model/small.yaml", SMALL).await;

    let small = parameter(&ctx, "width: int", 7).replace("```\n\n", "```\nHow wide it is.\n\n");
    assert_eq!(
        hover(&mut ctx, "conf/model/small.yaml", 0, 2)
            .await
            .unwrap(),
        format!(
            "Runtime context: `config`\n\n{small}\n\n---\n\nRuntime context: `config model._target_=calls.Large`\n\n```python\n(parameter) width: int\n```\n\n`_target_` from the override `model._target_=calls.Large`"
        )
    );
    let fragment = ctx.doc_uri("conf/model/small.yaml");
    // `Large` has no `names`. The second context replaces the `_target_` beside it.
    assert_eq!(
        hover(&mut ctx, "conf/config.yaml", 7, 4).await.unwrap(),
        format!(
            "Runtime context: `config`\n\n```python\n(parameter) names: list\n```\n\n---\n\nRuntime context: `config model._target_=calls.Large`\n\nThe `_target_` does not take this argument\n\n---\n\nReplaces `[a, 1]` from [conf/model/small.yaml:2]({fragment}#L2)"
        )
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
    let hovered = hover(&mut ctx, "conf/config.yaml", 6, 20).await.unwrap();
    assert!(hovered.starts_with("```python\nclass Small:"), "{hovered}");
    assert!(!hovered.contains("Large"), "{hovered}");
}

#[tokio::test]
async fn contexts_that_agree_on_an_argument_are_not_named() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = PRIMARY.replace(
        "\ndefaults",
        "\n# hydrust: run[--main launch:main -cp . -cn config +seed=1]\ndefaults",
    );
    ctx.open_document("conf/config.yaml", primary).await;
    ctx.open_document("conf/model/small.yaml", SMALL).await;
    assert_eq!(
        hover(&mut ctx, "conf/model/small.yaml", 1, 2).await,
        Some(parameter(&ctx, "names: list", 7))
    );
}

#[tokio::test]
async fn an_overload_is_chosen_from_the_merged_arguments() {
    let mut ctx = context();
    ctx.write("pair.py",
        "from typing import overload\n\n@overload\ndef f(a: int) -> int: ...\n@overload\ndef f(a: int, b: str) -> str: ...\ndef f(a, b=None): ...\n",
    );
    ctx.write("conf/model/small.yaml", "b: x\n");
    ctx.initialize().await;
    let alone = "defaults:\n  - model: small\n  - _self_\nmodel:\n  _target_: pair.f\n  a: 1\n";
    ctx.open_document("conf/config.yaml", alone).await;
    let hovered = hover(&mut ctx, "conf/config.yaml", 4, 14).await.unwrap();
    assert!(!hovered.contains("b: str"), "{hovered}");

    let launched = format!("# hydrust: run[--main launch:main -cp . -cn config]\n{alone}");
    ctx.open_document("conf/config.yaml", launched).await;
    let hovered = hover(&mut ctx, "conf/config.yaml", 5, 14).await.unwrap();
    assert!(hovered.contains("b: str"), "{hovered}");
    assert!(!hovered.contains("-> int"), "{hovered}");

    let disagreeing = format!(
        "# hydrust: run[--main launch:main -cp . -cn config]\n# hydrust: run[--main launch:main -cp . -cn config ~model.b]\n{alone}"
    );
    ctx.open_document("conf/config.yaml", disagreeing).await;
    let hovered = hover(&mut ctx, "conf/config.yaml", 6, 14).await.unwrap();
    let (first, second) = hovered.split_once("\n\n---\n\n").unwrap();
    assert!(first.starts_with("Runtime context: `config`\n"), "{first}");
    assert!(first.contains("-> str"), "{first}");
    assert!(
        second.starts_with("Runtime context: `config ~model.b`\n"),
        "{second}"
    );
    assert!(second.contains("-> int"), "{second}");
}

#[tokio::test]
async fn a_file_loaded_at_two_packages_names_both() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - model@first: small\n  - model@second: small\n  - _self_\nfirst:\n  _target_: calls.Small\nsecond:\n  _target_: calls.Large\n";
    ctx.open_document("conf/config.yaml", primary).await;
    ctx.open_document("conf/model/small.yaml", SMALL).await;

    let hovered = hover(&mut ctx, "conf/model/small.yaml", 0, 2)
        .await
        .unwrap();
    let (first, second) = hovered.split_once("\n\n---\n\n").unwrap();
    assert!(
        first.starts_with("Runtime context: `config` at `first`\n"),
        "{first}"
    );
    assert!(first.contains("[conf/config.yaml:7]"), "{first}");
    assert!(
        second.starts_with("Runtime context: `config` at `second`\n"),
        "{second}"
    );
    assert!(second.contains("[conf/config.yaml:9]"), "{second}");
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
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    let fragment = "_args_: [3, [a]]\n_partial_: true\n_convert_: all\n";
    ctx.open_document("conf/model/small.yaml", fragment).await;

    for (character, active) in [(9, 0), (12, 1)] {
        assert_eq!(
            signatures(&mut ctx, "conf/model/small.yaml", 0, character)
                .await
                .unwrap(),
            [format!("Small(width: int, names: list) [{active}]")]
        );
    }
    let names = parameter(&ctx, "names: list", 6);
    for (character, expected) in [(12, Some(names)), (10, None)] {
        assert_eq!(
            hover(&mut ctx, "conf/model/small.yaml", 0, character).await,
            expected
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

#[tokio::test]
async fn an_alias_adds_no_tokens_at_its_anchor() {
    let mut ctx = context();
    ctx.initialize().await;
    let primary = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - model: small\n  - _self_\nmodel:\n  enc:\n    _target_: calls.Small\n  dec:\n    _target_: calls.Small\n";
    ctx.open_document("conf/config.yaml", primary).await;
    let fragment = "enc: &m\n  width: 3\n  names: &n [a]\n  other: *n\ndec: *m\n";
    ctx.open_document("conf/model/small.yaml", fragment).await;

    assert_eq!(
        tokens(&mut ctx, "conf/model/small.yaml").await.unwrap(),
        [
            (1, 2, 5, PARAMETER),
            (1, 9, 1, NUMBER),
            (2, 2, 5, PARAMETER),
            (2, 13, 1, STRING),
            (3, 2, 5, PARAMETER),
        ]
    );
}

#[tokio::test]
async fn the_defaults_list_of_a_fragment_is_not_an_argument() {
    let mut ctx = context();
    ctx.write("conf/model/base.yaml", "names: []\n");
    ctx.initialize().await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    let fragment = "defaults: [base]\nwidth: 3\n";
    ctx.open_document("conf/model/small.yaml", fragment).await;

    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 0, 3).await,
        None
    );
    assert_eq!(
        signatures(&mut ctx, "conf/model/small.yaml", 1, 3)
            .await
            .unwrap(),
        ["Small(width: int, names: list) [0]"]
    );
    assert_eq!(
        tokens(&mut ctx, "conf/model/small.yaml").await.unwrap(),
        [(1, 0, 5, PARAMETER), (1, 7, 1, NUMBER)]
    );
}

/// Wait for a tokens refresh, and answer each one until no more arrive. The server sends the
/// next message only after the answer.
async fn answer_refreshes(ctx: &mut TestContext) {
    let mut wait = Duration::from_secs(10);
    let mut answered = 0;
    while let Ok((id, _)) =
        tokio::time::timeout(wait, ctx.recv_request("workspace/semanticTokens/refresh")).await
    {
        ctx.reply_ok(id).await;
        answered += 1;
        wait = Duration::from_millis(500);
    }
    assert!(answered > 0, "no tokens refresh");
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
    ctx.open_document("conf/model/small.yaml", SMALL).await;
    ctx.open_document("conf/config.yaml", PRIMARY).await;
    answer_refreshes(&mut ctx).await;

    let without_target = PRIMARY.replace("  _target_: calls.Small\n", "  other: 1\n");
    let without_fragment = without_target.replace("  - model: small\n", "");
    for (version, text, expected) in [
        (1, without_target, Some(vec![])),
        (2, without_fragment, None),
    ] {
        ctx.change_document("conf/config.yaml", version, text).await;
        answer_refreshes(&mut ctx).await;
        assert_eq!(tokens(&mut ctx, "conf/model/small.yaml").await, expected);
    }
}
