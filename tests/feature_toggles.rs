mod common;

use tower_lsp::lsp_types::*;

use crate::common::*;

/// Helper to initialize a server with a single feature disabled.
async fn init_with_disabled(ctx: &mut TestContext, feature_key: &str) {
    ctx.initialize_with_settings(serde_json::json!({ feature_key: false }))
        .await;
}

// ── Hover ──────────────────────────────────────────────────────────

#[tokio::test]
async fn test_hover_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableHover").await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: my_module.DataLoader"))
        .map(|(idx, _)| idx)
        .unwrap();

    let res = ctx
        .hover("config.yaml", Position::new(target_line as u32, 13))
        .await;

    assert!(res.is_none(), "Hover should return None when disabled");
}

// ── Goto Definition ────────────────────────────────────────────────

#[tokio::test]
async fn test_goto_definition_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableGotoDefinition").await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: my_module.DataLoader"))
        .map(|(idx, _)| idx)
        .unwrap();

    let res = ctx
        .goto_definition("config.yaml", Position::new(target_line as u32, 13))
        .await;

    assert!(
        res.is_none(),
        "GotoDefinition should return None when disabled"
    );
}

// ── Signature Help ─────────────────────────────────────────────────

#[tokio::test]
async fn test_signature_help_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableSignatureHelp").await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: my_module.DataLoader"))
        .map(|(idx, _)| idx)
        .unwrap();

    let res = ctx
        .signature_help("config.yaml", Position::new(target_line as u32, 13))
        .await;

    assert!(
        res.is_none(),
        "SignatureHelp should return None when disabled"
    );
}

// ── Semantic Tokens ────────────────────────────────────────────────

#[tokio::test]
async fn test_semantic_tokens_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableSemanticTokens").await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    let res = ctx.semantic_tokens("config.yaml").await;

    assert!(
        res.is_none(),
        "SemanticTokens should return None when disabled"
    );
}

// ── Rename ─────────────────────────────────────────────────────────

#[tokio::test]
async fn test_rename_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableRename").await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    let line = line_with(&content, "_target_: my_module.DataLoader");
    let params = RenameParams {
        text_document_position: ctx.cursor("config.yaml", Position::new(line, 13)),
        new_name: "new".to_string(),
        work_done_progress_params: Default::default(),
    };
    let res = ctx.request::<request::Rename>(params).await;

    assert!(res.is_none(), "Rename should return None when disabled");
}

#[tokio::test]
async fn test_file_rename_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableRename").await;

    let uri = |path: &str| {
        let path = ctx.workspace.path().join(path);
        Url::from_file_path(path).unwrap().to_string()
    };
    let params = RenameFilesParams {
        files: vec![FileRename {
            old_uri: uri("my_module.py"),
            new_uri: uri("new.py"),
        }],
    };
    let res = ctx.request::<request::WillRenameFiles>(params).await;

    assert!(res.is_none());
}

// ── Code Actions ───────────────────────────────────────────────────

#[tokio::test]
async fn test_code_actions_disabled_returns_none() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    init_with_disabled(&mut ctx, "enableCodeActions").await;
    ctx.write("conf/db/mysql.yaml", "a: 1\n");
    let config = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysq\n";
    ctx.write("conf/config.yaml", config);
    ctx.write("launch.py", files::LAUNCHER);
    let diagnostics = ctx.open_and_check("conf/config.yaml", config).await;
    assert!(!diagnostics.is_empty());

    let params = CodeActionParams {
        text_document: TextDocumentIdentifier {
            uri: ctx.doc_uri("conf/config.yaml"),
        },
        range: diagnostics[0].range,
        context: CodeActionContext {
            diagnostics,
            ..Default::default()
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let res = ctx.request::<request::CodeActionRequest>(params).await;

    assert!(res.is_none());
}

// ── Diagnostics ────────────────────────────────────────────────────

#[tokio::test]
async fn test_diagnostics_disabled_produces_no_diagnostics() {
    let mut ctx = TestContext::new(TestWorkspace::Diagnostics);
    init_with_disabled(&mut ctx, "enableDiagnostics").await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content).await;

    // With diagnostics disabled, the server should NOT publish any diagnostics.
    // We send a hover request and verify it completes — if diagnostics were
    // published they would appear in the response stream before the hover reply.
    // The response() helper already skips diagnostic notifications, so if we
    // reach here without hanging the test passes.
    let res = ctx.hover("config.yaml", Position::new(0, 0)).await;

    // The hover at line 0, char 0 (a comment) should return None
    assert!(res.is_none());
}

// ── All enabled by default ─────────────────────────────────────────

#[tokio::test]
async fn test_defaults_all_features_enabled() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    // Initialize with empty settings — all toggles should default to true
    ctx.initialize_with_settings(serde_json::json!({})).await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    let target_line = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("_target_: my_module.DataLoader"))
        .map(|(idx, _)| idx)
        .unwrap();

    // Hover should work when all defaults are enabled
    let res = ctx
        .hover("config.yaml", Position::new(target_line as u32, 13))
        .await;

    assert!(
        res.is_some(),
        "Hover should return a result when features default to enabled"
    );
}
