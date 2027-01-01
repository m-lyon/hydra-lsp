mod common;

use tower_lsp::lsp_types::*;

use crate::common::files::{LAUNCHER, PROJECT, write_venv};
use crate::common::rename::{rename, shown, start, start_with, with_files, workspace};
use crate::common::*;

/// `(path, cursor, new name)`, and the changes.
type Case<'a> = ((&'a str, &'a str, &'a str), &'a [&'a str]);

async fn check(ctx: &mut TestContext, cases: &[Case<'_>]) {
    for ((path, cursor, new_name), expected) in cases {
        let found = rename(ctx, path, cursor, new_name).await;
        assert_eq!(found.unwrap(), *expected, "{path} {cursor}");
    }
}

async fn check_error(ctx: &mut TestContext, path: &str, cursor: &str, new_name: &str, text: &str) {
    let error = rename(ctx, path, cursor, new_name).await.expect_err(cursor);
    assert!(error.contains(text), "{cursor}: {error}");
}

const MODELS: &str = "\
class Net:
    def __init__(self, lr, size=1):
        self.lr = lr
        self.size = size

    @classmethod
    def create(cls, lr):
        return cls(lr=lr)


class Deep(Net):
    @classmethod
    def create(cls, lr):
        return super().create(lr)


def build(depth):
    return depth
";

#[tokio::test]
async fn a_target_changes_with_the_code() {
    let mut ctx = workspace(
        &[
            ("my_app/__init__.py", "from .models import Net as Net, build\n\n__all__ = [\"Net\", \"build\"]\n"),
            ("my_app/models.py", MODELS),
            (
                "my_app/use.py",
                "from my_app import Net\nfrom my_app.models import Net as Alias, build\n\nnet: \"Net\" = Net(lr=1)\nother = Alias(1)\npath = \"my_app.models.Net\"\nconfig = {\"_target_\": \"my_app.Net\"}\n\ndef run(net, text: str):\n    net.create(1)\n    text.create(1)\n    net.build(2)\n",
            ),
            ("a.yaml", "net:\n  _target_: my_app.models.Net\n  lr: 1\n"),
            (
                "b.yaml",
                "x:\n  _target_: \"my_app.Net.create\"\n  lr: 1\ny:\n  _target_: hydra.utils.get_class\n  path: my_app.Net\nz: my_app.Net\n",
            ),
            ("c.yaml", "_target_: my_app.models.Deep.create\nlr: 2\n"),
            ("d.yaml", "_target_: my_app.use.Alias\nlr: 2\n"),
            ("e.yaml", "_target_: my_app.build\ndepth: 2\n"),
        ],
        true,
    )
    .await;
    check(
        &mut ctx,
        &[
            (
                ("a.yaml", "models.N|et", "Model"),
                &[
                    "a.yaml:2: _target_: my_app.models.Model",
                    "b.yaml:2: _target_: \"my_app.Model.create\"",
                    "b.yaml:6: path: my_app.Model",
                    "b.yaml:7: z: my_app.Model (?)",
                    "my_app/__init__.py:1: from .models import Model as Model, build",
                    "my_app/__init__.py:3: __all__ = [\"Model\", \"build\"]",
                    "my_app/models.py:1: class Model:",
                    "my_app/models.py:11: class Deep(Model):",
                    "my_app/use.py:1: from my_app import Model",
                    "my_app/use.py:2: from my_app.models import Model as Alias, build",
                    "my_app/use.py:4: net: \"Model\" = Model(lr=1)",
                    "my_app/use.py:6: path = \"my_app.models.Model\" (?)",
                    "my_app/use.py:7: config = {\"_target_\": \"my_app.Model\"}",
                ],
            ),
            (
                ("d.yaml", "Al|ias", "Other"),
                &[
                    "d.yaml:1: _target_: my_app.use.Other",
                    "my_app/use.py:2: from my_app.models import Net as Other, build",
                    "my_app/use.py:5: other = Other(1)",
                ],
            ),
            (
                ("c.yaml", "crea|te", "make"),
                &[
                    "b.yaml:2: _target_: \"my_app.Net.make\"",
                    "c.yaml:1: _target_: my_app.models.Deep.make",
                    "my_app/models.py:7: def make(cls, lr):",
                    "my_app/models.py:13: def make(cls, lr):",
                    "my_app/models.py:14: return super().make(lr)",
                    "my_app/use.py:10: net.make(1) (?)",
                ],
            ),
            (
                ("e.yaml", "dep|th", "size"),
                &[
                    "e.yaml:2: size: 2",
                    "my_app/models.py:17: def build(size):",
                    "my_app/models.py:18: return size",
                ],
            ),
        ],
    )
    .await;
    // The import and `__all__` give the name to other modules.
    let found = rename(&mut ctx, "b.yaml", "my_app.N|et.create", "Model").await;
    assert_eq!(found.unwrap().len(), 13);
    for (path, cursor, new_name, message) in [
        (
            "a.yaml",
            "mod|els",
            "nets",
            "hydrust does not rename modules",
        ),
        (
            "a.yaml",
            "models.N|et",
            "my-net",
            "`my-net` is not a valid name in Python",
        ),
        (
            "a.yaml",
            "models.N|et",
            "class",
            "`class` is not a valid name in Python",
        ),
        (
            "a.yaml",
            "models.N|et",
            "Deep",
            "my_app/models.py:1 already uses the name `Deep`",
        ),
        (
            "a.yaml",
            "|lr",
            "size",
            "my_app/models.py:4 already uses the name `size`",
        ),
    ] {
        check_error(&mut ctx, path, cursor, new_name, message).await;
    }
}

#[tokio::test]
async fn an_argument_changes_in_the_code_and_in_each_config_that_gives_it() {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let mut ctx = workspace(
        &[
            ("launch.py", &launcher),
            ("hydrust.toml", PROJECT),
            ("my_app/__init__.py", ""),
            ("my_app/models.py", MODELS),
            (
                "my_app/base.py",
                "from my_app.models import Net\n\nclass Wide(Net):\n    def __init__(self, width, **kwargs):\n        super().__init__(**kwargs)\n\nWide(1, lr=2)\nNet(lr=2)\n",
            ),
            (
                "conf/config.yaml",
                "defaults:\n  - net: small\n  - _self_\nlr: 3\nname: ${net.lr}-${lr}\n",
            ),
            ("conf/net/small.yaml", "_target_: my_app.models.Net\nlr: 1\n"),
            ("conf/net/wide.yaml", "_target_: my_app.base.Wide\nwidth: 1\nlr: 1\n"),
            ("other.yaml", "a:\n  _target_: my_app.models.Net\n  lr: 5\nb:\n  lr: 6\n"),
        ],
        true,
    )
    .await;
    check(
        &mut ctx,
        &[
            (
                ("conf/net/small.yaml", "|lr", "rate"),
                &[
                    "conf/config.yaml:5: name: ${net.rate}-${lr}",
                    "conf/net/small.yaml:2: rate: 1",
                    "conf/net/wide.yaml:3: rate: 1",
                    "my_app/base.py:7: Wide(1, rate=2) (?)",
                    "my_app/base.py:8: Net(rate=2)",
                    "my_app/models.py:2: def __init__(self, rate, size=1):",
                    "my_app/models.py:3: self.lr = rate",
                    "my_app/models.py:8: return cls(rate=lr)",
                    "other.yaml:3: rate: 5",
                ],
            ),
            (("other.yaml", "|lr: 6", "rate"), &["other.yaml:5: rate: 6"]),
        ],
    )
    .await;
}

#[tokio::test]
async fn an_argument_changes_in_each_overload() {
    let pair = "from typing import overload\n\n@overload\ndef f(a: int) -> int: ...\n@overload\ndef f(a: int, b: str) -> str: ...\ndef f(a, b=None): ...\n";
    let files = [("pair.py", pair), ("a.yaml", "_target_: pair.f\nb: x\n")];
    let mut ctx = workspace(&files, true).await;
    check(
        &mut ctx,
        &[(
            ("a.yaml", "|b: x", "text"),
            &[
                "a.yaml:2: text: x",
                "pair.py:6: def f(a: int, text: str) -> str: ...",
                "pair.py:7: def f(a, text=None): ...",
            ],
        )],
    )
    .await;
}

#[tokio::test]
async fn an_argument_changes_in_the_branch_that_has_it() {
    let models = "import sys\n\nif len(sys.argv) > 1:\n    class Net:\n        def __init__(self, first): ...\nelse:\n    class Net:\n        def __init__(self, second): ...\n";
    let mut ctx = workspace(
        &[
            ("models.py", models),
            ("a.yaml", "_target_: models.Net\nfirst: 1\n"),
            ("b.yaml", "_target_: models.Net\nsecond: 1\n"),
        ],
        true,
    )
    .await;
    check(
        &mut ctx,
        &[
            (
                ("a.yaml", "fir|st", "one"),
                &[
                    "a.yaml:2: one: 1",
                    "models.py:5: def __init__(self, one): ...",
                ],
            ),
            (
                ("b.yaml", "sec|ond", "two"),
                &[
                    "b.yaml:2: two: 1",
                    "models.py:8: def __init__(self, two): ...",
                ],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_parameter_can_get_the_name_of_an_unused_module_variable() {
    let code = "rate = 0.1\n\nclass Net:\n    def __init__(self, lr):\n        self.lr = lr\n\nclass Head:\n    def __init__(self, lr):\n        self.lr = lr * rate\n";
    let files = [
        ("my_app.py", code),
        ("a.yaml", "_target_: my_app.Net\nlr: 1\n"),
        ("b.yaml", "_target_: my_app.Head\nlr: 1\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "|lr", "rate").await;
    let expected = [
        "a.yaml:2: rate: 1",
        "my_app.py:4: def __init__(self, rate):",
        "my_app.py:5: self.lr = rate",
    ];
    assert_eq!(found.unwrap(), expected);
    let text = "my_app.py:9 already uses the name `rate`";
    check_error(&mut ctx, "b.yaml", "|lr", "rate", text).await;
}

#[tokio::test]
async fn a_forwarded_argument_of_a_function_needs_confirmation() {
    let files = [
        (
            "my_app.py",
            "from hydra.utils import instantiate\n\ndef build(depth): ...\n\ndef run(cfg):\n    instantiate(cfg.net, depth=3)\n",
        ),
        ("a.yaml", "_target_: my_app.build\ndepth: 2\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "|depth", "size").await;
    let expected = [
        "a.yaml:2: size: 2",
        "my_app.py:3: def build(size): ...",
        "my_app.py:6: instantiate(cfg.net, size=3) (?)",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn an_argument_of_an_untyped_callee_needs_confirmation() {
    let files = [
        (
            "my_app.py",
            "class Opt:\n    def __init__(self, lr): ...\n    def fit(self, steps): ...\n\ndef known(lr, steps): ...\n\ndef run(factory, net):\n    factory(lr=1)\n    net.fit(steps=1)\n    factory()(lr=2)\n    known(lr=1, steps=1)\n",
        ),
        ("a.yaml", "_target_: my_app.Opt\n_partial_: true\nlr: 1\n"),
        ("b.yaml", "_target_: my_app.Opt.fit\nsteps: 1\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    check(
        &mut ctx,
        &[
            (
                ("a.yaml", "|lr", "rate"),
                &[
                    "a.yaml:3: rate: 1",
                    "my_app.py:2: def __init__(self, rate): ...",
                    "my_app.py:8: factory(rate=1) (?)",
                    "my_app.py:10: factory()(rate=2) (?)",
                ],
            ),
            (
                ("b.yaml", "|steps", "epochs"),
                &[
                    "b.yaml:2: epochs: 1",
                    "my_app.py:3: def fit(self, epochs): ...",
                    "my_app.py:9: net.fit(epochs=1) (?)",
                ],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn an_argument_in_a_dictionary_with_a_target_needs_confirmation() {
    let files = [
        (
            "my_app.py",
            "from hydra.utils import instantiate\n\nclass Net:\n    def __init__(self, lr): ...\n\ninstantiate({\"_target_\": \"my_app.Net\", \"lr\": 1})\nother = {\"lr\": 1}\ninstantiate(dict(_target_=\"my_app.Net\", lr=1))\nplain = dict(lr=1)\n",
        ),
        ("a.yaml", "_target_: my_app.Net\nlr: 1\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "|lr", "rate").await;
    let expected = [
        "a.yaml:2: rate: 1",
        "my_app.py:4: def __init__(self, rate): ...",
        "my_app.py:6: instantiate({\"_target_\": \"my_app.Net\", \"rate\": 1}) (?)",
        "my_app.py:8: instantiate(dict(_target_=\"my_app.Net\", rate=1)) (?)",
    ];
    assert_eq!(found.unwrap(), expected);
}

const UNSELECTED: &str = "\
from dataclasses import dataclass, replace

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class MySQL:
    port: int = 3306


@dataclass
class Postgres:
    port: int = 5432


@dataclass
class Schema:
    port: int = 1


@dataclass
class Server:
    port: int = 80


cs = ConfigStore.instance()
cs.store(group=\"db\", name=\"mysql\", node=MySQL)
cs.store(group=\"db\", name=\"postgres\", node=Postgres)
cs.store(group=\"db\", name=\"file\", node=Schema)
cs.store(group=\"server\", name=\"apache\", node=Server)
cs.store(group=\"server\", name=\"nginx\", node=Server)


@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")
def main(cfg):
    replace(MySQL(), port=2)
";

#[tokio::test]
async fn a_field_changes_in_the_stored_options_that_no_launch_selects() {
    let files = [
        ("app.py", UNSELECTED),
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - server: apache\nurl: ${db.port}\n",
        ),
        ("conf/db/file.yaml", "host: a\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "conf/config.yaml", "db.po|rt", "number").await;
    let expected = [
        "app.py:9: number: int = 3306",
        "app.py:14: number: int = 5432",
        "app.py:19: number: int = 1",
        "app.py:37: replace(MySQL(), number=2) (?)",
        "conf/config.yaml:4: url: ${db.number}",
    ];
    assert_eq!(found.unwrap(), expected);
}

const STORED: &str = "\
from dataclasses import dataclass, field

import hydra
from hydra.core.config_store import ConfigStore


@dataclass
class Db:
    port: int = 1


@dataclass
class MySQL(Db):
    port: int = 3306


@dataclass
class Config:
    defaults: list = field(default_factory=lambda: [{\"db\": \"mysql\"}])
    db: Db = field(default_factory=Db)


cs = ConfigStore.instance()
cs.store(name=\"config\", node=Config)
cs.store(group=\"db\", name=\"mysql\", node=MySQL(port=1))
cs.store(\"plain\", {\"port\": 2}, group=\"db\")


@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")
def main(cfg: Config):
    print(cfg.db.port, cfg.db)
    untyped(cfg)


def untyped(cfg):
    print(cfg.db.port, cfg[\"db\"][\"port\"], cfg.server.port, getattr(cfg.db, \"port\"))
    print(f\"db.port={cfg}\", {\"port\": 1})
    OmegaConf.update(cfg, \"db.port\", OmegaConf.create({\"db\": {\"port\": 1}}))
";

#[tokio::test]
async fn the_names_of_a_stored_config_change() {
    let mut ctx = workspace(
        &[
            ("app.py", STORED),
            (
                "test_app.py",
                "import app\nfrom hydra import compose, initialize\n\ndef test():\n    with initialize(version_base=None, config_path=\"conf\"):\n        compose(\"config\", overrides=[\"db=plain\"])\n        compose(\"config\", overrides=[\"db.port=1\"])\n",
            ),
            ("conf/extra.yaml", "defaults:\n  - config\n  - _self_\nserver:\n  port: 80\nurl: ${db.port}\n"),
        ],
        true,
    )
    .await;
    check(
        &mut ctx,
        &[
            (
                ("conf/extra.yaml", "db.po|rt", "number"),
                &[
                    "app.py:9: number: int = 1",
                    "app.py:14: number: int = 3306",
                    "app.py:25: cs.store(group=\"db\", name=\"mysql\", node=MySQL(number=1))",
                    "app.py:26: cs.store(\"plain\", {\"number\": 2}, group=\"db\")",
                    "app.py:31: print(cfg.db.number, cfg.db)",
                    "app.py:36: print(cfg.db.number, cfg[\"db\"][\"number\"], cfg.server.port, getattr(cfg.db, \"number\")) (?)",
                    "app.py:37: print(f\"db.number={cfg}\", {\"port\": 1}) (?)",
                    "app.py:38: OmegaConf.update(cfg, \"db.number\", OmegaConf.create({\"db\": {\"number\": 1}})) (?)",
                    "conf/extra.yaml:6: url: ${db.number}",
                    "test_app.py:7: compose(\"config\", overrides=[\"db.number=1\"])",
                ],
            ),
            (
                ("conf/extra.yaml", "- con|fig", "main"),
                &[
                    "app.py:24: cs.store(name=\"main\", node=Config)",
                    "app.py:29: @hydra.main(version_base=None, config_path=\"conf\", config_name=\"main\")",
                    "conf/extra.yaml:2: - main",
                    "test_app.py:6: compose(\"main\", overrides=[\"db=plain\"])",
                    "test_app.py:7: compose(\"main\", overrides=[\"db.port=1\"])",
                ],
            ),
            (
                ("conf/extra.yaml", "d|b.port", "database"),
                &[
                    "app.py:19: defaults: list = field(default_factory=lambda: [{\"database\": \"mysql\"}])",
                    "app.py:20: database: Db = field(default_factory=Db)",
                    "app.py:25: cs.store(group=\"database\", name=\"mysql\", node=MySQL(port=1))",
                    "app.py:26: cs.store(\"plain\", {\"port\": 2}, group=\"database\")",
                    "app.py:31: print(cfg.database.port, cfg.database)",
                    "app.py:36: print(cfg.database.port, cfg[\"database\"][\"port\"], cfg.server.port, getattr(cfg.database, \"port\")) (?)",
                    "app.py:37: print(f\"database.port={cfg}\", {\"port\": 1}) (?)",
                    "app.py:38: OmegaConf.update(cfg, \"database.port\", OmegaConf.create({\"database\": {\"port\": 1}})) (?)",
                    "conf/extra.yaml:6: url: ${database.port}",
                    "test_app.py:6: compose(\"config\", overrides=[\"database=plain\"])",
                    "test_app.py:7: compose(\"config\", overrides=[\"database.port=1\"])",
                ],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_positional_argument_of_a_stored_dataclass_stays() {
    let code = "\
from dataclasses import dataclass

from hydra.core.config_store import ConfigStore

port = 1
KEY = \"size\"

@dataclass
class Db:
    host: str = \"a\"
    name: str = \"b\"
    port: int = 2

cs = ConfigStore.instance()
cs.store(group=\"db\", name=\"one\", node=Db(\"localhost\", (\"name\"), port))
cs.store(group=\"db\", name=\"two\", node=Db(host=\"c\"))
cs.store(group=\"a\", name=\"one\", node={(\"size\"): 1})
cs.store(group=\"b\", name=\"one\", node={KEY: 1})
cs.store(group=\"c\", name=\"one\", node=dict(size=1))
cs.store(group=\"d\", name=\"one\", node={r\"raw\": 1})
";
    let launcher = LAUNCHER.replace("VERSION", "None");
    let launcher = format!("import app\n{launcher}");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", PROJECT),
        ("app.py", code),
        (
            "conf/config.yaml",
            "defaults:\n  - db: one\n  - a: one\n  - b: one\n  - c: one\n  - d: one\nurl: ${db.host}-${db.name}-${db.port}\nsizes: ${a.size}-${b.size}-${c.size}-${d.raw}\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    check(
        &mut ctx,
        &[
            (
                ("conf/config.yaml", "db.ho|st", "server"),
                &[
                    "app.py:10: server: str = \"a\"",
                    "app.py:16: cs.store(group=\"db\", name=\"two\", node=Db(server=\"c\"))",
                    "conf/config.yaml:7: url: ${db.server}-${db.name}-${db.port}",
                ],
            ),
            (
                ("conf/config.yaml", "db.na|me", "title"),
                &[
                    "app.py:11: title: str = \"b\"",
                    "conf/config.yaml:7: url: ${db.host}-${db.title}-${db.port}",
                ],
            ),
            (
                ("conf/config.yaml", "db.po|rt", "number"),
                &[
                    "app.py:12: number: int = 2",
                    "conf/config.yaml:7: url: ${db.host}-${db.name}-${db.number}",
                ],
            ),
            (
                ("conf/config.yaml", "a.si|ze", "width"),
                &[
                    "app.py:17: cs.store(group=\"a\", name=\"one\", node={(\"width\"): 1})",
                    "conf/config.yaml:8: sizes: ${a.width}-${b.size}-${c.size}-${d.raw}",
                ],
            ),
            (
                ("conf/config.yaml", "b.si|ze", "width"),
                &[
                    "app.py:6: KEY = \"width\"",
                    "app.py:17: cs.store(group=\"a\", name=\"one\", node={(\"width\"): 1}) (?)",
                    "conf/config.yaml:8: sizes: ${a.size}-${b.width}-${c.size}-${d.raw}",
                ],
            ),
            (
                ("conf/config.yaml", "c.si|ze", "width"),
                &[
                    "app.py:17: cs.store(group=\"a\", name=\"one\", node={(\"width\"): 1}) (?)",
                    "app.py:19: cs.store(group=\"c\", name=\"one\", node=dict(width=1))",
                    "conf/config.yaml:8: sizes: ${a.size}-${b.size}-${c.width}-${d.raw}",
                ],
            ),
        ],
    )
    .await;
    let quotes = "hydrust cannot change `raw` at app.py:20, because of its quotes or escapes";
    check_error(&mut ctx, "conf/config.yaml", "d.r|aw", "width", quotes).await;
}

#[tokio::test]
async fn an_option_cannot_get_the_name_of_another_config() {
    let files = [
        ("app.py", STORED),
        ("conf/extra.yaml", "defaults:\n  - db: mysql\n"),
        ("conf/more.yaml", "defaults:\n  - db: local\n"),
        ("conf/typo.yaml", "defaults:\n  - db: absent\n"),
        ("conf/db/other.yaml", "port: 3\n"),
        ("conf/db/local.yaml", "port: 4\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let stored = "The call at app.py:26 already stores `db/plain`";
    let file = "`conf/db/other.yaml` already exists";
    for (path, cursor, new_name, message) in [
        ("conf/extra.yaml", "my|sql", "plain", stored),
        ("conf/extra.yaml", "my|sql", "other", file),
        ("conf/more.yaml", "lo|cal", "plain", stored),
    ] {
        check_error(&mut ctx, path, cursor, new_name, message).await;
    }
    check(
        &mut ctx,
        &[
            (
                ("conf/extra.yaml", "my|sql", "maria"),
                &[
                    "app.py:19: defaults: list = field(default_factory=lambda: [{\"db\": \"maria\"}])",
                    "app.py:25: cs.store(group=\"db\", name=\"maria\", node=MySQL(port=1))",
                    "conf/extra.yaml:2: - db: maria",
                ],
            ),
            (("conf/extra.yaml", "my|sql", "mysql"), &[]),
            (
                ("conf/typo.yaml", "ab|sent", "plain"),
                &["conf/typo.yaml:2: - db: plain"],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_group_cannot_get_the_name_of_another_group() {
    let code = "from hydra.core.config_store import ConfigStore\n\ncs = ConfigStore.instance()\ncs.store(group=\"db\", name=\"mysql\", node={\"port\": 1})\ncs.store(group=\"server\", name=\"mysql\", node={\"port\": 2})\ncs.store(group=GROUP, name=\"mysql\", node={})\n";
    let launcher = LAUNCHER.replace("VERSION", "None");
    let files = [
        ("launch.py", format!("import app\n{launcher}")),
        ("hydrust.toml", PROJECT.to_string()),
        ("app.py", code.to_string()),
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - disk: a\n".to_string(),
        ),
        ("conf/typo.yaml", "defaults:\n  - absent: a\n".to_string()),
        ("conf/disk/a.yaml", "size: 1\n".to_string()),
        ("conf/cache/a.yaml", "size: 1\n".to_string()),
    ];
    let files = files.each_ref().map(|(path, text)| (*path, text.as_str()));
    let mut ctx = workspace(&files, true).await;
    let stored = "The call at app.py:5 already stores `server`";
    for (path, cursor, new_name, message) in [
        ("conf/config.yaml", "d|b: mysql", "server", stored),
        ("conf/config.yaml", "di|sk", "server", stored),
        (
            "conf/config.yaml",
            "d|b: mysql",
            "cache",
            "`conf/cache` already exists",
        ),
    ] {
        check_error(&mut ctx, path, cursor, new_name, message).await;
    }
    check(
        &mut ctx,
        &[
            (
                ("conf/config.yaml", "d|b: mysql", "database"),
                &[
                    "app.py:4: cs.store(group=\"database\", name=\"mysql\", node={\"port\": 1})",
                    "conf/config.yaml:2: - database: mysql",
                ],
            ),
            (
                ("conf/typo.yaml", "ab|sent", "server"),
                &["conf/typo.yaml:2: - server: a"],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_key_with_no_valid_python_name_stays_in_the_code() {
    let files = [
        ("my_app.py", "def run(cfg):\n    print(cfg.db.port)\n"),
        (
            "a.yaml",
            "defaults:\n  - _self_\ndb:\n  port: 1\nurl: ${db.port}\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    let message = "hydrust did not change `port` at my_app.py:2, because it does not know what it names there.";
    for new_name in ["my-port", "lambda"] {
        let found = rename(&mut ctx, "a.yaml", "|port: 1", new_name).await;
        let expected = [
            format!("a.yaml:4: {new_name}: 1"),
            format!("a.yaml:5: url: ${{db.{new_name}}}"),
        ];
        assert_eq!(found.unwrap(), expected);
        assert_eq!(shown(&mut ctx).await, [message]);
        ctx.shown.clear();
    }
    let found = rename(&mut ctx, "a.yaml", "|port: 1", "number").await;
    assert_eq!(found.unwrap()[2], "my_app.py:2: print(cfg.db.number) (?)");
}

#[tokio::test]
async fn a_name_of_an_installed_package_stays() {
    let mut ctx = with_files(&[
        (
            "my_app.py",
            "from lib.nn import Linear\n\nclass Head(Linear): ...\n",
        ),
        ("a.yaml", "_target_: lib.nn.Linear\nbias: 1\n"),
        ("b.yaml", "_target_: my_app.Head\nbias: 1\n"),
        ("c.yaml", "_target_: my_app.Linear\n"),
    ]);
    let package = [
        ("lib/__init__.py", ""),
        (
            "lib/nn.py",
            "class Linear:\n    def __init__(self, bias): ...\n",
        ),
    ];
    write_venv(ctx.workspace.path(), ".venv", &package);
    start(&mut ctx, true).await;
    for (path, cursor) in [
        ("a.yaml", "Lin|ear"),
        ("a.yaml", "bi|as"),
        ("b.yaml", "bi|as"),
        ("c.yaml", "Lin|ear"),
    ] {
        check_error(
            &mut ctx,
            path,
            cursor,
            "new",
            "is not a file of the workspace",
        )
        .await;
    }
}

#[tokio::test]
async fn a_super_call_of_an_installed_base_class_stays() {
    let mut ctx = with_files(&[
        (
            "my_app.py",
            "from lib import LibModel\n\nclass Model(LibModel):\n    @classmethod\n    def load(cls):\n        return super().load()\n",
        ),
        ("a.yaml", "_target_: my_app.Model.load\n"),
    ]);
    let library = "class LibModel:\n    @classmethod\n    def load(cls): ...\n";
    write_venv(
        ctx.workspace.path(),
        ".venv",
        &[("lib/__init__.py", library)],
    );
    start(&mut ctx, true).await;
    let found = rename(&mut ctx, "a.yaml", "lo|ad", "read").await;
    let expected = [
        "a.yaml:1: _target_: my_app.Model.read",
        "my_app.py:5: def read(cls):",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn a_target_that_names_nothing_changes_in_the_configs() {
    let files = [
        ("my_app.py", "class Model: ...\n"),
        ("a.yaml", "_target_: my_app.Net\n"),
        (
            "b.yaml",
            "x:\n  _target_: my_app.Net\ny:\n  _target_: my_app.Net2\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    let expected = [
        "a.yaml:1: _target_: my_app.Model",
        "b.yaml:2: _target_: my_app.Model",
    ];
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn a_python_file_with_unsaved_changes_stops_the_rename() {
    let files = [
        ("my_app.py", "class Net: ...\n"),
        ("a.yaml", "_target_: my_app.Net\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    ctx.open_document("my_app.py", "class Net: ...\n\n").await;
    check_error(
        &mut ctx,
        "a.yaml",
        "N|et",
        "Model",
        "Save `my_app.py` first",
    )
    .await;

    ctx.close_document("my_app.py").await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    let expected = [
        "a.yaml:1: _target_: my_app.Model",
        "my_app.py:1: class Model: ...",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn a_stub_with_unsaved_changes_stops_the_rename() {
    let files = [
        ("my_app.py", "class Net: ...\n"),
        ("types.pyi", "from my_app import Net\n"),
        ("a.yaml", "_target_: my_app.Net\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    ctx.open_document("types.pyi", "\nfrom my_app import Net\n")
        .await;
    let text = "Save `types.pyi` first";
    check_error(&mut ctx, "a.yaml", "N|et", "Model", text).await;

    ctx.close_document("types.pyi").await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    let expected = [
        "a.yaml:1: _target_: my_app.Model",
        "my_app.py:1: class Model: ...",
        "types.pyi:1: from my_app import Model",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn a_name_that_a_stub_defines_stays() {
    let models = "class Net:\n    def __init__(self, lr): ...\n";
    let files = [
        (
            "my_app/__init__.py",
            "from .models import Net as Alias\nfrom .plain import Plain\n",
        ),
        (
            "my_app/__init__.pyi",
            "from .models import Net as Alias\nfrom .plain import Plain as Plain\n",
        ),
        ("my_app/models.py", models),
        ("my_app/models.pyi", models),
        ("my_app/plain.py", "class Plain: ...\n"),
        ("use.py", "from my_app.models import Net\n"),
        ("a.yaml", "_target_: my_app.models.Net\nlr: 1\n"),
        ("b.yaml", "_target_: use.Net\n"),
        ("c.yaml", "_target_: my_app.Alias\n"),
        ("d.yaml", "_target_: my_app.Plain\n"),
        ("e.yaml", "_target_: my_app.plain.Plain\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    for (path, cursor, stub) in [
        ("a.yaml", "N|et", "my_app/models.pyi"),
        ("a.yaml", "l|r", "my_app/models.pyi"),
        ("b.yaml", "N|et", "my_app/models.pyi"),
        ("c.yaml", "Al|ias", "my_app/__init__.pyi"),
    ] {
        let text = format!("`{stub}` is a stub");
        check_error(&mut ctx, path, cursor, "new", &text).await;
    }
    let expected = [
        "d.yaml:1: _target_: my_app.Simple",
        "e.yaml:1: _target_: my_app.plain.Simple",
        "my_app/__init__.py:2: from .plain import Simple",
        "my_app/__init__.pyi:2: from .plain import Simple as Simple",
        "my_app/plain.py:1: class Simple: ...",
    ];
    for path in ["d.yaml", "e.yaml"] {
        let found = rename(&mut ctx, path, "Pl|ain", "Simple").await;
        assert_eq!(found.unwrap(), expected);
    }
}

#[tokio::test]
async fn a_new_python_file_changes() {
    let files = [
        ("my_app.py", "class Net: ...\n"),
        ("a.yaml", "_target_: my_app.Net\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    assert_eq!(found.unwrap().len(), 2);
    ctx.write("use.py", "from my_app import Net\n");
    ctx.notify_watched("use.py", FileChangeType::CREATED).await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    assert_eq!(found.unwrap()[2], "use.py:1: from my_app import Model");
}

#[tokio::test]
async fn a_change_on_disk_that_the_client_does_not_report_stops_the_rename() {
    let files = [
        ("my_app.py", "class Net: ...\n"),
        ("a.yaml", "_target_: my_app.Net\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    assert_eq!(found.unwrap().len(), 2);

    ctx.write("my_app.py", "import os\nclass Net: ...\n");
    let text = "`my_app.py` changed on disk";
    check_error(&mut ctx, "a.yaml", "N|et", "Model", text).await;

    ctx.notify_watched("my_app.py", FileChangeType::CHANGED)
        .await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    assert_eq!(found.unwrap()[1], "my_app.py:2: class Model: ...");
}

#[tokio::test]
async fn a_message_lists_what_the_user_has_to_check() {
    let mut ctx = with_files(&[
        (
            "my_app.py",
            "class Net:\n    def __init__(self, **kwargs): ...\n\nclass Head:\n    def __init__(self, lr): ...\n\ndef run(cfg):\n    print(cfg.net.lr)\n",
        ),
        (
            "a.yaml",
            "net:\n  _target_: my_app.Net\n  lr: 1\nurl: ${net.lr}\n",
        ),
    ]);
    start_with(&mut ctx, true, false).await;
    let found = rename(&mut ctx, "a.yaml", "|lr: 1", "rate").await;
    assert_eq!(
        found.unwrap(),
        ["a.yaml:3: rate: 1", "a.yaml:4: url: ${net.rate}"]
    );
    let message = "The `**kwargs` of `my_app.Net` take `lr`. Check the code that reads them. \
                   hydrust did not change `lr` at my_app.py:8, because it does not know what it names there.";
    assert_eq!(shown(&mut ctx).await, [message]);
}

#[tokio::test]
async fn a_dataclass_changes_with_its_base_class_and_its_interpolations() {
    let mut ctx = workspace(
        &[
            ("my_app/__init__.py", ""),
            (
                "my_app/base.py",
                "from dataclasses import dataclass\n\n@dataclass\nclass Base:\n    lr: float = 0.1\n    name: str = \"a\"\n",
            ),
            (
                "my_app/conf.py",
                "from dataclasses import dataclass\nfrom hydra.core.config_store import ConfigStore\nimport my_app.base as base\n\n@dataclass\nclass Own(base.Base):\n    lr: float = 0.5\n    title: str = \"${name}-${.lr}\"\n\nConfigStore.instance().store(name=\"own\", node=Own)\n",
            ),
            (
                "launch.py",
                "import hydra\nimport my_app.conf\n\n@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n",
            ),
            ("conf/config.yaml", "defaults:\n  - own\n  - _self_\nlr: 1\nname: b\n"),
        ],
        true,
    )
    .await;
    check(
        &mut ctx,
        &[
            (
                ("conf/config.yaml", "|lr: 1", "rate"),
                &[
                    "conf/config.yaml:4: rate: 1",
                    "my_app/base.py:5: rate: float = 0.1",
                    "my_app/conf.py:7: rate: float = 0.5",
                    "my_app/conf.py:8: title: str = \"${name}-${.rate}\"",
                ],
            ),
            (
                ("conf/config.yaml", "|name: b", "label"),
                &[
                    "conf/config.yaml:5: label: b",
                    "my_app/base.py:6: label: str = \"a\"",
                    "my_app/conf.py:8: title: str = \"${label}-${.lr}\"",
                ],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn the_key_of_an_interpolation_helper_changes() {
    let code = "\
from dataclasses import dataclass
from hydra.core.config_store import ConfigStore
from omegaconf import II

@dataclass
class Db:
    port: int = 1
    copy: int = II(\".port\")

@dataclass
class Config:
    lr: float = 0.1
    raw: int = 1
    url: str = II(\"db.port\")
    rate: float = II(\"lr\")
    size: int = II(r\"raw\")

cs = ConfigStore.instance()
cs.store(name=\"own\", node=Config)
cs.store(group=\"db\", name=\"one\", node=Db)
";
    let launcher = LAUNCHER.replace("VERSION", "None");
    let launcher = format!("import app\n{launcher}");
    let files = [
        ("launch.py", launcher.as_str()),
        ("hydrust.toml", PROJECT),
        ("app.py", code),
        (
            "conf/config.yaml",
            "defaults:\n  - own\n  - db: one\n  - _self_\nlr: 1\nraw: 2\nport: ${db.port}\n",
        ),
    ];
    let mut ctx = workspace(&files, true).await;
    check(
        &mut ctx,
        &[
            (
                ("conf/config.yaml", "db.po|rt", "number"),
                &[
                    "app.py:7: number: int = 1",
                    "app.py:8: copy: int = II(\".number\")",
                    "app.py:14: url: str = II(\"db.number\")",
                    "conf/config.yaml:7: port: ${db.number}",
                ],
            ),
            (
                ("conf/config.yaml", "|lr: 1", "speed"),
                &[
                    "app.py:12: speed: float = 0.1",
                    "app.py:15: rate: float = II(\"speed\")",
                    "conf/config.yaml:5: speed: 1",
                ],
            ),
        ],
    )
    .await;
    let quotes = "hydrust cannot change `raw` at app.py:16, because of its quotes or escapes";
    check_error(&mut ctx, "conf/config.yaml", "|raw", "width", quotes).await;
}

#[tokio::test]
async fn a_message_lists_the_notebooks_that_use_the_name() {
    let notebook = serde_json::json!({
        "cells": [{
            "cell_type": "code",
            "execution_count": null,
            "metadata": {},
            "outputs": [],
            "source": ["from my_app import Net\n", "Net()"],
        }],
        "metadata": { "language_info": { "name": "python" } },
        "nbformat": 4,
        "nbformat_minor": 5,
    });
    let files = [
        ("my_app.py", "class Net: ...\n"),
        ("a.yaml", "_target_: my_app.Net\n"),
        ("use.ipynb", &notebook.to_string()),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    let expected = [
        "a.yaml:1: _target_: my_app.Model",
        "my_app.py:1: class Model: ...",
    ];
    assert_eq!(found.unwrap(), expected);
    let message = "hydrust does not change notebooks. Rename `Net` in `use.ipynb`.";
    assert_eq!(shown(&mut ctx).await, [message]);
}

#[tokio::test]
async fn an_export_of_a_star_import_changes() {
    let files = [
        (
            "my_app/__init__.py",
            "from .models import *\n\n__all__ = [\"Net\"]\n",
        ),
        ("my_app/models.py", "class Net: ...\n"),
        (
            "my_app/other.py",
            "from .models import *\n\nclass Net: ...\n\n__all__ = [\"Net\"]\n",
        ),
        ("a.yaml", "_target_: my_app.models.Net\n"),
    ];
    let mut ctx = workspace(&files, true).await;
    let found = rename(&mut ctx, "a.yaml", "N|et", "Model").await;
    let expected = [
        "a.yaml:1: _target_: my_app.models.Model",
        "my_app/__init__.py:3: __all__ = [\"Model\"]",
        "my_app/models.py:1: class Model: ...",
    ];
    assert_eq!(found.unwrap(), expected);
}

fn uncertain_group() -> TestContext {
    let launcher = LAUNCHER.replace("VERSION", "None");
    with_files(&[
        ("launch.py", &launcher),
        ("hydrust.toml", PROJECT),
        (
            "my_app.py",
            "class Net:\n    def __init__(self, encoder): ...\n\nclass Wide(Net):\n    def __init__(self, **kwargs):\n        super().__init__(**kwargs)\n",
        ),
        ("conf/config.yaml", "defaults:\n  - model: wide\n"),
        (
            "conf/model/wide.yaml",
            "defaults:\n  - encoder: small\n  - _self_\n_target_: my_app.Wide\n",
        ),
        ("conf/model/encoder/small.yaml", "size: 1\n"),
        ("other.yaml", "_target_: my_app.Net\nencoder: 1\n"),
    ])
}

#[tokio::test]
async fn the_directory_of_an_uncertain_group_needs_confirmation() {
    let mut ctx = uncertain_group();
    start(&mut ctx, true).await;
    let found = rename(&mut ctx, "other.yaml", "|encoder", "backbone").await;
    let expected = [
        "conf/model/wide.yaml:2: - backbone: small (?)",
        "my_app.py:2: def __init__(self, backbone): ...",
        "other.yaml:2: backbone: 1",
        "conf/model/encoder -> conf/model/backbone (?)",
    ];
    assert_eq!(found.unwrap(), expected);
}

#[tokio::test]
async fn a_message_lists_the_uncertain_directory_if_the_client_cannot_rename_files() {
    let mut ctx = uncertain_group();
    start(&mut ctx, false).await;
    let found = rename(&mut ctx, "other.yaml", "|encoder", "backbone").await;
    assert!(found.unwrap().iter().all(|change| !change.contains("->")));
    let message = shown(&mut ctx).await.join(" ");
    assert!(
        message.contains("hydrust did not change `encoder` at conf/model/encoder,"),
        "{message}"
    );
}

#[tokio::test]
async fn a_module_that_its_package_imports_stays() {
    let net = "class Net: ...\n";
    let mut ctx = workspace(
        &[
            (
                "my_app/__init__.py",
                "from . import models\nfrom my_app import layers as layers\nfrom . import models as m\nfrom .build import build\n",
            ),
            ("my_app/models.py", net),
            ("my_app/layers.py", net),
            ("my_app/build.py", "def build(): ...\n"),
            ("my_app/use.py", "from my_app import models\n"),
            ("a.yaml", "_target_: my_app.models.Net\n"),
            ("b.yaml", "_target_: my_app.layers.Net\n"),
            ("c.yaml", "_target_: my_app.use.models.Net\n"),
            ("d.yaml", "_target_: my_app.m.Net\n"),
            ("e.yaml", "_target_: my_app.build\n"),
        ],
        true,
    )
    .await;
    let message = "is a module, and hydrust does not rename modules";
    check_error(&mut ctx, "a.yaml", "mod|els", "nets", message).await;
    check_error(&mut ctx, "b.yaml", "lay|ers", "nets", message).await;
    let message = "hydrust cannot find `models` in the module";
    check_error(&mut ctx, "c.yaml", "mod|els", "nets", message).await;
    check(
        &mut ctx,
        &[
            (
                ("d.yaml", "my_app.|m.", "nets"),
                &[
                    "d.yaml:1: _target_: my_app.nets.Net",
                    "my_app/__init__.py:3: from . import models as nets",
                ],
            ),
            (
                ("e.yaml", "bui|ld", "make"),
                &[
                    "e.yaml:1: _target_: my_app.make",
                    "my_app/__init__.py:4: from .build import make",
                    "my_app/build.py:1: def make(): ...",
                ],
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_target_changes_in_the_configs_that_name_it_through_a_plain_import() {
    let mut ctx = workspace(
        &[
            ("my_app/__init__.py", "from .models import Net\n"),
            ("my_app/models.py", "class Net: ...\n"),
            ("a.yaml", "_target_: my_app.models.Net\n"),
            ("b.yaml", "_target_: my_app.Net\n"),
        ],
        true,
    )
    .await;
    let expected = [
        "a.yaml:1: _target_: my_app.models.Model",
        "b.yaml:1: _target_: my_app.Model",
        "my_app/__init__.py:1: from .models import Model",
        "my_app/models.py:1: class Model: ...",
    ];
    check(
        &mut ctx,
        &[
            (("a.yaml", "models.N|et", "Model"), &expected),
            (("b.yaml", "my_app.N|et", "Model"), &expected),
        ],
    )
    .await;
}
