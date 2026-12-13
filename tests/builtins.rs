//! End-to-end coverage for `_target_` values that name a Python builtin.
//!
//! Hydra instantiates builtins only through the `builtins.` prefix, and the
//! signatures come from the typeshed stubs vendored into the binary rather than
//! from any file in the workspace. Other stdlib targets use the same stubs, with
//! docstrings and locations from the interpreter's own source. These tests exercise that path through the
//! server, against the real stub — see `tests/README.md` for the harness.

mod common;

use tower_lsp::lsp_types::*;

use crate::common::*;

fn extract_code(diagnostic: &Diagnostic) -> String {
    diagnostic
        .code
        .as_ref()
        .map(|c| match c {
            NumberOrString::Number(n) => n.to_string(),
            NumberOrString::String(s) => s.clone(),
        })
        .unwrap_or_else(|| "none".to_string())
}

/// Open `content` as `name` and return the published diagnostics.
async fn diagnostics_for(name: &str, content: &str) -> Vec<Diagnostic> {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;
    ctx.open_document(name, content.to_string()).await;
    ctx.recv::<PublishDiagnosticsParams>().await.diagnostics
}

/// Render diagnostics as `code: message`, for readable assertion failures.
fn summarize(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|d| format!("{}: {}", extract_code(d), d.message))
        .collect()
}

/// Hover markdown for the `_target_` on `line` of `content`.
async fn hover_for(name: &str, content: &str, line: u32) -> String {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;
    ctx.open_document(name, content.to_string()).await;

    let res = ctx
        .request::<request::HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line,
                    character: 13,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri(name),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    match res.expect("expected a hover response").contents {
        HoverContents::Markup(markup) => markup.value,
        other => panic!("expected markup hover content, got {other:?}"),
    }
}

#[tokio::test]
async fn test_builtin_function_resolves_without_diagnostics() {
    let content = r#"# @hydra
length:
  _target_: builtins.len
  _args_: [[1, 2, 3]]
"#;
    let diagnostics = diagnostics_for("builtin_len.yaml", content).await;
    assert!(
        diagnostics.is_empty(),
        "builtins.len with _args_ should be clean, got: {:?}",
        summarize(&diagnostics)
    );
}

#[tokio::test]
async fn test_builtin_hover_shows_signature_and_docstring() {
    let content = r#"# @hydra
length:
  _target_: builtins.len
  _args_: [[1, 2, 3]]
"#;
    let hover = hover_for("builtin_len_hover.yaml", content, 2).await;

    // The `/` marker is what tells the reader `obj` cannot be passed by name.
    assert!(
        hover.contains("def len(obj: Sized, /) -> int"),
        "hover should show the positional-only signature, got:\n{hover}"
    );
    assert!(
        hover.contains("Return the number of items in a container"),
        "hover should show the typeshed docstring, got:\n{hover}"
    );
}

/// Every builtin named in the issue's acceptance criteria. `dict`, `list`,
/// `set`, `int`, `str`, `range`, `open` and `sorted` are all either overloaded
/// or constructed through `__new__`, so any of them would produce a false
/// `unknown-argument` or `missing-argument` without that handling.
#[tokio::test]
async fn test_common_builtins_resolve_without_false_argument_errors() {
    let content = r#"# @hydra
a:
  _target_: builtins.dict
b:
  _target_: builtins.list
c:
  _target_: builtins.set
d:
  _target_: builtins.tuple
e:
  _target_: builtins.int
f:
  _target_: builtins.str
g:
  _target_: builtins.range
h:
  _target_: builtins.open
i:
  _target_: builtins.sorted
"#;
    let diagnostics = diagnostics_for("builtin_types.yaml", content).await;
    assert!(
        diagnostics.is_empty(),
        "no builtin should report a diagnostic, got: {:?}",
        summarize(&diagnostics)
    );
}

#[tokio::test]
async fn test_keyword_argument_for_positional_only_parameter_is_reported() {
    let content = r#"# @hydra
length:
  _target_: builtins.len
  obj: [1, 2, 3]
"#;
    let diagnostics = diagnostics_for("builtin_posonly.yaml", content).await;

    let positional_only: Vec<_> = diagnostics
        .iter()
        .filter(|d| extract_code(d) == "positional-only-parameter")
        .collect();

    assert_eq!(
        positional_only.len(),
        1,
        "expected one positional-only diagnostic, got: {:?}",
        summarize(&diagnostics)
    );
    let message = &positional_only[0].message;
    assert!(
        message.contains("'obj'") && message.contains("_args_"),
        "diagnostic should name the parameter and point at _args_, got: {message}"
    );
    // `obj` is a real parameter, so it must not also be reported as unknown.
    assert!(
        !diagnostics
            .iter()
            .any(|d| extract_code(d) == "unknown-argument"),
        "positional-only should not also be unknown, got: {:?}",
        summarize(&diagnostics)
    );
}

#[tokio::test]
async fn test_missing_positional_only_argument_points_at_args() {
    let content = r#"# @hydra
length:
  _target_: builtins.len
"#;
    let diagnostics = diagnostics_for("builtin_missing.yaml", content).await;

    let missing: Vec<_> = diagnostics
        .iter()
        .filter(|d| extract_code(d) == "missing-argument")
        .collect();

    assert_eq!(
        missing.len(),
        1,
        "expected one missing-argument diagnostic, got: {:?}",
        summarize(&diagnostics)
    );
    assert!(
        missing[0].message.contains("_args_"),
        "a positional-only parameter cannot be supplied by name, so the message \
         should point at _args_, got: {}",
        missing[0].message
    );
}

#[tokio::test]
async fn test_bare_builtin_name_suggests_the_prefixed_form() {
    let content = r#"# @hydra
length:
  _target_: len
"#;
    let diagnostics = diagnostics_for("bare_builtin.yaml", content).await;

    let invalid: Vec<_> = diagnostics
        .iter()
        .filter(|d| extract_code(d) == "invalid-hydra-parameter")
        .collect();

    assert_eq!(
        invalid.len(),
        1,
        "expected one invalid-hydra-parameter diagnostic, got: {:?}",
        summarize(&diagnostics)
    );
    assert!(
        invalid[0].message.contains("builtins.len"),
        "the message should name the form Hydra accepts, got: {}",
        invalid[0].message
    );
}

#[tokio::test]
async fn test_bare_non_builtin_name_keeps_the_generic_hint() {
    let content = r#"# @hydra
thing:
  _target_: NotABuiltin
"#;
    let diagnostics = diagnostics_for("bare_name.yaml", content).await;

    let invalid: Vec<_> = diagnostics
        .iter()
        .filter(|d| extract_code(d) == "invalid-hydra-parameter")
        .collect();

    assert_eq!(invalid.len(), 1, "got: {:?}", summarize(&diagnostics));
    assert!(
        invalid[0].message.contains("module.path.SymbolName"),
        "got: {}",
        invalid[0].message
    );
}

/// Stdlib modules resolve from their stubs, so a valid stdlib target gets
/// no `unresolved-import`, with or without an interpreter.
#[tokio::test]
async fn test_stdlib_target_resolves() {
    let content = r#"# @hydra
ordered:
  _target_: collections.OrderedDict
"#;
    let diagnostics = diagnostics_for("stdlib_target.yaml", content).await;
    assert!(
        diagnostics.is_empty(),
        "collections.OrderedDict should resolve, got: {:?}",
        summarize(&diagnostics)
    );
}

/// Hover on a stdlib target with an interpreter shows the class docstring.
/// The `OrderedDict` stub has the same docstring as the source, so this does
/// not show which of the two hover took.
#[tokio::test]
#[ignore = "Requires Python in PATH"]
async fn test_stdlib_hover_shows_the_docstring() {
    let content = r#"# @hydra
ordered:
  _target_: collections.OrderedDict
"#;

    let hover = hover_for("stdlib_target_hover.yaml", content, 2).await;
    assert!(
        hover.contains("Dictionary that remembers insertion order"),
        "hover should show the OrderedDict docstring, got:\n{hover}"
    );
}

/// Go-to-definition on a stdlib target opens the interpreter's `.py`, not the
/// vendored stub, which has no file on disk.
#[tokio::test]
#[ignore = "Requires Python in PATH"]
async fn test_goto_definition_on_stdlib_target_opens_its_source() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;
    let content = r#"# @hydra
dump:
  _target_: json.dumps
"#;
    ctx.open_document("stdlib_goto.yaml", content.to_string())
        .await;

    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 18,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("stdlib_goto.yaml"),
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

    let Some(GotoDefinitionResponse::Scalar(location)) = res else {
        panic!("expected one location, got {res:?}");
    };
    assert!(
        location.uri.path().ends_with("json/__init__.py"),
        "got {}",
        location.uri
    );
}

/// The stub declares names no `import builtins` can reach: the typevars and
/// protocol classes its own annotations are written in, and `@type_check_only`
/// placeholders such as `function`. Resolving them would green-light a config
/// that fails with `AttributeError` the moment Hydra instantiates it.
#[tokio::test]
async fn test_stub_internal_names_are_not_valid_targets() {
    let content = r#"# @hydra
a:
  _target_: builtins.function
b:
  _target_: builtins._SupportsRound1
c:
  _target_: builtins._T
"#;
    let diagnostics = diagnostics_for("stub_internal.yaml", content).await;

    assert_eq!(
        diagnostics.len(),
        3,
        "each stub-only name should be reported, got: {:?}",
        summarize(&diagnostics)
    );
    assert!(
        diagnostics.iter().all(|d| d.message.contains("not found")),
        "got: {:?}",
        summarize(&diagnostics)
    );
}

#[tokio::test]
async fn test_bare_stub_internal_name_keeps_the_generic_hint() {
    let content = r#"# @hydra
thing:
  _target_: function
"#;
    let diagnostics = diagnostics_for("bare_stub_internal.yaml", content).await;

    let invalid: Vec<_> = diagnostics
        .iter()
        .filter(|d| extract_code(d) == "invalid-hydra-parameter")
        .collect();
    assert_eq!(invalid.len(), 1, "got: {:?}", summarize(&diagnostics));
    assert!(
        invalid[0].message.contains("module.path.SymbolName"),
        "`builtins.function` does not exist, so it must not be suggested, got: {}",
        invalid[0].message
    );
}

/// A diagnostic that points at a parameter must be silenceable from that
/// parameter's own line, which is where a user will put the comment.
#[tokio::test]
async fn test_inline_comment_silences_the_positional_only_diagnostic() {
    let content = r#"# @hydra
length:
  _target_: builtins.len
  obj: [1, 2, 3] # hydrust: ignore[positional-only-parameter]
"#;
    let diagnostics = diagnostics_for("builtin_posonly_ignored.yaml", content).await;
    assert!(
        !diagnostics
            .iter()
            .any(|d| extract_code(d) == "positional-only-parameter"),
        "got: {:?}",
        summarize(&diagnostics)
    );
}

#[tokio::test]
async fn test_suppression_comment_still_silences_a_builtin_diagnostic() {
    let content = r#"# @hydra
length:
  _target_: builtins.len # hydrust: ignore[missing-argument]
"#;
    let diagnostics = diagnostics_for("builtin_suppressed.yaml", content).await;
    assert!(
        diagnostics.is_empty(),
        "the ignore comment should suppress the diagnostic, got: {:?}",
        summarize(&diagnostics)
    );
}

/// Signature help must show the same `/` marker hover does: without it the
/// label reads as an invitation to write `obj:`, which the positional-only
/// diagnostic then rejects.
#[tokio::test]
async fn test_signature_help_marks_positional_only_parameters() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
length:
  _target_: builtins.len
  _args_: [1]
"#;
    ctx.open_document("builtin_sig.yaml", content.to_string())
        .await;

    let res = ctx
        .request::<request::SignatureHelpRequest>(SignatureHelpParams {
            context: None,
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 3,
                    character: 12,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("builtin_sig.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    let sig_help = res.expect("expected signature help");
    let label = &sig_help.signatures[0].label;
    assert!(
        label.contains("obj: Sized, /"),
        "signature help should mark `obj` positional-only, got: {label}"
    );
    // The marker goes into the label only; the parameter list and the active
    // index still count real parameters.
    assert_eq!(
        sig_help.signatures[0].parameters.as_ref().map(|p| p.len()),
        Some(1)
    );
    assert_eq!(sig_help.active_parameter, Some(0));
}

#[tokio::test]
async fn test_signature_help_lists_overloads() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
handle:
  _target_: builtins.open
  file: data.txt
"#;
    ctx.open_document("builtin_open_sig.yaml", content.to_string())
        .await;

    let res = ctx
        .request::<request::SignatureHelpRequest>(SignatureHelpParams {
            context: None,
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 3,
                    character: 5,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("builtin_open_sig.yaml"),
                },
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
        })
        .await;

    let sig_help = res.expect("expected signature help");
    assert!(
        sig_help.signatures.len() > 1,
        "every overload of `open` should be listed, got {:?}",
        sig_help.signatures
    );
    assert!(
        sig_help
            .signatures
            .iter()
            .all(|sig| sig.label.starts_with("open(file: ")),
        "got: {:?}",
        sig_help.signatures
    );
    // Only the text-mode overload leaves `mode` optional, so it is the one a
    // bare `file` matches.
    assert_eq!(sig_help.active_signature, Some(0));
}

/// `builtins` has no source, and its vendored stub has no file on disk, so
/// go-to-definition opens a copy of the stub written to the cache directory,
/// as ty does.
#[tokio::test]
async fn test_goto_definition_into_a_vendored_stub_opens_a_cached_copy() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize().await;

    let content = r#"# @hydra
length:
  _target_: builtins.len
  _args_: [[1, 2, 3]]
"#;
    ctx.open_document("builtin_goto.yaml", content.to_string())
        .await;

    let res = ctx
        .request::<request::GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                position: Position {
                    line: 2,
                    character: 22,
                },
                text_document: TextDocumentIdentifier {
                    uri: ctx.doc_uri("builtin_goto.yaml"),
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

    let Some(GotoDefinitionResponse::Scalar(location)) = res else {
        panic!("expected one location, got {res:?}");
    };
    let path = location.uri.to_file_path().expect("a file URI");
    assert!(
        path.ends_with("stdlib/builtins.pyi"),
        "got {}",
        path.display()
    );
    let stub = std::fs::read_to_string(&path).expect("the cached stub exists");
    let line = stub
        .lines()
        .nth(location.range.start.line as usize)
        .expect("the range is inside the stub");
    assert!(line.contains("def len("), "got: {line}");
}

#[tokio::test]
async fn test_module_level_function_wins_over_same_named_method() {
    // `float.hex` and `str.format` are declared earlier in `builtins.pyi` than
    // the module-level functions of the same name; the module-level one must win.
    let content = r#"# @hydra
a:
  _target_: builtins.hex
  _args_: [255]
b:
  _target_: builtins.format
  _args_: ["x"]
"#;
    let diagnostics = diagnostics_for("builtin_shadowed.yaml", content).await;
    assert!(
        diagnostics.is_empty(),
        "module-level hex/format should be clean, got: {:?}",
        summarize(&diagnostics)
    );

    let hover = hover_for("builtin_hex_hover.yaml", content, 2).await;
    // The parameter's name depends on the Python version, so match its type.
    assert!(
        hover.contains("SupportsIndex, /) -> str") && !hover.contains("self"),
        "hover should show the module-level hex signature, got: {hover}"
    );
}
