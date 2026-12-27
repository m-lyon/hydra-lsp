mod common;

use hydrust::SemanticTokenType;
use tower_lsp::lsp_types::*;

use crate::common::*;

/// Convert token type index to the SemanticTokenType enum name
fn token_type_name(index: u32) -> String {
    SemanticTokenType::from_index(index)
        .map(|t| format!("{:?}", t))
        .unwrap_or_else(|| format!("Unknown({})", index))
}

/// The semantic tokens of `path`, one text for each token.
async fn tokens(ctx: &mut TestContext, path: &str) -> Vec<String> {
    let Some(SemanticTokensResult::Tokens(tokens)) = ctx.semantic_tokens(path).await else {
        panic!("expected semantic tokens");
    };
    assert!(!tokens.data.is_empty(), "should have semantic tokens");
    tokens
        .data
        .iter()
        .map(|t| {
            format!(
                "delta_line={}, delta_start={}, length={}, type={}, modifiers={}",
                t.delta_line,
                t.delta_start,
                t.length,
                token_type_name(t.token_type),
                t.token_modifiers_bitset
            )
        })
        .collect()
}

#[tokio::test]
async fn test_semantic_tokens_class_target() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
model:
  _target_: my_module.DataLoader
  batch_size: 32
  shuffle: true
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_class_target",
        tokens(&mut ctx, "test.yaml").await
    );
}

#[tokio::test]
async fn test_semantic_tokens_function_target() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
func:
  _target_: my_module.create_model
  input_dim: 10
  output_dim: 5
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_function_target",
        tokens(&mut ctx, "test.yaml").await
    );
}

#[tokio::test]
async fn test_semantic_tokens_nested_module_path() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
model:
  _target_: my.deep.nested.module.ModelClass
  hidden_size: 256
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_nested_module",
        tokens(&mut ctx, "test.yaml").await
    );
}

#[tokio::test]
async fn test_semantic_tokens_multiple_targets() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
model:
  _target_: my_module.DataLoader
  batch_size: 32

optimizer:
  _target_: torch.optim.Adam
  lr: 0.001
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_multiple_targets",
        tokens(&mut ctx, "test.yaml").await
    );
}

#[tokio::test]
async fn test_semantic_tokens_with_string_values() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
config:
  _target_: my_module.DataLoader
  name: "test_model"
  path: '/tmp/model'
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_string_values",
        tokens(&mut ctx, "test.yaml").await
    );
}

#[tokio::test]
async fn test_semantic_tokens_workspace_config() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    // Use the actual config.yaml from the workspace
    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_workspace_config",
        tokens(&mut ctx, "config.yaml").await
    );
}

#[tokio::test]
async fn test_no_semantic_tokens_non_hydra_file() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    // Regular YAML without Hydra markers
    let content = r#"
# Regular YAML file without Hydra markers
key: value
nested:
  another_key: another_value
list:
  - item1
  - item2
"#;
    ctx.open_document("regular.yaml", content).await;

    let res = ctx.semantic_tokens("regular.yaml").await;

    assert!(
        res.is_none(),
        "Should not get semantic tokens for non-Hydra file"
    );
}

#[tokio::test]
async fn test_semantic_tokens_nested_target() {
    let mut ctx = TestContext::started(TestWorkspace::Nested).await;

    let content = r#"# @hydra
outer:
  _target_: my_module.OuterClass
  name: "outer"
  inner:
    _target_: my_module.InnerClass
    value: 42
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_nested_target",
        tokens(&mut ctx, "test.yaml").await
    );
}

#[tokio::test]
async fn test_semantic_tokens_list_of_targets() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
items:
  - _target_: my_module.DataLoader
    batch_size: 16
  - _target_: my_module.create_model
    input_dim: 10
    beep: ["boop", "bap"]
    bool: [true, false]
"#;
    ctx.open_document("test.yaml", content).await;

    insta::assert_yaml_snapshot!(
        "semantic_tokens_list_of_targets",
        tokens(&mut ctx, "test.yaml").await
    );
}
