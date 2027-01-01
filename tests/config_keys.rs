//! End-to-end tests for hover and go to definition on the keys, the defaults list and the comments
//! of a config.

mod common;

use tower_lsp::lsp_types::*;

use crate::common::*;

const CLI: &str = "import hydra\n\n@hydra.main(version_base=None, config_path=\"../conf\", config_name=\"config\")\ndef main(cfg): ...\n\n\ndef other(): ...\n";

const MODELS: &str = "from dataclasses import dataclass\n\nclass Base:\n    def __init__(self, first, /, width: int = 1, *rest, **extra): ...\n\nclass Net(Base): ...\n\n@dataclass\nclass Adam:\n    lr: float = 0.1\n";

const CONFIG: &str = "# hydrust: run[--main my_app.cli:main]\n# hydrust: run[--main=my_app.cli:main db=sqlite]\ndefaults:\n  - db: mysql\n  - opt@model.opt: adam\n  - _self_\nmodel:\n  _target_: my_app.models.Net\n  _args_: [0, 1, 2]\n  other: 64\n  opt:\n    lr: 0.5\ndb:\n  port: 3307\n  user: me\n  extra: {a: 1}\n";

const MYSQL: &str = "host: localhost\nport: 3306\nuser: root\nextra: {b: 2}\nurl: ${.port}\n";

async fn context() -> TestContext {
    let mut ctx = TestContext::new(TestWorkspace::Simple);
    for (path, contents) in [
        ("my_app/__init__.py", ""),
        ("my_app/cli.py", CLI),
        ("my_app/models.py", MODELS),
        ("conf/config.yaml", CONFIG),
        ("conf/db/mysql.yaml", MYSQL),
        ("conf/db/sqlite.yaml", "host: file\nport: 0\nuser: root\n"),
        (
            "conf/opt/adam.yaml",
            "_target_: my_app.models.Adam\nlr: 0.1\n",
        ),
        (
            "conf/experiment/big.yaml",
            "# @package _global_\n# hydrust: run[--main my_app.cli:main +experiment=big]\nmodel:\n  other: 512\n",
        ),
    ] {
        ctx.write(path, contents);
    }
    ctx.initialize().await;
    ctx
}

/// The position of the cursor `|` in `text`, a part of the config `path`.
fn cursor(ctx: &TestContext, path: &str, text: &str) -> Position {
    let contents = ctx.read(path);
    let start = contents.find(&text.replace('|', "")).expect(text) + text.find('|').unwrap();
    let before = &contents[..start];
    let column = before.len() - before.rfind('\n').map_or(0, |at| at + 1);
    Position::new(before.matches('\n').count() as u32, column as u32)
}

/// The hover text, with each link as `[text]`.
async fn hover(ctx: &mut TestContext, path: &str, text: &str) -> Option<String> {
    let position = cursor(ctx, path, text);
    let mut shown = ctx.hover_text(path, position).await?;
    while let Some(start) = shown.find("](") {
        let end = start + shown[start..].find(')').unwrap();
        shown.replace_range(start..=end, "]");
    }
    Some(shown)
}

/// Each place that opens, as `file:line:column`.
async fn definitions(ctx: &mut TestContext, path: &str, text: &str) -> Vec<String> {
    let locations = ctx.definitions(path, cursor(ctx, path, text)).await;
    let root = ctx.doc_uri("");
    let shown = locations.into_iter().map(|location| {
        let file = location.uri.as_str().strip_prefix(root.as_str()).unwrap();
        let start = location.range.start;
        let file = file.trim_start_matches('/');
        format!("{file}:{}:{}", start.line + 1, start.character + 1)
    });
    shown.collect()
}

async fn open(ctx: &mut TestContext, path: &str) {
    let contents = ctx.read(path);
    ctx.open_document(path, contents).await;
}

#[tokio::test]
async fn a_key_shows_and_opens_the_value_that_it_replaces() {
    let mut ctx = context().await;
    let (config, mysql) = ("conf/config.yaml", "conf/db/mysql.yaml");
    open(&mut ctx, config).await;
    open(&mut ctx, mysql).await;

    let port = "```yaml\ndb.port: 3307\n```\n\n- `config`: replaces `3306` from [conf/db/mysql.yaml:2]\n- `config db=sqlite`: replaces `0` from [conf/db/sqlite.yaml:2]";
    for text in ["po|rt: 3307", "port: 33|07"] {
        assert_eq!(hover(&mut ctx, config, text).await.unwrap(), port);
        assert_eq!(
            definitions(&mut ctx, config, text).await,
            ["conf/db/mysql.yaml:2:1", "conf/db/sqlite.yaml:2:1"]
        );
    }
    // The mappings of the two configs merge.
    for (path, text) in [
        (config, "|db:\n"),
        (config, "ex|tra:"),
        (config, "{|a: 1}"),
        (mysql, "po|rt: 3306"),
    ] {
        assert_eq!(hover(&mut ctx, path, text).await, None, "{text}");
        assert_eq!(definitions(&mut ctx, path, text).await, [""; 0], "{text}");
    }
}

#[tokio::test]
async fn a_missing_value_replaces_nothing() {
    let mut ctx = context().await;
    let path = "conf/config.yaml";
    let config = CONFIG
        .replace("port: 3307", "port: ???")
        .replace("user: me", "user: null");
    ctx.write(path, &config);
    open(&mut ctx, path).await;
    assert_eq!(hover(&mut ctx, path, "po|rt: ???").await, None);
    assert_eq!(definitions(&mut ctx, path, "po|rt: ???").await, [""; 0]);
    let user = hover(&mut ctx, path, "us|er: null").await.unwrap();
    assert!(user.contains("replaces `root`"), "{user}");
}

#[tokio::test]
async fn launches_that_replace_the_same_value_are_not_named() {
    let mut ctx = context().await;
    let config = CONFIG.replace("db=sqlite", "+seed=1");
    ctx.write("conf/config.yaml", &config);
    open(&mut ctx, "conf/config.yaml").await;
    assert_eq!(
        hover(&mut ctx, "conf/config.yaml", "us|er: me")
            .await
            .unwrap(),
        "```yaml\ndb.user: me\n```\n\nReplaces `root` from [conf/db/mysql.yaml:3]"
    );
}

#[tokio::test]
async fn an_argument_opens_its_parameter_and_shows_the_value_that_it_replaces() {
    let mut ctx = context().await;
    let (config, big) = ("conf/config.yaml", "conf/experiment/big.yaml");
    open(&mut ctx, config).await;
    open(&mut ctx, big).await;

    assert_eq!(
        hover(&mut ctx, config, "l|r: 0.5").await.unwrap(),
        "```python\n(parameter) lr: float = 0.1\n```\n\n`_target_` from [conf/opt/adam.yaml:1]\n\nReplaces `0.1` from [conf/opt/adam.yaml:2]"
    );
    assert_eq!(
        hover(&mut ctx, big, "ot|her: 512").await.unwrap(),
        "```python\n(parameter) other\n```\npassed via `**extra`\n\n`_target_` from [conf/config.yaml:8]\n\nReplaces `64` from [conf/config.yaml:10]"
    );
    for (path, text, place) in [
        (config, "l|r: 0.5", "my_app/models.py:10:5"),
        (config, "o|ther: 64", "my_app/models.py:4:59"),
        (config, "[|0, 1", "my_app/models.py:4:24"),
        (config, "0, |1", "my_app/models.py:4:34"),
        (config, "1, |2", "my_app/models.py:4:51"),
        (big, "ot|her: 512", "my_app/models.py:4:59"),
    ] {
        assert_eq!(definitions(&mut ctx, path, text).await, [place], "{text}");
    }
}

#[tokio::test]
async fn an_argument_that_no_parameter_takes_opens_nothing() {
    let mut ctx = context().await;
    let config = CONFIG
        .replace("models.Net", "models.Adam")
        .replace("  other: 64", "  lr: 1\n  beta: 2");
    ctx.write("conf/config.yaml", &config);
    open(&mut ctx, "conf/config.yaml").await;
    for (text, count) in [
        ("  l|r: 1", 1),
        ("be|ta: 2", 0),
        ("[|0, 1", 1),
        ("0, |1", 0),
    ] {
        let found = definitions(&mut ctx, "conf/config.yaml", text).await;
        assert_eq!(found.len(), count, "{text}: {found:?}");
    }
}

#[tokio::test]
async fn an_argument_without_a_known_parameter_opens_the_value_that_it_replaces() {
    for target in [
        "not_installed.Adam",
        "my_app.models.Base.gone",
        "my_app.cli.other",
        "???",
        "${db.host}",
    ] {
        let mut ctx = context().await;
        ctx.write(
            "conf/opt/adam.yaml",
            &format!("_target_: {target}\nlr: 0.1\n"),
        );
        let path = "conf/config.yaml";
        open(&mut ctx, path).await;
        let shown = hover(&mut ctx, path, "l|r: 0.5").await.unwrap();
        assert!(shown.contains("eplaces `0.1`"), "{target}: {shown}");
        let found = definitions(&mut ctx, path, "l|r: 0.5").await;
        assert_eq!(found, ["conf/opt/adam.yaml:2:1"], "{target}");
    }
}

#[tokio::test]
async fn a_parameter_opens_in_the_overload_or_the_source_that_python_runs() {
    let mut ctx = context().await;
    ctx.write(
        "stubbed.py",
        "\n\ndef f(*args, a=1): ...\nclass C:\n    def __init__(self, a): ...\n",
    );
    ctx.write(
        "stubbed.pyi",
        "def f(x: int, *, a: int = ...) -> None: ...\nclass C:\n    def __init__(self, a: int) -> None: ...\n",
    );
    ctx.write(
        "pair.py",
        "from typing import overload\n\n@overload\ndef f(a: int) -> int: ...\n@overload\ndef f(a: int, b: str) -> str: ...\ndef f(a, b=None): ...\n",
    );
    for (target, argument, place) in [
        ("stubbed.f", "a|", "stubbed.py:3:14"),
        ("stubbed.C", "a|", "stubbed.py:5:24"),
        // The runtime implementation has no `x`.
        ("stubbed.f", "x|", "stubbed.pyi:1:7"),
        ("pair.f", "b|", "pair.py:6:15"),
    ] {
        let path = format!("{target}.{argument}.yaml").replace('|', "");
        ctx.write(
            &path,
            &format!("_target_: {target}\n{argument}: 1\n").replace('|', ""),
        );
        open(&mut ctx, &path).await;
        let found = definitions(&mut ctx, &path, &format!("{argument}: 1")).await;
        assert_eq!(found, [place], "{target} {argument}");
    }
}

#[tokio::test]
async fn the_code_of_a_run_directive_opens() {
    let mut ctx = context().await;
    let path = "conf/config.yaml";
    let config = CONFIG.replace(
        "defaults:",
        "# hydrust: run[--compose my_app.models]\n# hydrust: run[--main my_app.cli:gone]\ndefaults:",
    );
    ctx.write(path, &config);
    open(&mut ctx, path).await;
    for (text, places) in [
        ("--main my_app.cl|i:main", &["my_app/cli.py:4:5"][..]),
        ("--main=my_app.cli:ma|in", &["my_app/cli.py:4:5"]),
        ("--compose my_app.mo|dels", &["my_app/models.py:1:1"]),
        ("my_app.cli:go|ne", &[]),
        ("db=sq|lite", &[]),
        ("--ma|in my_app", &[]),
    ] {
        assert_eq!(definitions(&mut ctx, path, text).await, places, "{text}");
    }
    assert_eq!(hover(&mut ctx, path, "my_app.cli:m|ain").await, None);
}

#[tokio::test]
async fn an_option_of_the_defaults_list_shows_its_file() {
    let mut ctx = context().await;
    let path = "conf/config.yaml";
    open(&mut ctx, path).await;
    for (text, expected) in [
        ("- db: my|sql", Some("[conf/db/mysql.yaml]")),
        ("model.opt: ad|am", Some("[conf/opt/adam.yaml]")),
        ("- d|b: mysql", None),
        ("opt@mo|del.opt", None),
    ] {
        assert_eq!(
            hover(&mut ctx, path, text).await.as_deref(),
            expected,
            "{text}"
        );
    }
    let own = hover(&mut ctx, path, "- _se|lf_").await.unwrap();
    assert!(own.starts_with("This config."), "{own}");
}

/// No other document is open.
#[tokio::test]
async fn a_config_uses_the_launches_of_closed_files() {
    let mut ctx = context().await;
    let path = "conf/db/mysql.yaml";
    open(&mut ctx, path).await;
    assert_eq!(
        hover(&mut ctx, path, "${.po|rt}").await.unwrap(),
        "```yaml\ndb.port: 3307\n```\n\nSet in `conf/config.yaml`"
    );
    assert_eq!(
        definitions(&mut ctx, path, "${.po|rt}").await,
        ["conf/config.yaml:14:3"]
    );
}

#[tokio::test]
async fn a_declaration_replaces_the_main_launch_in_a_closed_file() {
    let path = "conf/db/mysql.yaml";
    let value = |port: u32, source: &str| format!("```yaml\ndb.port: {port}\n```\n\n{source}");
    let plain = value(3307, "Set in `conf/config.yaml`");
    let declared = value(5, "Set by an override");
    let undeclared = CONFIG.split_once("defaults:").unwrap().1;
    let directive = "# hydrust: run[--main my_app.cli:main db.port=5]\n";
    let project = "[[context]]\nmain = \"my_app.cli:main\"\noverrides = [[\"db.port=5\"]]\n";
    for (header, project, expected) in [
        ("", "", &plain),
        (directive, "", &declared),
        ("", project, &declared),
    ] {
        let mut ctx = context().await;
        ctx.write("conf/experiment/big.yaml", "");
        ctx.write(
            "conf/config.yaml",
            &format!("{header}defaults:{undeclared}"),
        );
        ctx.write("hydrust.toml", project);
        open(&mut ctx, path).await;
        let shown = hover(&mut ctx, path, "${.po|rt}").await.unwrap();
        assert_eq!(shown, *expected, "{header}{project}");
    }
}

#[tokio::test]
async fn a_fragment_mark_keeps_a_closed_file_from_running() {
    let value =
        |port: u32, file: &str| format!("```yaml\nport: {port}\n```\n\nSet in `conf/{file}.yaml`");
    let only_config = value(2, "config");
    let all = "[[context]]\nmain = \"my_app.cli:main\"\nconfig-name = \"*\"\n";
    let mark = "# hydrust: fragment\n";
    let run = "# hydrust: run[--main my_app.cli:main -cn base]\n";
    for (header, project, base_runs) in [
        (String::new(), all, true),
        (mark.to_string(), all, false),
        (format!("{mark}{run}"), "", false),
        (format!("{run}{mark}"), "", true),
    ] {
        let mut ctx = context().await;
        ctx.write("conf/experiment/big.yaml", "");
        ctx.write("conf/config.yaml", "defaults: [base, _self_]\nport: 2\n");
        ctx.write(
            "conf/base.yaml",
            &format!("{header}defaults: [db@_global_: leaf, _self_]\nport: 1\nurl: ${{port}}\n"),
        );
        ctx.write("conf/db/leaf.yaml", "link: ${port}\n");
        ctx.write("hydrust.toml", project);
        open(&mut ctx, "conf/db/leaf.yaml").await;
        let shown = hover(&mut ctx, "conf/db/leaf.yaml", "${po|rt}").await;
        let shown = shown.unwrap();
        assert!(shown.contains(&only_config), "{header}{project}: {shown}");
        assert_eq!(
            shown.contains(&value(1, "base")),
            base_runs,
            "{header}{project}: {shown}"
        );
        if !base_runs {
            open(&mut ctx, "conf/base.yaml").await;
            let shown = hover(&mut ctx, "conf/base.yaml", "${po|rt}").await;
            assert_eq!(shown.as_ref(), Some(&only_config), "{header}{project}");
        }
    }
}

#[tokio::test]
async fn a_compose_call_gives_a_launch_only_if_hydrust_can_read_it() {
    let path = "conf/db/mysql.yaml";
    let undeclared = CONFIG.split_once("defaults:").unwrap().1;
    for (overrides, is_launch) in [("overrides", false), ("['db.port=[']", false), ("[]", true)] {
        let mut ctx = context().await;
        ctx.write("conf/experiment/big.yaml", "");
        ctx.write("conf/config.yaml", &format!("defaults:{undeclared}"));
        ctx.write(
            "my_app/cli.py",
            &format!("from hydra import compose, initialize\n\ndef test(overrides):\n    with initialize(\"../conf\"):\n        compose(\"config\", overrides={overrides})\n"),
        );
        open(&mut ctx, path).await;
        let shown = hover(&mut ctx, path, "${.po|rt}").await;
        let uses_launch = shown.is_some_and(|shown| shown.contains("3307"));
        assert_eq!(uses_launch, is_launch, "{overrides}");
    }
}

#[tokio::test]
async fn a_file_at_two_packages_names_both() {
    let mut ctx = context().await;
    ctx.write(
        "conf/config.yaml",
        "# hydrust: run[--main my_app.cli:main]\ndefaults:\n  - base\n  - db@a: mysql\n  - db@b: mysql\n",
    );
    ctx.write("conf/experiment/big.yaml", "");
    ctx.write("conf/base.yaml", "a:\n  port: 1\n");
    open(&mut ctx, "conf/db/mysql.yaml").await;
    assert_eq!(
        hover(&mut ctx, "conf/db/mysql.yaml", "po|rt: 3306")
            .await
            .unwrap(),
        "```yaml\nport: 3306\n```\n\n- `config` at `b`: replaces nothing\n- `config` at `a`: replaces `1` from [conf/base.yaml:2]"
    );
}
