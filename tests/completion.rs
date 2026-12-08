mod common;

use tower_lsp::lsp_types::*;

use crate::common::*;

/// The position just after the first `needle` on `line`.
fn after(content: &str, line: u32, needle: &str) -> Position {
    let text = content.lines().nth(line as usize).unwrap();
    let col = text.find(needle).unwrap() + needle.len();
    Position::new(line, col as u32)
}

async fn completion_labels(ctx: &mut TestContext, position: Position) -> Vec<String> {
    let res = ctx
        .request::<request::Completion>(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: None,
        })
        .await;
    match res {
        Some(CompletionResponse::Array(items)) => {
            items.into_iter().map(|item| item.label).collect()
        }
        other => panic!("expected completion items, got {other:?}"),
    }
}

#[tokio::test]
async fn test_completion_convert_value() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.DataLoader
  _convert_: 
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let labels = completion_labels(&mut ctx, after(content, 3, "_convert_: ")).await;
    assert_eq!(labels, ["none", "partial", "all", "object"]);
}

/// Each flag in a flow mapping gets its own values, whichever entry comes
/// first on the line.
#[tokio::test]
async fn test_completion_instantiate_flags_in_flow_mapping() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test: {_target_: my_module.DataLoader, _convert_: all, _partial_: true}
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let labels = completion_labels(&mut ctx, after(content, 1, "_convert_: ")).await;
    assert_eq!(labels, ["none", "partial", "all", "object"]);
    let labels = completion_labels(&mut ctx, after(content, 1, "_partial_: ")).await;
    assert_eq!(labels, ["true", "false"]);
}
