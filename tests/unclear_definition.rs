//! End-to-end tests for the targets that Python can define in several ways.

mod common;

use tower_lsp::lsp_types::*;

use crate::common::files::LAUNCHER;
use crate::common::*;

const LIBRARY: &str = r#"import sys

if len(sys.argv) > 1:
    class C:
        """The first."""
        def __init__(self, first): ...
        @classmethod
        def make(cls, first): ...
    def run(first): ...
else:
    class C:
        """The second."""
        def __init__(self, second): ...
        @classmethod
        def make(cls, second): ...
    def run(second): ...


class Base:
    @classmethod
    def load(cls, path): ...


if len(sys.argv) > 1:
    class Inherits(Base): ...
else:
    class Inherits: ...


class Child(C): ...


class Own(C):
    def __init__(self, own): ...


class Method:
    if len(sys.argv) > 1:
        def __init__(self, first): ...
    else:
        def __init__(self, second): ...
"#;

const CONTEXT: &str = "# hydrust: run[--main launch:main -cp . -cn config]\n";

/// What the editor shows for a target with the argument `first`.
#[derive(Debug, Default, PartialEq)]
struct Shown {
    hover: Option<String>,
    definition_lines: Vec<u32>,
    signatures: Vec<String>,
    argument_hover: Option<String>,
    arguments: Vec<String>,
    diagnostics: Vec<String>,
}

async fn shown(target: &str, header: &str) -> Shown {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.write("lib.py", LIBRARY);
    ctx.write("launch.py", LAUNCHER);
    let path = "conf/config.yaml";
    let text = format!("{header}model:\n  _target_: lib.{target}\n  first: 1\n  \n");
    ctx.write(path, &text);
    ctx.initialize().await;
    let published = ctx.open_and_check(path, &text).await;
    let line = line_with(&text, "_target_");
    let name = Position::new(line, 18);
    let argument = Position::new(line + 1, 3);
    let locations = ctx.definitions(path, name).await;
    let help = ctx.signature_help(path, argument).await;
    let items = match ctx.completion(path, Position::new(line + 2, 2)).await {
        Some(CompletionResponse::Array(items)) => items,
        _ => Vec::new(),
    };
    let names = items.into_iter().map(|item| item.label);
    Shown {
        hover: ctx.hover_text(path, name).await,
        definition_lines: locations.iter().map(|it| it.range.start.line).collect(),
        signatures: help.map_or_else(Vec::new, |help| {
            let signatures = help.signatures.into_iter();
            signatures.map(|signature| signature.label).collect()
        }),
        argument_hover: ctx.hover_text(path, argument).await,
        arguments: names.filter(|name| !name.starts_with('_')).collect(),
        diagnostics: described(&published),
    }
}

fn unclear(header: &str, what: &str) -> Vec<String> {
    let line = header.lines().count() + 1;
    vec![format!(
        "{line}: unclear-definition: The arguments are not checked: hydrust does not know which {what}"
    )]
}

#[tokio::test]
async fn an_unclear_definition_gives_only_a_diagnostic() {
    for header in ["", CONTEXT] {
        for target in ["C", "run", "C.make", "Inherits", "Inherits.load"] {
            let expected = Shown {
                diagnostics: unclear(header, &format!("definition of 'lib.{target}' Python uses")),
                ..Shown::default()
            };
            assert_eq!(shown(target, header).await, expected, "{target} {header}");
        }
    }
}

#[tokio::test]
async fn an_unclear_constructor_does_not_hide_the_class() {
    for header in ["", CONTEXT] {
        for (target, class) in [("Child", "class Child(C):"), ("Method", "class Method:")] {
            let expected = Shown {
                hover: Some(format!("```python\n{class}\n```")),
                definition_lines: vec![line_with(LIBRARY, class)],
                diagnostics: unclear(
                    header,
                    &format!("constructor of 'lib.{target}' Python calls"),
                ),
                ..Shown::default()
            };
            assert_eq!(shown(target, header).await, expected, "{target} {header}");
        }
        let own = shown("Own", header).await;
        assert_eq!(own.signatures, ["Own(own)"]);
        assert_eq!(own.arguments, ["own"]);
        assert_eq!(own.diagnostics.len(), 2, "{:?}", own.diagnostics);
    }
}
