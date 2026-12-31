mod common;

use tower_lsp::lsp_types::*;

use crate::common::files::write_venv;
use crate::common::rename::{position, start, with_files, workspace};
use crate::common::*;

/// The project of <https://github.com/m-lyon/hydra-lsp/issues/176>.
const EXAMPLE: &[(&str, &str)] = &[
    ("my_app/__init__.py", ""),
    (
        "my_app/cli.py",
        "import hydra\n\nfrom my_app.models import Net\n\n\n@hydra.main(version_base=None, config_path=\"../conf\", config_name=\"config\")\ndef main(cfg):\n    print(cfg.db.port)\n",
    ),
    (
        "my_app/models.py",
        "class Adam:\n    def __init__(self, lr=0.1): ...\n\n\nclass Net:\n    def __init__(self, hidden: int, opt: Adam, dropout=0.1):\n        self.hidden = hidden\n",
    ),
    (
        "my_app/use.py",
        "from my_app.models import Net\n\nnet = Net(hidden=1, opt=None)\nother = net.hidden\n",
    ),
    (
        "conf/config.yaml",
        "# hydrust: run[--main my_app.cli:main]\ndefaults:\n  - db: mysql\n  - _self_\nmodel:\n  _target_: my_app.models.Net\n  hidden: 64\n  opt:\n    _target_: my_app.models.Adam\n    lr: 0.1\nurl: ${db.host}:${db.port}\ndb:\n  port: 3307\n",
    ),
    (
        "conf/db/mysql.yaml",
        "host: localhost\nport: 3306\nuser: root\n",
    ),
    ("conf/db/sqlite.yaml", "host: file\nport: 0\n"),
    (
        "conf/experiment/big.yaml",
        "# @package _global_\n# hydrust: run[--main my_app.cli:main +experiment=big]\ndefaults:\n  - override /db: sqlite\nmodel:\n  hidden: 512\n",
    ),
];

/// Each location as `path:line: text`, with the text of the line. A file has no text.
fn described(ctx: &TestContext, mut locations: Vec<Location>) -> Vec<String> {
    // On Windows, the path of an installed file can have the long form of a short folder name.
    let root = ctx.workspace.path().canonicalize().unwrap();
    let full_path = |location: &Location| {
        let path = location.uri.to_file_path().unwrap();
        path.canonicalize().unwrap()
    };
    locations.sort_by_key(full_path);
    let describe = |location: Location| {
        let path = full_path(&location);
        let path = path.strip_prefix(&root).unwrap();
        let path = path.to_str().unwrap().replace('\\', "/");
        let Range { start, end } = location.range;
        if start == end {
            return path;
        }
        let text = ctx.read(&path);
        let line = text.lines().nth(start.line as usize).unwrap();
        format!("{path}:{}: {}", start.line + 1, line.trim())
    };
    locations.into_iter().map(describe).collect()
}

async fn references_with(
    ctx: &mut TestContext,
    path: &str,
    cursor: &str,
    include_declaration: bool,
) -> Vec<String> {
    let text = ctx.read(path);
    ctx.open_document(path, text.clone()).await;
    let params = ReferenceParams {
        text_document_position: ctx.cursor(path, position(&text, cursor)),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: ReferenceContext {
            include_declaration,
        },
    };
    let found = ctx.request::<request::References>(params).await;
    match found {
        Some(found) => described(ctx, found),
        None => vec!["none".to_string()],
    }
}

async fn check(ctx: &mut TestContext, path: &str, cursor: &str, expected: &[&str]) {
    let found = references_with(ctx, path, cursor, true).await;
    assert_eq!(found, expected, "{path} {cursor}");
}

#[tokio::test]
async fn a_key_has_its_places_in_the_configs_and_not_an_untyped_use() {
    let mut ctx = workspace(EXAMPLE, true).await;
    let expected = [
        "conf/config.yaml:11: url: ${db.host}:${db.port}",
        "conf/config.yaml:13: port: 3307",
        "conf/db/mysql.yaml:2: port: 3306",
        "conf/db/sqlite.yaml:2: port: 0",
    ];
    check(&mut ctx, "conf/config.yaml", "db:\n  po|rt", &expected).await;
    check(&mut ctx, "conf/db/sqlite.yaml", "po|rt", &expected).await;
}

#[tokio::test]
async fn a_group_and_an_option_have_their_places() {
    let mut ctx = workspace(EXAMPLE, true).await;
    check(
        &mut ctx,
        "conf/config.yaml",
        "- d|b: mysql",
        &[
            "conf/config.yaml:3: - db: mysql",
            "conf/config.yaml:11: url: ${db.host}:${db.port}",
            "conf/config.yaml:11: url: ${db.host}:${db.port}",
            "conf/config.yaml:12: db:",
            "conf/experiment/big.yaml:4: - override /db: sqlite",
        ],
    )
    .await;
    check(
        &mut ctx,
        "conf/experiment/big.yaml",
        "sql|ite",
        &[
            "conf/db/sqlite.yaml",
            "conf/experiment/big.yaml:4: - override /db: sqlite",
        ],
    )
    .await;
}

#[tokio::test]
async fn a_target_and_an_argument_have_their_places_in_python() {
    let mut ctx = workspace(EXAMPLE, true).await;
    check(
        &mut ctx,
        "conf/config.yaml",
        "models.N|et",
        &[
            "conf/config.yaml:6: _target_: my_app.models.Net",
            "my_app/cli.py:3: from my_app.models import Net",
            "my_app/models.py:5: class Net:",
            "my_app/use.py:1: from my_app.models import Net",
            "my_app/use.py:3: net = Net(hidden=1, opt=None)",
        ],
    )
    .await;
    check(
        &mut ctx,
        "conf/experiment/big.yaml",
        "hid|den",
        &[
            "conf/config.yaml:7: hidden: 64",
            "conf/experiment/big.yaml:6: hidden: 512",
            "my_app/models.py:6: def __init__(self, hidden: int, opt: Adam, dropout=0.1):",
            "my_app/models.py:7: self.hidden = hidden",
            "my_app/use.py:3: net = Net(hidden=1, opt=None)",
        ],
    )
    .await;
}

#[tokio::test]
async fn without_the_declaration_the_definition_in_python_and_the_file_of_an_option_are_left_out() {
    let mut ctx = workspace(EXAMPLE, true).await;
    let found = references_with(&mut ctx, "conf/config.yaml", "models.A|dam", false).await;
    assert_eq!(
        found,
        [
            "conf/config.yaml:9: _target_: my_app.models.Adam",
            "my_app/models.py:6: def __init__(self, hidden: int, opt: Adam, dropout=0.1):",
        ]
    );
    let found = references_with(&mut ctx, "conf/config.yaml", "my|sql", false).await;
    assert_eq!(found, ["conf/config.yaml:3: - db: mysql"]);
}

#[tokio::test]
async fn a_name_of_python_has_its_places_in_the_configs() {
    let mut ctx = workspace(EXAMPLE, true).await;
    let net = ["conf/config.yaml:6: _target_: my_app.models.Net"];
    check(&mut ctx, "my_app/models.py", "class N|et", &net).await;
    check(&mut ctx, "my_app/use.py", "net = N|et(", &net).await;
    let hidden = [
        "conf/config.yaml:7: hidden: 64",
        "conf/experiment/big.yaml:6: hidden: 512",
    ];
    check(&mut ctx, "my_app/models.py", "hid|den: int", &hidden).await;
    check(&mut ctx, "my_app/use.py", "Net(hid|den=1", &hidden).await;
    // A variable and an attribute are not names that a config can use.
    check(&mut ctx, "my_app/use.py", "= n|et.hidden", &["none"]).await;
    check(&mut ctx, "my_app/use.py", "net.hid|den", &["none"]).await;
    check(&mut ctx, "my_app/cli.py", "def ma|in", &[]).await;
}

#[tokio::test]
async fn the_configs_find_a_name_through_each_of_its_modules() {
    let mut ctx = workspace(
        &[
            ("my_app/__init__.py", "from .models import Net, build\n"),
            ("my_app/models.py", "class Net:\n    def create(self): ...\n\n\nclass Deep(Net):\n    def create(self): ...\n\n\ndef build(depth): ...\n"),
            ("a.yaml", "x:\n  _target_: my_app.models.Net\ny:\n  _target_: my_app.models.build\n  depth: 1\n"),
            ("b.yaml", "x:\n  _target_: my_app.Net\ny:\n  _target_: my_app.build\n  depth: 2\nz:\n  _target_: my_app.Net.create\nw:\n  _target_: my_app.models.Deep.create\n"),
            ("c.yaml", "x: my_app.Net\n"),
        ],
        true,
    )
    .await;
    let configs = [
        "a.yaml:2: _target_: my_app.models.Net",
        "b.yaml:2: _target_: my_app.Net",
        "b.yaml:7: _target_: my_app.Net.create",
    ];
    check(&mut ctx, "my_app/models.py", "class N|et", &configs).await;
    let mut all = configs.to_vec();
    all.extend([
        "my_app/__init__.py:1: from .models import Net, build",
        "my_app/models.py:1: class Net:",
        "my_app/models.py:5: class Deep(Net):",
    ]);
    check(&mut ctx, "a.yaml", "models.N|et", &all).await;
    check(&mut ctx, "b.yaml", "x:\n  _target_: my_app.N|et", &all).await;
    check(
        &mut ctx,
        "my_app/models.py",
        "dep|th",
        &["a.yaml:5: depth: 1", "b.yaml:5: depth: 2"],
    )
    .await;
    check(
        &mut ctx,
        "my_app/models.py",
        "class Deep(Net):\n    def cre|ate",
        &[
            "b.yaml:7: _target_: my_app.Net.create",
            "b.yaml:9: _target_: my_app.models.Deep.create",
        ],
    )
    .await;
}

#[tokio::test]
async fn a_name_of_an_installed_package_has_its_places() {
    let mut ctx = with_files(&[
        ("my_app/__init__.py", ""),
        (
            "my_app/use.py",
            "from collections import OrderedDict\nfrom lib.nn import Linear\n\nlayer = Linear(size=1)\n",
        ),
        ("a.yaml", "_target_: lib.nn.Linear\nsize: 1\n"),
        (
            "b.yaml",
            "x:\n  _target_: lib.nn.Linear\n  size: 2\ny:\n  _target_: collections.OrderedDict\n",
        ),
        ("c.yaml", "_target_: collections.OrderedDict\n"),
    ]);
    let nn = "class Linear:\n    def __init__(self, size): ...\n\n\nclass Other(Linear): ...\n";
    write_venv(
        ctx.workspace.path(),
        ".venv",
        &[("lib/__init__.py", ""), ("lib/nn.py", nn)],
    );
    start(&mut ctx, true).await;
    let installed = files::installed(".venv", "lib/nn.py");
    let class = format!("{installed}:1: class Linear:");
    check(
        &mut ctx,
        "a.yaml",
        "nn.Lin|ear",
        &[
            &class,
            "a.yaml:1: _target_: lib.nn.Linear",
            "b.yaml:2: _target_: lib.nn.Linear",
            "my_app/use.py:2: from lib.nn import Linear",
            "my_app/use.py:4: layer = Linear(size=1)",
        ],
    )
    .await;
    let parameter = format!("{installed}:2: def __init__(self, size): ...");
    check(
        &mut ctx,
        "a.yaml",
        "si|ze",
        &[
            &parameter,
            "a.yaml:2: size: 1",
            "b.yaml:3: size: 2",
            "my_app/use.py:4: layer = Linear(size=1)",
        ],
    )
    .await;
    check(
        &mut ctx,
        "c.yaml",
        "Ordered|Dict",
        &[
            "b.yaml:5: _target_: collections.OrderedDict",
            "c.yaml:1: _target_: collections.OrderedDict",
            "my_app/use.py:1: from collections import OrderedDict",
        ],
    )
    .await;
    check(
        &mut ctx,
        "my_app/use.py",
        "= Lin|ear",
        &[
            "a.yaml:1: _target_: lib.nn.Linear",
            "b.yaml:2: _target_: lib.nn.Linear",
        ],
    )
    .await;
}

const STORED: &str = "\
from dataclasses import dataclass, field

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class Db:
    port: int = 1


@dataclass
class Config:
    db: Db = field(default_factory=Db)


cs = ConfigStore.instance()
cs.store(name=\"schema\", node=Config)


@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")
def main(cfg: Config):
    print(cfg.db.port)


def untyped(cfg):
    print(cfg.db.port)
";

#[tokio::test]
async fn a_use_is_listed_if_its_type_gives_the_field() {
    let mut ctx = workspace(
        &[
            ("app.py", STORED),
            (
                "conf/config.yaml",
                "defaults:\n  - schema\n  - _self_\ndb:\n  port: 2\nurl: ${db.port}\n",
            ),
        ],
        true,
    )
    .await;
    let configs = [
        "conf/config.yaml:5: port: 2",
        "conf/config.yaml:6: url: ${db.port}",
    ];
    let mut all = vec!["app.py:9: port: int = 1", "app.py:23: print(cfg.db.port)"];
    all.extend(configs);
    check(&mut ctx, "conf/config.yaml", "po|rt: 2", &all).await;
    check(&mut ctx, "app.py", "po|rt: int", &configs).await;
    check(
        &mut ctx,
        "app.py",
        "Config):\n    print(cfg.db.po|rt",
        &configs,
    )
    .await;
}

#[tokio::test]
async fn the_type_of_the_main_function_gives_the_field_with_no_stored_schema() {
    let typed = "\
from dataclasses import dataclass

import hydra


@dataclass
class Db:
    port: int = 1


@dataclass
class Config:
    db: Db


@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")
def main(cfg: Config):
    print(cfg.db.port)
";
    let files = [
        ("app.py", typed),
        (
            "conf/config.yaml",
            "db:\n  port: 2\nother:\n  port: 3\nurl: ${db.port}\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    let configs = [
        "conf/config.yaml:2: port: 2",
        "conf/config.yaml:5: url: ${db.port}",
    ];
    let mut all = vec!["app.py:8: port: int = 1", "app.py:18: print(cfg.db.port)"];
    all.extend(configs);
    check(&mut ctx, "conf/config.yaml", "po|rt: 2", &all).await;
    check(&mut ctx, "app.py", "cfg.db.po|rt", &configs).await;
    check(
        &mut ctx,
        "conf/config.yaml",
        "po|rt: 3",
        &["conf/config.yaml:4: port: 3"],
    )
    .await;
}

#[tokio::test]
async fn a_name_with_escapes_is_listed_with_the_whole_text() {
    let mut ctx = workspace(
        &[
            ("models.py", "class Net: ...\n"),
            ("a.yaml", "_target_: models.Net\n"),
            ("b.yaml", "_target_: \"models\\x2eNet\"\n"),
        ],
        true,
    )
    .await;
    check(
        &mut ctx,
        "a.yaml",
        "N|et",
        &[
            "a.yaml:1: _target_: models.Net",
            "b.yaml:1: _target_: \"models\\x2eNet\"",
            "models.py:1: class Net: ...",
        ],
    )
    .await;
}

#[tokio::test]
async fn a_name_of_hydra_and_a_file_without_hydra_have_no_references() {
    let mut ctx = workspace(EXAMPLE, true).await;
    ctx.write("compose.yml", "services:\n  web:\n    port: 1\n");
    for (path, cursor) in [
        ("conf/config.yaml", "  _tar|get_: my_app.models.Net"),
        ("conf/config.yaml", "def|aults"),
        ("conf/config.yaml", "_se|lf_"),
        ("conf/config.yaml", "330|7"),
        ("compose.yml", "po|rt"),
    ] {
        check(&mut ctx, path, cursor, &["none"]).await;
        assert_eq!(highlights(&mut ctx, path, cursor).await, ["none"]);
    }
}

#[tokio::test]
async fn the_places_are_those_in_the_text_of_the_editor() {
    let mut ctx = workspace(EXAMPLE, true).await;
    let models = ctx.read("my_app/models.py");
    let edited = format!("import os\n\n{models}");
    ctx.open_document("my_app/models.py", edited.clone()).await;
    let ask = |ctx: &TestContext, path: &str, position| ReferenceParams {
        text_document_position: ctx.cursor(path, position),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: ReferenceContext {
            include_declaration: true,
        },
    };
    let params = ask(&ctx, "my_app/models.py", position(&edited, "class N|et"));
    let found = ctx.request::<request::References>(params).await.unwrap();
    assert_eq!(
        described(&ctx, found),
        ["conf/config.yaml:6: _target_: my_app.models.Net"]
    );

    let config = ctx.read("conf/config.yaml");
    ctx.open_document("conf/config.yaml", config.clone()).await;
    let params = ask(&ctx, "conf/config.yaml", position(&config, "models.N|et"));
    let found = ctx.request::<request::References>(params).await.unwrap();
    let uri = ctx.doc_uri("my_app/models.py");
    let lines = found.iter().filter(|it| it.uri == uri);
    let lines: Vec<u32> = lines.map(|it| it.range.start.line).collect();
    assert_eq!(lines, [line_with(&edited, "class Net")]);
}

#[tokio::test]
async fn a_python_string_of_several_parts_is_listed_only_from_a_config_and_moves_with_the_editor() {
    let app = STORED.replace(
        "    db: Db = field(default_factory=Db)\n",
        "    db: Db = field(default_factory=Db)\n    url: str = (\n        \"http://\"\n        \":${db.port}\"\n    )\n",
    );
    let config = "defaults:\n  - schema\n  - _self_\ndb:\n  port: 2\n";
    let mut ctx = workspace(&[("app.py", &app), ("conf/config.yaml", config)], true).await;
    let configs = ["conf/config.yaml:5: port: 2"];
    check(&mut ctx, "app.py", "po|rt: int", &configs).await;

    let edited = format!("import os\n\n{app}");
    ctx.change_document("app.py", 2, edited.clone()).await;
    ctx.open_document("conf/config.yaml", config.to_string())
        .await;
    let params = ReferenceParams {
        text_document_position: ctx.cursor("conf/config.yaml", position(config, "po|rt")),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: ReferenceContext {
            include_declaration: true,
        },
    };
    let found = ctx.request::<request::References>(params).await.unwrap();
    let uri = ctx.doc_uri("app.py");
    let ranges = found.iter().filter(|it| it.uri == uri).map(|it| it.range);
    let several: Vec<_> = ranges
        .filter(|range| range.start.line != range.end.line)
        .map(|range| (range.start.line, range.end.line))
        .collect();
    let first = line_with(&edited, "\"http://");
    assert_eq!(several, [(first, first + 1)]);
}

/// The text of each line with a highlight, with the highlight in brackets.
async fn highlights(ctx: &mut TestContext, path: &str, cursor: &str) -> Vec<String> {
    let text = ctx.read(path);
    ctx.open_document(path, text.clone()).await;
    let params = DocumentHighlightParams {
        text_document_position_params: ctx.cursor(path, position(&text, cursor)),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let found = ctx
        .request::<request::DocumentHighlightRequest>(params)
        .await;
    let Some(found) = found else {
        return vec!["none".to_string()];
    };
    let marked = |highlight: DocumentHighlight| {
        let Range { start, end } = highlight.range;
        let line = text.lines().nth(start.line as usize).unwrap();
        let (before, rest) = line.split_at(start.character as usize);
        let (name, after) = rest.split_at((end.character - start.character) as usize);
        format!("{before}[{name}]{after}").trim().to_string()
    };
    found.into_iter().map(marked).collect()
}

#[tokio::test]
async fn a_highlight_has_the_places_of_the_document() {
    let mut ctx = workspace(EXAMPLE, true).await;
    for (path, cursor, expected) in [
        (
            "conf/config.yaml",
            "db:\n  po|rt",
            &["url: ${db.host}:${db.[port]}", "[port]: 3307"][..],
        ),
        (
            "conf/config.yaml",
            "- d|b: mysql",
            &[
                "- [db]: mysql",
                "url: ${[db].host}:${db.port}",
                "url: ${db.host}:${[db].port}",
                "[db]:",
            ],
        ),
        (
            "conf/config.yaml",
            "my_app.mod|els.Net",
            &[
                "_target_: my_app.[models].Net",
                "_target_: my_app.[models].Adam",
            ],
        ),
        ("conf/db/mysql.yaml", "po|rt", &["[port]: 3306"]),
    ] {
        let found = highlights(&mut ctx, path, cursor).await;
        assert_eq!(found, expected, "{path} {cursor}");
    }
}

#[tokio::test]
async fn a_highlight_uses_the_launch_that_loads_the_document() {
    let mut ctx = workspace(EXAMPLE, true).await;
    ctx.write("conf/db/mysql.yaml", "port: 3306\nurl: x:${db.port}\n");
    let config = ctx.read("conf/config.yaml");
    ctx.open_document("conf/config.yaml", config).await;
    assert_eq!(
        highlights(&mut ctx, "conf/db/mysql.yaml", "po|rt: 3306").await,
        ["[port]: 3306", "url: x:${db.[port]}"]
    );
}

/// Whether the server asks a client that can register it for references in Python files.
async fn registers_python_references(settings: serde_json::Value) -> bool {
    let mut ctx = with_files(&[]);
    let mut params = ctx.initialize_params(Default::default(), Some(settings));
    let text_document = params.capabilities.text_document.as_mut().unwrap();
    text_document.references = Some(DynamicRegistrationClientCapabilities {
        dynamic_registration: Some(true),
    });
    ctx.request::<request::Initialize>(params).await;
    ctx.notify::<notification::Initialized>(InitializedParams {})
        .await;
    let mut is_registered = false;
    let is_last = |message: &serde_json::Value| {
        message["method"] == "client/registerCapability"
            || message["params"]["message"] == "Hydrust Server initialized"
    };
    for message in ctx.recv_until(is_last).await {
        for registration in message["params"]["registrations"]
            .as_array()
            .into_iter()
            .flatten()
        {
            assert_eq!(registration["method"], "textDocument/references");
            assert_eq!(
                registration["registerOptions"]["documentSelector"],
                serde_json::json!([{ "scheme": "file", "pattern": "**/*.{py,pyi}" }])
            );
            is_registered = true;
        }
    }
    is_registered
}

#[tokio::test]
async fn references_in_python_files_are_registered_if_they_are_on() {
    assert!(registers_python_references(serde_json::json!({})).await);
    let off = serde_json::json!({ "enableReferences": false });
    assert!(!registers_python_references(off).await);
}

#[tokio::test]
async fn the_toggle_turns_off_references_and_highlights() {
    let mut ctx = with_files(EXAMPLE);
    ctx.initialize_with_settings(serde_json::json!({ "enableReferences": false }))
        .await;
    check(&mut ctx, "conf/config.yaml", "models.N|et", &["none"]).await;
    check(&mut ctx, "my_app/models.py", "class N|et", &["none"]).await;
    let found = highlights(&mut ctx, "conf/config.yaml", "models.N|et").await;
    assert_eq!(found, ["none"]);
}
