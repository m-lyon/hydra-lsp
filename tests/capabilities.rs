//! Tests for the `experimental.hydrust` block the server advertises at
//! initialize. The shape is a contract with the VS Code client, which uses it
//! to warn about settings a given server build would silently ignore, and to
//! set context keys for the features that are live on this connection.

mod common;

use hydrust::{DiagnosticRule, HydrustCapabilities, NegotiatedFeatures};

use crate::common::*;

/// A client that asked for everything the server can offer.
fn all_negotiated() -> NegotiatedFeatures {
    NegotiatedFeatures {
        pull_diagnostics: true,
        watched_files: true,
        diagnostic_refresh: true,
        semantic_tokens_refresh: true,
    }
}

/// Pull the `hydrust` block out of an `InitializeResult`.
fn hydrust_block(result: &tower_lsp::lsp_types::InitializeResult) -> serde_json::Value {
    result
        .capabilities
        .experimental
        .as_ref()
        .expect("server should advertise experimental capabilities")
        .get("hydrust")
        .expect("experimental capabilities should carry a 'hydrust' block")
        .clone()
}

#[test]
fn test_capability_block_shape_with_all_features() {
    let value = serde_json::to_value(HydrustCapabilities::new(all_negotiated())).unwrap();

    assert_eq!(
        value,
        serde_json::json!({
            "protocolVersion": 1,
            "supportedSettings": [
                "pythonInterpreter",
                "disabledRules",
                "rules",
                "numThreads",
                "defaultConvert",
                "defaultRecursive",
                "enableHover",
                "enableCompletion",
                "enableSignatureHelp",
                "enableGotoDefinition",
                "enableSemanticTokens",
                "enableDiagnostics",
                "enableRename",
                "enableReferences",
                "enableCodeActions",
                "enableConfigStore"
            ],
            "supportedRules": [
                "missing-argument",
                "unknown-argument",
                "unresolved-reference",
                "unresolved-import",
                "invalid-hydra-parameter",
                "parameter-already-assigned",
                "too-many-positional-arguments",
                "positional-only-parameter",
                "yaml-syntax-error",
                "invalid-argument-type",
                "missing-value",
                "kwargs-argument",
                "unresolved-default",
                "invalid-runtime-context",
                "unsupported-override",
                "no-runtime-context",
                "conflicting-fragment",
                "missing-default",
                "incomplete-runtime-context",
                "not-statically-known",
                "unresolved-interpolation",
                "unsupported-resolver",
            ],
            "features": [
                "pullDiagnostics",
                "watchedFiles",
                "diagnosticRefresh",
                "semanticTokensRefresh",
                "composedConfig"
            ]
        })
    );
}

/// A client that asked for none of the optional behaviours only gets the one that
/// needs nothing from the client.
#[test]
fn test_capability_block_shape_with_no_negotiated_features() {
    let value =
        serde_json::to_value(HydrustCapabilities::new(NegotiatedFeatures::default())).unwrap();

    assert_eq!(value["features"], serde_json::json!(["composedConfig"]));

    // The rest of the block does not depend on negotiation.
    assert_eq!(value["protocolVersion"], 1);
    assert_eq!(value["supportedSettings"].as_array().unwrap().len(), 16);
    assert_eq!(
        value["supportedRules"].as_array().unwrap().len(),
        DiagnosticRule::all().len()
    );
}

/// Partial negotiation: each name is gated on its own flag.
#[test]
fn test_capability_block_shape_with_some_features() {
    let value = serde_json::to_value(HydrustCapabilities::new(NegotiatedFeatures {
        pull_diagnostics: true,
        watched_files: false,
        diagnostic_refresh: false,
        semantic_tokens_refresh: false,
    }))
    .unwrap();
    assert_eq!(
        value["features"],
        serde_json::json!(["pullDiagnostics", "composedConfig"])
    );

    let value = serde_json::to_value(HydrustCapabilities::new(NegotiatedFeatures {
        pull_diagnostics: false,
        watched_files: true,
        diagnostic_refresh: true,
        semantic_tokens_refresh: false,
    }))
    .unwrap();
    assert_eq!(
        value["features"],
        serde_json::json!(["watchedFiles", "diagnosticRefresh", "composedConfig"])
    );

    let value = serde_json::to_value(HydrustCapabilities::new(NegotiatedFeatures {
        semantic_tokens_refresh: true,
        ..NegotiatedFeatures::default()
    }))
    .unwrap();
    assert_eq!(
        value["features"],
        serde_json::json!(["semanticTokensRefresh", "composedConfig"])
    );
}

#[test]
fn test_supported_rules_round_trip() {
    let caps = HydrustCapabilities::new(all_negotiated());

    for code in caps.supported_rules {
        let rule = DiagnosticRule::from_code(code)
            .unwrap_or_else(|| panic!("advertised rule '{code}' is not a known rule"));
        assert_eq!(rule.as_code(), *code);
    }

    // Every rule is advertised, not just the ones that happen to be listed.
    assert_eq!(caps.supported_rules.len(), DiagnosticRule::all().len());
}

/// The setting keys we advertise must be the ones `initialize` actually reads.
/// This catches a key being added to the parsing code without being added here.
#[test]
fn test_supported_settings_are_read_by_the_server() {
    let caps = HydrustCapabilities::new(all_negotiated());
    for key in [
        "pythonInterpreter",
        "disabledRules",
        "rules",
        "numThreads",
        "defaultConvert",
        "defaultRecursive",
        "enableHover",
        "enableCompletion",
        "enableSignatureHelp",
        "enableGotoDefinition",
        "enableSemanticTokens",
        "enableDiagnostics",
        "enableReferences",
        "enableCodeActions",
        "enableConfigStore",
    ] {
        assert!(
            caps.supported_settings.contains(&key),
            "setting '{key}' is read by the server but not advertised"
        );
    }
    assert_eq!(caps.supported_settings.len(), 16);
}

#[tokio::test]
async fn test_initialize_advertises_negotiated_features() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    // Every optional client capability advertised.
    let result = ctx.initialize_with_capabilities(all_negotiated()).await;

    let hydrust = hydrust_block(&result);
    assert_eq!(
        hydrust,
        serde_json::to_value(HydrustCapabilities::new(all_negotiated())).unwrap()
    );
    assert_eq!(hydrust["protocolVersion"], 1);
}

#[tokio::test]
async fn test_initialize_advertises_no_negotiated_features_for_a_bare_client() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    // A client advertising none of the optional capabilities.
    let result = ctx
        .initialize_with_capabilities(NegotiatedFeatures::default())
        .await;

    let hydrust = hydrust_block(&result);
    assert_eq!(hydrust["features"], serde_json::json!(["composedConfig"]));
    // The settings and rules lists are unaffected by negotiation.
    assert_eq!(hydrust["supportedSettings"].as_array().unwrap().len(), 16);
    assert_eq!(
        hydrust["supportedRules"].as_array().unwrap().len(),
        DiagnosticRule::all().len()
    );
}

#[tokio::test]
async fn test_initialize_advertises_partial_features() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    // Pull diagnostics only: no watchers, and no way to ask for a re-pull.
    let result = ctx
        .initialize_with_capabilities(NegotiatedFeatures {
            pull_diagnostics: true,
            ..NegotiatedFeatures::default()
        })
        .await;

    assert_eq!(
        hydrust_block(&result)["features"],
        serde_json::json!(["pullDiagnostics", "composedConfig"])
    );
}

/// The features advertised to a client that supports everything, when the
/// user sets `settings`.
async fn features_with_settings(settings: serde_json::Value) -> serde_json::Value {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    let result = ctx.initialize_with(all_negotiated(), Some(settings)).await;
    hydrust_block(&result)["features"].clone()
}

/// A refresh name is not advertised when the user switched off the feature it
/// refreshes, because the server would never send that refresh.
#[tokio::test]
async fn test_refresh_features_are_gated_on_their_toggles() {
    assert_eq!(
        features_with_settings(serde_json::json!({ "enableSemanticTokens": false })).await,
        serde_json::json!([
            "pullDiagnostics",
            "watchedFiles",
            "diagnosticRefresh",
            "composedConfig"
        ])
    );
    assert_eq!(
        features_with_settings(serde_json::json!({ "enableDiagnostics": false })).await,
        serde_json::json!([
            "pullDiagnostics",
            "watchedFiles",
            "semanticTokensRefresh",
            "composedConfig"
        ])
    );
    assert_eq!(
        features_with_settings(serde_json::json!({ "enableHover": false })).await,
        serde_json::to_value(HydrustCapabilities::new(all_negotiated())).unwrap()["features"],
        "a toggle that no refresh depends on changes nothing"
    );
}

/// Change `my_module.py` on disk, tell the server, then request tokens. Return
/// whether `workspace/semanticTokens/refresh` arrived before the server began
/// that request. The outbox sends in order, so a refresh queued by the
/// watched-files handler arrives before the request's own log message. The
/// outbox then waits for the client's reply, so stop reading at the refresh.
async fn watched_py_change_sends_tokens_refresh(semantic_tokens_refresh: bool) -> bool {
    use tower_lsp::lsp_types::request::SemanticTokensFullRequest;
    use tower_lsp::lsp_types::*;

    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.initialize_with_capabilities(NegotiatedFeatures {
        semantic_tokens_refresh,
        ..NegotiatedFeatures::default()
    })
    .await;
    ctx.open_document(
        "config.yaml",
        "# @hydra\nmodel:\n  _target_: my_module.DataLoader\n",
    )
    .await;

    std::fs::write(
        ctx.workspace.path().join("my_module.py"),
        "def DataLoader():\n    pass\n",
    )
    .unwrap();
    ctx.notify_watched("my_module.py", FileChangeType::CHANGED)
        .await;

    let request =
        tower_lsp::jsonrpc::Request::build(<SemanticTokensFullRequest as request::Request>::METHOD)
            .id(9999)
            .params(
                serde_json::to_value(SemanticTokensParams {
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    text_document: TextDocumentIdentifier {
                        uri: ctx.doc_uri("config.yaml"),
                    },
                })
                .unwrap(),
            )
            .finish();
    ctx.send(&request).await;
    let is_refresh =
        |message: &serde_json::Value| message["method"] == "workspace/semanticTokens/refresh";
    let seen = ctx
        .recv_until(|message| {
            is_refresh(message)
                || message["params"]["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("Generating semantic tokens"))
        })
        .await;
    seen.last().is_some_and(is_refresh)
}

#[tokio::test]
async fn test_watched_py_change_refreshes_tokens_with_refresh_support() {
    assert!(watched_py_change_sends_tokens_refresh(true).await);
}

#[tokio::test]
async fn test_watched_py_change_sends_no_tokens_refresh_without_refresh_support() {
    assert!(!watched_py_change_sends_tokens_refresh(false).await);
}
