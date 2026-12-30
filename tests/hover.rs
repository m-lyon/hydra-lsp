mod common;

use tower_lsp::lsp_types::*;

use crate::common::*;

#[tokio::test]
async fn test_hover_on_class_target() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = ctx.read("config.yaml");
    ctx.open_document("config.yaml", content.clone()).await;

    // Find the line with _target_: my_module.DataLoader
    let target_line = line_with(&content, "_target_: my_module.DataLoader");

    let text = ctx
        .hover_text("config.yaml", Position::new(target_line, 13))
        .await
        .expect("a hover");
    insta::assert_snapshot!("hover_on_class", text);
}

#[tokio::test]
async fn test_hover_on_function_target() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
test:
  _target_: my_module.create_model
  input_dim: 10
  output_dim: 5
"#;
    ctx.open_document("test.yaml", content).await;

    // Position should be on line 2 where _target_ is (0-indexed)
    let text = ctx
        .hover_text("test.yaml", Position::new(2, 13))
        .await
        .expect("a hover");
    insta::assert_snapshot!("hover_on_function", text);
}

#[tokio::test]
async fn test_hover_on_a_target_that_two_branches_define() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;
    ctx.write(
        "branches.py",
        "import sys\nif len(sys.argv) > 1:\n    def run(first): ...\nelse:\n    def run(second): ...\n",
    );
    ctx.open_document("test.yaml", "_target_: branches.run\n")
        .await;
    let text = ctx.hover_text("test.yaml", Position::new(0, 13)).await;
    let text = text.expect("a hover");
    assert!(text.contains("first"), "{text}");
    assert!(
        text.ends_with("Python can also use another definition."),
        "{text}"
    );
}

/// The hover text and its columns for each `|` of `node`, the lines of a mapping.
async fn argument_hovers(ctx: &mut TestContext, node: &str) -> Vec<Option<(String, u32, u32)>> {
    let content = format!("# @hydra\ntest:\n{node}");
    ctx.open_document("arguments.yaml", content.replace('|', ""))
        .await;
    let mut found = Vec::new();
    for (line, text) in content.lines().enumerate() {
        for (index, _) in text.match_indices('|') {
            let character = text[..index].replace('|', "").encode_utf16().count() as u32;
            let position = Position::new(line as u32, character);
            found.push(ctx.hover("arguments.yaml", position).await.map(|hover| {
                let HoverContents::Markup(markup) = hover.contents else {
                    panic!("expected markup");
                };
                let range = hover.range.expect("a range");
                assert_eq!(
                    (range.start.line, range.end.line),
                    (position.line, position.line)
                );
                (markup.value, range.start.character, range.end.character)
            }));
        }
    }
    ctx.close_document("arguments.yaml").await;
    found
}

fn parameter(label: &str, rest: &str) -> String {
    format!("```python\n(parameter) {label}\n```{rest}")
}

#[tokio::test]
async fn test_hover_on_a_keyword_argument() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let node = "  _target_: my_module.create_model\n|  |input_dim: |10|  # |note\n";
    let text = parameter("input_dim: int", "\nInput dimension");
    let hover = Some((text, 2, 15));
    assert_eq!(
        argument_hovers(&mut ctx, node).await,
        [None, hover.clone(), hover, None, None]
    );
}

#[tokio::test]
async fn test_hover_on_an_argument_finds_its_description() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    for (node, expected) in [
        (
            "  _target_: my_module.DataLoader\n  |shuffle: true\n",
            Some(parameter(
                "shuffle: bool = False",
                "\nWhether to shuffle the data (default: False)",
            )),
        ),
        // The docstring of the class describes the parameters of `Config.__init__`.
        (
            "  _target_: my_module.Config\n  |name: a\n",
            Some(parameter("name: str", "\nConfiguration name")),
        ),
        (
            "  _target_: my_module.ChildWithoutInit\n  |value: 1\n",
            Some(parameter("value: int = 0", "\nOptional value (default: 0)")),
        ),
        (
            "  _target_: my_module.function_with_return\n  |x: 1\n",
            Some(parameter("x: int", "")),
        ),
        (
            "  _target_: my_module.variadic_function\n  |other: 1\n",
            Some(parameter("other", "\npassed via `**kwargs`")),
        ),
        ("  _target_: my_module.create_model\n  |other: 1\n", None),
        // The second overload is the one that has `binary`.
        (
            "  _target_: overloaded.load\n  |binary: true\n",
            Some(parameter("binary: bool", "")),
        ),
        ("  _target_: my_module.Missing\n  |other: 1\n", None),
        (
            "  _target_: my_module.DataLoader\n  |_partial_: true\n",
            None,
        ),
        ("  other: 1\n  |name: 1\n", None),
    ] {
        let found = argument_hovers(&mut ctx, node).await.remove(0);
        assert_eq!(found.map(|(text, ..)| text), expected, "{node}");
    }
}

#[tokio::test]
async fn test_hover_on_the_items_of_args() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;
    let labels = async |ctx: &mut TestContext, node: &str| -> Vec<Option<String>> {
        let found = argument_hovers(ctx, node).await.into_iter();
        found
            .map(|hover| {
                let (text, ..) = hover?;
                let label = text.lines().nth(1).unwrap();
                Some(label.trim_start_matches("(parameter) ").to_string())
            })
            .collect()
    };
    let some = |label: &str| Some(label.to_string());

    // `cls` takes no item.
    let node =
        "  _target_: class_methods.ModelFactory.with_defaults\n  _args_:\n    - |3\n    - |4\n";
    assert_eq!(
        labels(&mut ctx, node).await,
        [some("output_dim: int = 10"), None]
    );
    // An argument that is given twice still has a hover.
    let node = "  _target_: my_module.create_model\n  _args_: [|'é😀',| |2]\n  input_dim: 1\n";
    assert_eq!(
        labels(&mut ctx, node).await,
        [some("input_dim: int"), None, some("output_dim: int")]
    );
    let node = "  _target_: my_module.complex_function\n  _args_: [|1, |2, |3, |4]\n";
    assert_eq!(
        labels(&mut ctx, node).await,
        [
            some("pos_only"),
            some("regular"),
            some("*args"),
            some("*args")
        ]
    );
}

#[tokio::test]
async fn test_hover_on_a_nested_argument() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let node = "  _target_: my_module.function_with_params\n  |arg1: {_target_: my_module.Config, |name: a}\n  |arg2:\n    - |1\n";
    let found = argument_hovers(&mut ctx, node).await.into_iter();
    let found: Vec<_> = found
        .map(|hover| hover.map(|(text, ..)| text.lines().nth(1).unwrap().to_string()))
        .collect();
    assert_eq!(
        found,
        [
            Some("(parameter) arg1".to_string()),
            Some("(parameter) name: str".to_string()),
            Some("(parameter) arg2: int".to_string()),
            None,
        ]
    );
}

#[tokio::test]
async fn test_hover_long_function_signature() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
test:
  _target_: my_module.my_long_func
  param1: value1
"#;
    ctx.open_document("test.yaml", content).await;

    let text = ctx
        .hover_text("test.yaml", Position::new(2, 16))
        .await
        .expect("a hover");
    insta::assert_snapshot!("hover_on_long_function", text);
}

#[tokio::test]
async fn test_hover_long_class_signature() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
test:
  _target_: my_module.MyReallyReallyLongClassNameToTestLine
  some_parameter: value1
"#;
    ctx.open_document("test.yaml", content).await;

    let text = ctx
        .hover_text("test.yaml", Position::new(2, 16))
        .await
        .expect("a hover");
    insta::assert_snapshot!("hover_on_long_class", text);
}

#[tokio::test]
async fn test_hover_on_child_class_inherits_init() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    // Test that hovering on ChildWithoutInit shows parent's __init__ signature
    let content = r#"# @hydra
test:
  _target_: my_module.ChildWithoutInit
  name: "test"
  value: 42
"#;
    ctx.open_document("test.yaml", content).await;

    let text = ctx
        .hover_text("test.yaml", Position::new(2, 16))
        .await
        .expect("a hover");
    insta::assert_snapshot!("hover_on_inherited_init", text);
}

#[tokio::test]
async fn test_hover_on_grandchild_class_inherits_init() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    // Test that hovering on GrandchildWithoutInit shows grandparent's __init__ signature
    let content = r#"# @hydra
test:
  _target_: my_module.GrandchildWithoutInit
  name: "test"
  value: 42
"#;
    ctx.open_document("test.yaml", content).await;

    let text = ctx
        .hover_text("test.yaml", Position::new(2, 16))
        .await
        .expect("a hover");
    insta::assert_snapshot!("hover_on_grandchild_inherited_init", text);
}

/// Two targets on one line each answer for their own value.
#[tokio::test]
async fn test_hover_on_flow_mapping_targets_on_one_line() {
    let mut ctx = TestContext::started(TestWorkspace::Simple).await;

    let content = r#"# @hydra
test: {loader: {_target_: my_module.DataLoader}, model: {_target_: my_module.create_model}}
"#;
    ctx.open_document("test.yaml", content).await;
    let line = content.lines().nth(1).unwrap();

    for (needle, expected) in [
        ("my_module.Data", "DataLoader"),
        ("my_module.create", "create_model"),
    ] {
        let character = (line.find(needle).unwrap() + needle.len()) as u32;
        let res = ctx.hover("test.yaml", Position::new(1, character)).await;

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
