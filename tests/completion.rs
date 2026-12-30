mod common;

use tower_lsp::lsp_types::*;

use crate::common::files::LAUNCHER;
use crate::common::*;

const LIBRARY: &str = r#"from dataclasses import dataclass, field
from typing import Literal, Optional, overload


class Model:
    """A model.

    Args:
        width: How wide it is.
    """

    def __init__(
        self,
        depth: int = 2,
        *,
        width: int,
        activation: Literal["relu", "on", "a b"] = "relu",
        bias: Optional[bool] = None,
        **kwargs,
    ): ...

    @classmethod
    def small(cls, size: int): ...

    def forward(self, x): ...


@dataclass
class Optimizer:
    lr: float
    betas: list = field(default_factory=list)
    steps: int = field(init=False, default=0)


def positional(a, /, b, c): ...


def literals(sign: Literal[-1, 0, 1], quoted: "Literal['a', 'b']"): ...
"#;

/// The files, with the cursor `|` in the last one, which is open in the editor.
struct Editor {
    ctx: TestContext,
    path: String,
    text: String,
    position: Position,
}

impl Editor {
    async fn new(files: &[(&str, &str)]) -> Self {
        let ctx = TestContext::new(TestWorkspace::Simple);
        ctx.write("lib/__init__.py", "from .models import Model\n");
        ctx.write("lib/models.py", LIBRARY);
        ctx.write("launch.py", LAUNCHER);
        let (last, others) = files.split_last().unwrap();
        for (path, text) in others {
            ctx.write(path, text);
        }
        let (path, marked) = *last;
        let before = marked.split('|').next().unwrap();
        let line = before.matches('\n').count() as u32;
        let column = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
        let text = marked.replacen('|', "", 1);
        ctx.write(path, &text);
        let mut editor = Self {
            ctx,
            path: path.to_string(),
            text,
            position: Position::new(line, column),
        };
        editor.ctx.initialize().await;
        let text = editor.text.clone();
        editor.ctx.open_document(&editor.path, &text).await;
        editor
    }

    async fn items(&mut self) -> Vec<CompletionItem> {
        match self.ctx.completion(&self.path, self.position).await {
            Some(CompletionResponse::Array(mut items)) => {
                items.sort_by_key(|item| {
                    let order = item.sort_text.clone();
                    order.unwrap_or_else(|| item.label.clone())
                });
                items
            }
            None => Vec::new(),
            other => panic!("expected completion items, got {other:?}"),
        }
    }

    async fn labels(&mut self) -> Vec<String> {
        let items = self.items().await.into_iter();
        items.map(|item| item.label).collect()
    }

    /// The line of the cursor after the user accepts the item `label`.
    async fn accept(&mut self, label: &str) -> String {
        let items = self.items().await;
        let item = items.iter().find(|item| item.label == label);
        let item = item.unwrap_or_else(|| panic!("no item {label}"));
        let Some(CompletionTextEdit::Edit(edit)) = &item.text_edit else {
            panic!("expected an edit");
        };
        let line = self.text.lines().nth(self.position.line as usize);
        let line = line.unwrap_or_default();
        let (start, end) = (edit.range.start.character, edit.range.end.character);
        format!(
            "{}{}{}",
            &line[..start as usize],
            edit.new_text,
            &line[end as usize..]
        )
    }
}

async fn labels(text: &str) -> Vec<String> {
    Editor::new(&[("test.yaml", text)]).await.labels().await
}

async fn accepted(text: &str, label: &str) -> String {
    Editor::new(&[("test.yaml", text)])
        .await
        .accept(label)
        .await
}

const KEYWORDS: [&str; 4] = ["_args_", "_convert_", "_partial_", "_recursive_"];

fn with_keywords(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .chain(&KEYWORDS)
        .map(|it| it.to_string())
        .collect()
}

#[tokio::test]
async fn a_target_path_completes_one_part_at_a_time() {
    for (path, expected) in [
        ("lib.|", &["Model", "models"][..]),
        (
            "lib.models.|",
            &["Model", "Optimizer", "literals", "positional"],
        ),
        (
            "lib.models.Mo|",
            &["Model", "Optimizer", "literals", "positional"],
        ),
        ("lib.Model.|", &["small"]),
        ("\"lib.|", &["Model", "models"]),
        ("nothing.|", &[]),
    ] {
        let text = format!("model:\n  _target_: {path}\n  width: 1\n");
        assert_eq!(labels(&text).await, expected, "{path}");
    }
    let top = labels("model:\n  _target_: |\n").await;
    assert!(top.contains(&"lib".to_string()));
    let workspace = top.iter().position(|label| label == "lib");
    assert!(workspace < top.iter().position(|label| label == "abc"));
}

#[tokio::test]
async fn a_target_path_replaces_only_the_part_at_the_cursor() {
    for (line, label, expected) in [
        ("_target_: lib.mo|", "models", "_target_: lib.models"),
        ("_target_: li|x.Model", "lib", "_target_: lib.Model"),
        ("_target_:|", "lib", "_target_: lib"),
        ("_target_: 'lib.|'", "Model", "_target_: 'lib.Model'"),
        (
            r#"m: {"_target_":"lib.|"}"#,
            "Model",
            r#"m: {"_target_":"lib.Model"}"#,
        ),
        (
            r#"m: {"_target_":lib.|}"#,
            "Model",
            r#"m: {"_target_":lib.Model}"#,
        ),
    ] {
        assert_eq!(accepted(line, label).await, expected, "{line}");
    }
}

#[tokio::test]
async fn the_names_of_the_arguments_complete_with_the_required_ones_first() {
    for (text, expected) in [
        (
            "m:\n  _target_: lib.Model\n  |",
            &["width", "depth", "activation", "bias"][..],
        ),
        (
            "m:\n  _target_: lib.Model\n  w|\n  depth: 1\nother: 1\n",
            &["width", "activation", "bias"],
        ),
        (
            "m:\n  w|\n  _target_: lib.Model\n",
            &["width", "depth", "activation", "bias"],
        ),
        (
            "m: {_target_: lib.Model, |}",
            &["width", "depth", "activation", "bias"],
        ),
        (
            "m:\n  - _target_: lib.models.Optimizer\n    l|",
            &["lr", "betas"],
        ),
        ("m:\n  _target_: lib.Model.small\n  s|", &["size"]),
        ("m:\n  _target_: lib.models.positional\n  |", &["b", "c"]),
    ] {
        assert_eq!(labels(text).await, with_keywords(expected), "{text}");
    }
    assert_eq!(
        labels("m:\n  _target_: lib.models.positional\n  _args_: [1, 2]\n  |").await,
        ["c", "_convert_", "_partial_", "_recursive_"]
    );
    for text in [
        "m:\n  _target_: lib.Model\n  child:\n    |",
        "m:\n  _target_: lib.Nothing\nn:\n  a|",
        "plain:\n  a|",
    ] {
        assert_eq!(labels(text).await, [""; 0], "{text}");
    }
}

#[tokio::test]
async fn the_name_of_an_argument_shows_its_parameter() {
    let text = "m:\n  _target_: lib.Model\n  |";
    let mut editor = Editor::new(&[("test.yaml", text)]).await;
    let items = editor.items().await;
    let details: Vec<_> = items.iter().filter_map(|it| it.detail.as_deref()).collect();
    assert_eq!(details[..2], ["width: int", "depth: int = 2"]);
    let Some(Documentation::MarkupContent(docs)) = &items[0].documentation else {
        panic!("expected documentation");
    };
    assert_eq!(docs.value, "How wide it is.");
}

#[tokio::test]
async fn an_argument_name_gets_a_colon_if_it_has_none() {
    let text = "m:\n  _target_: lib.Model\n  w|";
    assert_eq!(accepted(text, "width").await, "  width: ");
    let text = "m:\n  _target_: lib.Model\n  w|idt: 3";
    assert_eq!(accepted(text, "width").await, "  width: 3");
}

#[tokio::test]
async fn the_values_of_an_argument_complete() {
    let entry = |line: &str| format!("m:\n  _target_: lib.Model\n  {line}\n  width: 1\n");
    for (line, expected) in [
        ("activation: |", &["relu", "on", "a b"][..]),
        ("activation: re|", &["relu", "on", "a b"]),
        ("activation: \"|", &["relu", "on", "a b"]),
        ("bias: |", &["true", "false", "null"]),
        ("depth: |", &[]),
        ("other: |", &[]),
        ("_convert_: |", &["none", "partial", "all", "object"]),
        ("_partial_: |", &["true", "false"]),
    ] {
        assert_eq!(labels(&entry(line)).await, expected, "{line}");
    }
    for (line, label, expected) in [
        ("activation: r|e", "relu", "  activation: relu"),
        ("activation:|", "relu", "  activation: relu"),
        ("activation: |", "on", "  activation: 'on'"),
        ("activation: '|'", "on", "  activation: 'on'"),
        ("activation: |", "a b", "  activation: 'a b'"),
    ] {
        assert_eq!(accepted(&entry(line), label).await, expected, "{line}");
    }
}

#[tokio::test]
async fn negative_and_quoted_literals_complete() {
    for (key, expected) in [("sign", &["-1", "0", "1"][..]), ("quoted", &["a", "b"])] {
        let text = format!("m:\n  _target_: lib.models.literals\n  {key}: |\n");
        assert_eq!(labels(&text).await, expected, "{key}");
    }
}

#[tokio::test]
async fn a_value_in_a_nested_flow_mapping_uses_only_the_target_of_that_mapping() {
    for (inner, expected) in [
        ("{activation: |}", &[][..]),
        ("{_target_: lib.Model, bias: |}", &["true", "false", "null"]),
    ] {
        let text = format!("m:\n  _target_: lib.Model\n  opts: {inner}\n");
        assert_eq!(labels(&text).await, expected, "{inner}");
    }
}

/// Each flag in a flow mapping gets its own values, whichever entry comes
/// first on the line.
#[tokio::test]
async fn the_flags_in_a_flow_mapping_have_their_own_values() {
    let text = "m: {_target_: lib.Model, _convert_: |all, _partial_: true}";
    assert_eq!(labels(text).await, ["none", "partial", "all", "object"]);
    let text = "m: {_target_: lib.Model, _convert_: all, _partial_: |true}";
    assert_eq!(labels(text).await, ["true", "false"]);
    let text = "m: {_target_: lib.Model, width: ${x}, _partial_: |}";
    assert_eq!(labels(text).await, ["true", "false"]);
}

#[tokio::test]
async fn a_flow_mapping_completes_on_each_of_its_lines() {
    let booleans = &["true", "false", "null"][..];
    for (mapping, expected) in [
        ("{_target_: lib.Model,\n  depth: 1, bias: |}", booleans),
        ("{depth: 1,\n  _target_: lib.Model, bias: |}", booleans),
        (
            "{\n  _target_: lib.Model,\n  bias: |\n  depth: 1\n}",
            booleans,
        ),
        ("{_target_: lib.Model,\n  opts: {a: 1,\n    b: |}}", &[][..]),
        ("{depth: 1,\n  _target_: lib.M|}", &["Model"]),
    ] {
        let found = labels(&format!("m: {mapping}\n")).await;
        let found: Vec<_> = found.iter().filter(|it| *it != "models").collect();
        assert_eq!(found, expected, "{mapping}");
    }
    // The entry that is being written has no comma yet.
    for text in [
        "m: {depth: 1,\n  _target_: lib.Model, w|}\n",
        "m: {\n  _target_: lib.Model,\n  |\n  depth: 1\n}\n",
    ] {
        let expected = with_keywords(&["width", "activation", "bias"]);
        assert_eq!(labels(text).await, expected, "{text}");
    }
}

#[tokio::test]
async fn an_accepted_value_keeps_the_comma_in_a_flow_mapping_with_several_lines() {
    for (entry, label, expected) in [
        ("_partial_: |true,", "false", "  _partial_: false,"),
        ("activation: re|lu,", "relu", "  activation: relu,"),
    ] {
        let text = format!("m: {{\n  _target_: lib.Model,\n  {entry}\n  width: 1}}\n");
        assert_eq!(accepted(&text, label).await, expected, "{entry}");
    }
}

const PRIMARY: &str = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - model: small\n  - _self_\nmodel:\n  _target_: lib.Model\n  depth: 1\n";

#[tokio::test]
async fn an_argument_completes_if_its_target_is_in_another_config() {
    let mut ctx = Editor::new(&[
        ("conf/config.yaml", PRIMARY),
        ("conf/model/small.yaml", "bias: true\nw|\n"),
    ])
    .await;
    // The open primary config gives the launch.
    ctx.ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(
        ctx.labels().await,
        with_keywords(&["width", "depth", "activation"])
    );

    let mut ctx = Editor::new(&[
        ("conf/config.yaml", PRIMARY),
        ("conf/model/small.yaml", "activation: |\n"),
    ])
    .await;
    ctx.ctx.open_document("conf/config.yaml", PRIMARY).await;
    assert_eq!(ctx.labels().await, ["relu", "on", "a b"]);
}

#[tokio::test]
async fn an_argument_completes_in_the_config_that_is_launched() {
    let small = ("conf/model/small.yaml", "_target_: lib.Model\n");
    let config = "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - model: small\n  - _self_\nmodel:\n  w|\n";
    let mut editor = Editor::new(&[small, ("conf/config.yaml", config)]).await;
    assert_eq!(
        editor.labels().await,
        with_keywords(&["width", "depth", "activation", "bias"])
    );
}

const GROUPS: [(&str, &str); 6] = [
    ("conf/base.yaml", "a: 1\n"),
    ("conf/db/mysql.yaml", "port: 1\n"),
    ("conf/db/postgres.yaml", "port: 2\n"),
    ("conf/db/cloud/aws.yaml", "port: 3\n"),
    ("conf/notes/readme.txt", ""),
    ("conf/exp/one.yaml", "a: 1\n"),
];

async fn defaults_editor(path: &str, text: &str) -> Editor {
    let mut files = GROUPS.to_vec();
    files.push((path, text));
    Editor::new(&files).await
}

#[tokio::test]
async fn the_defaults_list_completes_its_groups_configs_and_options() {
    for run in ["", "# hydrust: run[--main launch:main -cp . -cn config]\n"] {
        for (item, expected) in [
            ("- |", &["base", "db", "exp"][..]),
            ("- d|", &["base", "db", "exp"]),
            ("- override |", &["db", "exp"]),
            ("- db: |", &["mysql", "postgres"]),
            ("- db: my|", &["mysql", "postgres"]),
            ("- override /db@x: |", &["mysql", "postgres"]),
            ("- db: cloud/|", &["aws"]),
            ("- db: [mysql, |]", &["mysql", "postgres"]),
            ("- db:\n    - |", &["mysql", "postgres"]),
            ("- db/|", &["cloud", "mysql", "postgres"]),
            ("- db/cloud: |", &["aws"]),
            ("- nothing: |", &[]),
        ] {
            let text = format!("{run}defaults:\n  {item}\n  - _self_\na: 1\n");
            let mut editor = defaults_editor("conf/config.yaml", &text).await;
            assert_eq!(editor.labels().await, expected, "{run}{item}");
        }
    }
}

#[tokio::test]
async fn the_defaults_list_completes_the_yml_configs_that_the_launch_loads() {
    let launch = |version: &str| {
        format!(
            "import hydra\n\n\n@hydra.main({version}config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n"
        )
    };
    let all = ["mysql", "sqlite.yml"];
    for (version, item, expected) in [
        ("", "- db: |", &all[..]),
        ("version_base=\"1.1\", ", "- db: |", &all),
        ("version_base=None, ", "- db: |", &["mysql"]),
        ("", "- |", &["db", "old"]),
        ("version_base=None, ", "- |", &["db"]),
    ] {
        let text = format!(
            "# hydrust: run[--main yml_launch:main -cp . -cn config]\ndefaults:\n  {item}\n"
        );
        let mut editor = Editor::new(&[
            ("yml_launch.py", &launch(version)),
            ("conf/db/mysql.yaml", "port: 1\n"),
            ("conf/db/sqlite.yml", "port: 2\n"),
            ("conf/old/one.yml", "port: 3\n"),
            ("conf/config.yaml", &text),
        ])
        .await;
        assert_eq!(editor.labels().await, expected, "{version}{item}");
    }
}

#[tokio::test]
async fn an_entry_of_a_group_starts_at_that_group() {
    for (item, expected) in [
        ("- |", &["one"][..]),
        ("- /db: |", &["mysql", "postgres"]),
        ("- ../db: |", &["mysql", "postgres"]),
    ] {
        let text = format!("defaults:\n  {item}\n");
        let mut editor = defaults_editor("conf/exp/two.yaml", &text).await;
        assert_eq!(editor.labels().await, expected, "{item}");
    }
}

#[tokio::test]
async fn a_group_gets_a_colon_and_an_option_does_not() {
    for (item, label, expected) in [
        ("- d|", "db", "  - db: "),
        ("- d|: mysql", "db", "  - db: mysql"),
        ("- db/|", "mysql", "  - db/mysql"),
        ("- db:|", "mysql", "  - db: mysql"),
        ("- db:cloud/|", "aws", "  - db:cloud/aws"),
        ("- db: my|sq", "mysql", "  - db: mysql"),
    ] {
        let text = format!("defaults:\n  {item}\n");
        let mut editor = defaults_editor("conf/config.yaml", &text).await;
        assert_eq!(editor.accept(label).await, expected, "{item}");
    }
}

#[tokio::test]
async fn the_defaults_list_completes_the_configs_of_the_config_store() {
    let launch = "import hydra\nfrom hydra.core.config_store import ConfigStore\n\ncs = ConfigStore.instance()\ncs.store(group=\"db\", name=\"stored\", node={\"port\": 1})\ncs.store(group=\"extra/deep\", name=\"x\", node={\"port\": 1})\n\n\n@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n";
    for (item, expected) in [
        ("- db: |", &["mysql", "stored"][..]),
        ("- |", &["db", "extra"]),
    ] {
        let text = format!(
            "# hydrust: run[--main stored_launch:main -cp . -cn config]\ndefaults:\n  {item}\n"
        );
        let mut editor = Editor::new(&[
            ("stored_launch.py", launch),
            ("conf/db/mysql.yaml", "port: 1\n"),
            ("conf/config.yaml", &text),
        ])
        .await;
        assert_eq!(editor.labels().await, expected, "{item}");
    }
}
