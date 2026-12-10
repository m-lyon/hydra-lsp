mod common;

use tower_lsp::lsp_types::*;

use crate::common::*;

#[tokio::test]
async fn test_hover_on_class_target() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = std::fs::read_to_string(ctx.workspace.path().join("config.yaml")).unwrap();
    ctx.open_document("config.yaml", content.clone()).await;

    // Find the line with _target_: my_module.DataLoader
    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: my_module.DataLoader"))
        .map(|(idx, _)| idx)
        .unwrap();

    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: target_line as u32,
                    character: 13,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("config.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    if let Some(hover) = res {
        match hover.contents {
            HoverContents::Markup(markup) => {
                insta::assert_snapshot!("hover_on_class", markup.value);
            }
            _ => {
                panic!("Expected Markup hover content but got something else");
            }
        }
    } else {
        panic!("Expected hover response but got None");
    }
}

#[tokio::test]
async fn test_hover_on_function_target() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.create_model
  input_dim: 10
  output_dim: 5
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    // Position should be on line 2 where _target_ is (0-indexed)
    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 13,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    if let Some(hover) = res {
        match hover.contents {
            HoverContents::Markup(markup) => {
                insta::assert_snapshot!("hover_on_function", markup.value);
            }
            _ => {
                panic!("Expected Markup hover content but got something else");
            }
        }
    } else {
        panic!("Expected hover response but got None");
    }
}

#[tokio::test]
async fn test_no_hover_outside_target() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.DataLoader
  batch_size: 32
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    // Try hovering on a parameter line (not _target_)
    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 3,
                    character: 5,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    assert!(res.is_none(), "Should not get hover on non-target line");
}

#[tokio::test]
async fn test_hover_long_function_signature() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.my_long_func
  param1: value1
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 16,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;
    if let Some(hover) = res {
        match hover.contents {
            HoverContents::Markup(markup) => {
                insta::assert_snapshot!("hover_on_long_function", markup.value);
            }
            _ => {
                panic!("Expected Markup hover content but got something else");
            }
        }
    } else {
        panic!("Expected hover response but got None");
    }
}

#[tokio::test]
async fn test_hover_long_class_signature() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.MyReallyReallyLongClassNameToTestLine
  some_parameter: value1
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 16,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;
    if let Some(hover) = res {
        match hover.contents {
            HoverContents::Markup(markup) => {
                insta::assert_snapshot!("hover_on_long_class", markup.value);
            }
            _ => {
                panic!("Expected Markup hover content but got something else");
            }
        }
    } else {
        panic!("Expected hover response but got None");
    }
}

#[tokio::test]
async fn test_hover_on_child_class_inherits_init() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    // Test that hovering on ChildWithoutInit shows parent's __init__ signature
    let content = r#"# @hydra
test:
  _target_: my_module.ChildWithoutInit
  name: "test"
  value: 42
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 16,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    if let Some(hover) = res {
        match hover.contents {
            HoverContents::Markup(markup) => {
                // Should show parent's __init__ signature with name and value params
                insta::assert_snapshot!("hover_on_inherited_init", markup.value);
            }
            _ => {
                panic!("Expected Markup hover content but got something else");
            }
        }
    } else {
        panic!("Expected hover response but got None");
    }
}

#[tokio::test]
async fn test_hover_on_grandchild_class_inherits_init() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    // Test that hovering on GrandchildWithoutInit shows grandparent's __init__ signature
    let content = r#"# @hydra
test:
  _target_: my_module.GrandchildWithoutInit
  name: "test"
  value: 42
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 16,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    if let Some(hover) = res {
        match hover.contents {
            HoverContents::Markup(markup) => {
                // Should show grandparent's __init__ signature with name and value params
                insta::assert_snapshot!("hover_on_grandchild_inherited_init", markup.value);
            }
            _ => {
                panic!("Expected Markup hover content but got something else");
            }
        }
    } else {
        panic!("Expected hover response but got None");
    }
}

/// Two targets on one line each answer for their own value.
#[tokio::test]
async fn test_hover_on_flow_mapping_targets_on_one_line() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test: {loader: {_target_: my_module.DataLoader}, model: {_target_: my_module.create_model}}
"#;
    ctx.open_document("test.yaml", content.to_string()).await;
    let line = content.lines().nth(1).unwrap();

    for (needle, expected) in [
        ("my_module.Data", "DataLoader"),
        ("my_module.create", "create_model"),
    ] {
        let character = (line.find(needle).unwrap() + needle.len()) as u32;
        let res = ctx
            .request::<request::HoverRequest>(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    position: Position { line: 1, character },
                    text_document: TextDocumentIdentifier {
                        uri: ctx.doc_uri("test.yaml"),
                    },
                },
                work_done_progress_params: WorkDoneProgressParams {
                    work_done_token: None,
                },
            })
            .await;

        let Some(Hover {
            contents: HoverContents::Markup(markup),
            ..
        }) = res
        else {
            panic!("expected markup hover on {needle:?}, got {res:?}");
        };
        assert!(
            markup.value.contains(expected),
            "hover on {needle:?} should describe {expected}, got: {}",
            markup.value
        );
    }
}
