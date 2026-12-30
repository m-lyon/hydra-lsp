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
        "{line}: not-statically-known: The arguments are not checked: hydrust does not know which {what}"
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

const TWO_IMPORTS: &str = "if len(sys.argv) > 1:\n    from fast import C, run\n    import fast as impl\nelse:\n    from slow import C, run\n    import slow as impl\n";

/// The diagnostics of `hydrust check` for `target` with the argument `second`.
fn checked(library: &str, target: &str) -> Vec<String> {
    let module = |name: &str| {
        format!(
            "class C:\n    def __init__(self, {name}): ...\n    @classmethod\n    def make(cls, {name}): ...\n\n\ndef run({name}): ...\n"
        )
    };
    let config = format!("_target_: lib.{target}\nsecond: 1\n");
    let dir = cli::workspace_with(&[
        ("fast.py", &module("first")),
        ("slow.py", &module("second")),
        ("same.py", "from slow import C, run\n"),
        ("lib.py", &format!("import sys\n{library}")),
        ("conf/config.yaml", &config),
    ]);
    let output = cli::run_compact(dir.path(), &["check", "conf"]);
    output.lines().into_iter().map(str::to_string).collect()
}

#[test]
fn imports_of_different_definitions_are_unclear() {
    let library = format!(
        "{TWO_IMPORTS}class Child(C): ...\nclass Dotted(impl.C): ...\nclass Holder:\n    attribute = C\n"
    );
    for (target, what) in [
        ("run", "definition"),
        ("C", "definition"),
        ("C.make", "definition"),
        ("Holder.attribute", "definition"),
        ("Child.make", "definition"),
        ("Child", "constructor"),
        ("Dotted", "constructor"),
    ] {
        let verb = if what == "definition" {
            "uses"
        } else {
            "calls"
        };
        assert_eq!(
            checked(&library, target),
            [format!(
                "conf/config.yaml:1:11: info: [not-statically-known] The arguments are not checked: hydrust does not know which {what} of 'lib.{target}' Python {verb}"
            )],
            "{target}"
        );
    }
}

#[test]
fn imports_that_lead_to_one_definition_are_checked() {
    let branches = |first: &str, second: &str| {
        format!("if len(sys.argv) > 1:\n    {first}\nelse:\n    {second}\n")
    };
    let attempt =
        |body: &str| format!("try:\n    {body}\nexcept ImportError:\n    from fast import run\n");
    for library in [
        branches("from slow import run", "from same import run"),
        branches("from absent import run", "from slow import run"),
        branches("from slow import *", "from same import *"),
        "from fast import run\nfrom slow import run\n".to_string(),
        "from fast import *\nfrom slow import *\n".to_string(),
        attempt("from slow import run"),
        attempt("import same\n    from slow import run\n    HAS_SLOW = True"),
        "try:\n    from absent import run\nexcept ImportError:\n    from slow import run\n"
            .to_string(),
    ] {
        assert_eq!(checked(&library, "run"), [""; 0], "{library}");
    }
    for library in [
        branches("from fast import *", "from slow import *"),
        // The body of the `try` can fail before or after the import.
        attempt("import absent\n    from slow import run"),
        attempt("from slow import run\n    run.start()"),
    ] {
        let found = checked(&library, "run");
        assert_eq!(found.len(), 1, "{library}: {found:?}");
        assert!(
            found[0].contains("not-statically-known"),
            "{library}: {found:?}"
        );
    }
}

#[tokio::test]
async fn the_editor_shows_nothing_for_an_unclear_import() {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    ctx.write("fast.py", "def run(first): ...\n");
    ctx.write("slow.py", "def run(second): ...\n");
    ctx.write(
        "lib.py",
        "import sys\nif len(sys.argv) > 1:\n    from fast import run\nelse:\n    from slow import run\n",
    );
    ctx.initialize().await;
    ctx.open_document("test.yaml", "_target_: lib.run\nfirst: 1\n")
        .await;
    let name = Position::new(0, 15);
    assert_eq!(ctx.hover_text("test.yaml", name).await, None);
    assert_eq!(ctx.definitions("test.yaml", name).await, []);
    let argument = Position::new(1, 2);
    assert_eq!(ctx.signature_help("test.yaml", argument).await, None);
}
