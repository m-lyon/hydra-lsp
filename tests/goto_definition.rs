mod common;
use std::path::Path;
use tower_lsp::lsp_types::*;

use crate::common::*;

fn get_filepath_components(uri: &Url, n: usize) -> String {
    let path = Path::new(uri.path());
    path.iter()
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|s| s.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[tokio::test]
async fn test_goto_definition_class() {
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
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: target_line as u32,
                    character: 23,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("config.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            let file_name = get_filepath_components(&location.uri, 1);
            insta::assert_snapshot!(
                "goto_definition_class",
                format!(
                    "File: {}\nStart Line: {}\nStart Character: {}\nEnd Line: {}\nEnd Character: {}",
                    file_name,
                    location.range.start.line,
                    location.range.start.character,
                    location.range.end.line,
                    location.range.end.character
                )
            );
        }
        _ => panic!("Expected scalar location response"),
    }
}

#[tokio::test]
async fn test_goto_definition_function() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.create_model
  input_dim: 10
  output_dim: 5
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 23,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            let file_name = get_filepath_components(&location.uri, 1);
            insta::assert_snapshot!(
                "goto_definition_function",
                format!(
                    "File: {}\nStart Line: {}\nStart Character: {}\nEnd Line: {}\nEnd Character: {}",
                    file_name,
                    location.range.start.line,
                    location.range.start.character,
                    location.range.end.line,
                    location.range.end.character
                )
            );
        }
        _ => panic!("Expected scalar location response"),
    }
}

#[tokio::test]
async fn test_no_definition_outside_target() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.DataLoader
  batch_size: 32
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    // Try goto definition on a parameter line (not _target_)
    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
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
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    assert!(
        res.is_none(),
        "Should not get definition on non-target line"
    );
}

#[tokio::test]
async fn test_goto_definition_reexport_simple() {
    let mut ctx = TestContext::new(TestWorkspace::Reexport);
    ctx.initialize().await;

    let content = std::fs::read_to_string(ctx.workspace.path().join("config.yaml")).unwrap();
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: mylib.Linear"))
        .map(|(idx, _)| idx)
        .unwrap();

    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: target_line as u32,
                    character: 21,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("config.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            let file_name = get_filepath_components(&location.uri, 3);
            insta::assert_snapshot!(
                "goto_definition_reexport_simple",
                format!(
                    "File: {}\nStart Line: {}\nStart Character: {}\nEnd Line: {}\nEnd Character: {}",
                    file_name,
                    location.range.start.line,
                    location.range.start.character,
                    location.range.end.line,
                    location.range.end.character
                )
            );
        }
        _ => panic!("Expected scalar location response"),
    }
}

#[tokio::test]
async fn test_goto_definition_reexport_alias() {
    let mut ctx = TestContext::new(TestWorkspace::Reexport);
    ctx.initialize().await;

    let content = std::fs::read_to_string(ctx.workspace.path().join("config.yaml")).unwrap();
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: mylib.AliasedClass"))
        .map(|(idx, _)| idx)
        .unwrap();

    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: target_line as u32,
                    character: 21,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("config.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            let file_name = get_filepath_components(&location.uri, 3);
            insta::assert_snapshot!(
                "goto_definition_reexport_alias",
                format!(
                    "File: {}\nStart Line: {}\nStart Character: {}\nEnd Line: {}\nEnd Character: {}",
                    file_name,
                    location.range.start.line,
                    location.range.start.character,
                    location.range.end.line,
                    location.range.end.character
                )
            );
        }
        _ => panic!("Expected scalar location response"),
    }
}

#[tokio::test]
async fn test_goto_definition_reexport_star() {
    let mut ctx = TestContext::new(TestWorkspace::Reexport);
    ctx.initialize().await;

    let content = std::fs::read_to_string(ctx.workspace.path().join("config.yaml")).unwrap();
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: mylib.StarExportedClass"))
        .map(|(idx, _)| idx)
        .unwrap();
    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: target_line as u32,
                    character: 21,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("config.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            let file_name = get_filepath_components(&location.uri, 2);
            insta::assert_snapshot!(
                "goto_definition_reexport_star",
                format!(
                    "File: {}\nStart Line: {}\nStart Character: {}\nEnd Line: {}\nEnd Character: {}",
                    file_name,
                    location.range.start.line,
                    location.range.start.character,
                    location.range.end.line,
                    location.range.end.character
                )
            );
        }
        _ => panic!("Expected scalar location response"),
    }
}

#[tokio::test]
async fn test_goto_definition_module_segment() {
    let mut ctx = TestContext::new(TestWorkspace::Reexport);
    ctx.initialize().await;

    let content = std::fs::read_to_string(ctx.workspace.path().join("config.yaml")).unwrap();
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: mylib.modules.linear.DirectClass"))
        .map(|(idx, _)| idx)
        .unwrap();

    // Cursor inside `modules`: jump to the `mylib.modules` package, not the class.
    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: target_line as u32,
                    character: 22,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("config.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            assert_eq!(
                get_filepath_components(&location.uri, 3),
                "mylib/modules/__init__.py"
            );
            assert_eq!(location.range, Range::default());
        }
        other => panic!("Expected scalar location response, got {other:?}"),
    }
}

#[tokio::test]
async fn test_goto_definition_class_segment() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: class_methods.ModelFactory.from_config
  config: {}
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let uri = ctx.doc_uri("test.yaml");
    let goto = |character: u32| GotoDefinitionParams {
        text_document_position_params: TextDocumentPositionParams {
            position: Position { line: 2, character },
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        },
        work_done_progress_params: WorkDoneProgressParams {
            work_done_token: None,
        },
        partial_result_params: PartialResultParams {
            partial_result_token: None,
        },
    };

    // Cursor inside `ModelFactory`: `class_methods.ModelFactory` is not a
    // module, so jump to the class rather than the `from_config` method.
    let class_res = ctx.request::<request::GotoDefinition>(goto(30)).await;
    let class_location = match class_res {
        Some(GotoDefinitionResponse::Scalar(location)) => location,
        other => panic!("Expected scalar location response, got {other:?}"),
    };
    assert_eq!(
        get_filepath_components(&class_location.uri, 1),
        "class_methods.py"
    );
    // `class ModelFactory:` is on line 7 (1-based).
    assert_eq!(class_location.range.start.line, 6);

    // Cursor on the last segment still resolves the full target (the method).
    let method_res = ctx.request::<request::GotoDefinition>(goto(45)).await;
    match method_res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            assert_eq!(
                get_filepath_components(&location.uri, 1),
                "class_methods.py"
            );
            assert_ne!(location.range.start.line, class_location.range.start.line);
        }
        other => panic!("Expected scalar location response, got {other:?}"),
    }
}

/// Segments of a `_target_` mapping inside `_args_`, block and flow.
#[tokio::test]
async fn test_goto_definition_segment_in_args() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.function_with_params
  _args_:
    - _target_: class_methods.ModelFactory.from_config
    - {_target_: class_methods.ModelFactory.from_config}
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    let uri = ctx.doc_uri("test.yaml");
    // A cursor inside `ModelFactory` on each line.
    for (line, character) in [(4, 32), (5, 33)] {
        let res = ctx
            .request::<request::GotoDefinition>(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    position: Position { line, character },
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                },
                work_done_progress_params: WorkDoneProgressParams {
                    work_done_token: None,
                },
                partial_result_params: PartialResultParams {
                    partial_result_token: None,
                },
            })
            .await;
        match res {
            Some(GotoDefinitionResponse::Scalar(location)) => {
                assert_eq!(
                    get_filepath_components(&location.uri, 1),
                    "class_methods.py"
                );
                // `class ModelFactory:` is on line 7 (1-based).
                assert_eq!(location.range.start.line, 6, "line {line}");
            }
            other => panic!("Expected scalar location on line {line}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn test_goto_definition_module_segment_with_stub() {
    let mut ctx = TestContext::new(TestWorkspace::Reexport);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: mylib.stubbed.Stubbed
  value: 1
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    // Cursor inside `stubbed`: open the `.py` implementation, not the `.pyi`
    // beside it.
    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 20,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            assert_eq!(
                get_filepath_components(&location.uri, 2),
                "mylib/stubbed.py"
            );
            assert_eq!(location.range, Range::default());
        }
        other => panic!("Expected scalar location response, got {other:?}"),
    }
}

#[tokio::test]
async fn test_goto_definition_segment_with_broken_target() {
    let mut ctx = TestContext::new(TestWorkspace::Reexport);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: mylib.modules.linear.DirectClas
  value: 1
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    // `DirectClas` is a typo, but `modules` still resolves on its own.
    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 20,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            assert_eq!(
                get_filepath_components(&location.uri, 3),
                "mylib/modules/__init__.py"
            );
            assert_eq!(location.range, Range::default());
        }
        other => panic!("Expected scalar location response, got {other:?}"),
    }
}

#[tokio::test]
async fn test_goto_definition_function_segment() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
test:
  _target_: my_module.simple_function.build
"#;
    ctx.open_document("test.yaml", content.to_string()).await;

    // Cursor inside `simple_function`: the full target cannot resolve through
    // a function, but the segment itself still lands on it.
    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 25,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("test.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        })
        .await;

    match res {
        Some(GotoDefinitionResponse::Scalar(location)) => {
            assert_eq!(get_filepath_components(&location.uri, 1), "my_module.py");
            // `def simple_function():` is on line 47 (1-based).
            assert_eq!(location.range.start.line, 46);
        }
        other => panic!("Expected scalar location response, got {other:?}"),
    }
}
