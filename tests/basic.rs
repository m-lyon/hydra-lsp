mod common;

use tower_lsp::lsp_types::HoverProviderCapability;

use crate::common::*;

#[tokio::test]
async fn test_initialize_server() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    let result = ctx.initialize_with(Default::default(), None).await;

    assert_eq!(
        result.capabilities.hover_provider,
        Some(HoverProviderCapability::Simple(true))
    );
}

const UNKNOWN_CLASS: &str = "model:\n  _target_: my_module.NotDefined\n";
const NOT_YAML: &str = "services:\n  web: image\n    ports: [8080\n";

#[tokio::test]
async fn test_detect_hydra_file() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    for (path, content, code) in [
        ("target.yaml", UNKNOWN_CLASS, "unresolved-reference"),
        (
            "marked.yaml",
            &format!("# @hydra\n{NOT_YAML}"),
            "yaml-syntax-error",
        ),
    ] {
        let diagnostics = ctx.open_and_check(path, content).await;
        let codes: Vec<_> = diagnostics.iter().map(common::code).collect();
        assert_eq!(codes, [code], "{path}");
    }
}

/// A file with no Hydra marker gets no diagnostics, not even for invalid YAML.
#[tokio::test]
async fn test_non_hydra_file() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    ctx.open_document("regular.yaml", NOT_YAML).await;
    let regular = ctx.doc_uri("regular.yaml");
    ctx.open_document("target.yaml", UNKNOWN_CLASS).await;

    loop {
        let published = ctx.next_publish().await;
        if published.uri != regular {
            break;
        }
        assert!(published.diagnostics.is_empty(), "{published:?}");
    }
}
