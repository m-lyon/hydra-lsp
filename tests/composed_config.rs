//! The request for the composed config of a launch.

mod common;

use serde_json::{Value, json};
use tower_lsp::lsp_types::request::Request;

use crate::common::files::LAUNCHER;
use crate::common::rename::{launched, workspace};
use crate::common::*;

enum ComposedConfig {}

impl Request for ComposedConfig {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = "hydrust/composedConfig";
}

const MYSQL: &str = "host: localhost\nport: 3306\n";

/// Open `path`, and ask for the composed config of `launch`.
async fn ask(ctx: &mut TestContext, path: &str, launch: Option<&str>) -> Value {
    let text = ctx.read(path);
    ctx.open_document(path, text).await;
    let uri = ctx.doc_uri(path);
    let params = json!({ "textDocument": { "uri": uri }, "launch": launch });
    ctx.request::<ComposedConfig>(params).await
}

/// The composed config of the only launch of `conf/config.yaml`, `config` with `overrides`.
async fn composed(overrides: &str, config: &str, files: &[(&str, &str)]) -> String {
    let config =
        format!("# hydrust: run[--main launch:main -cp . -cn config {overrides}]\n{config}");
    let mut all = vec![
        ("launch.py", LAUNCHER),
        ("conf/config.yaml", config.as_str()),
    ];
    all.extend(files);
    let mut ctx = workspace(&all, false).await;
    let answer = ask(&mut ctx, "conf/config.yaml", None).await;
    answer["text"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn each_value_has_the_file_or_the_override_that_supplies_it() {
    let config = "defaults:\n  - db: mysql\n  - _self_\ndb:\n  port: 3307\n  user: ???\nurl: ${db.host}:${db.port}\nlayers: [1, {size: 2, bias: true}]\n";

    let text = composed(
        "db.user=root hydra.job.name=x",
        config,
        &[("conf/db/mysql.yaml", MYSQL)],
    )
    .await;

    insta::assert_snapshot!(text, @"
    # The composed config of `config db.user=root hydra.job.name=x`

    db:
      host: localhost  # conf/db/mysql.yaml
      port: 3307       # conf/config.yaml
      user: root       # override db.user=root
    url: ${db.host}:${db.port}  # conf/config.yaml
    layers:                     # conf/config.yaml
      - 1
      - size: 2
        bias: true
    ");
}

#[tokio::test]
async fn a_value_keeps_its_type() {
    let config = "text: \"1\"\nno: 'no'\nempty: ''\nnothing:\nlines: |\n  a\n  b\ntab: \"a\\tb\"\ncomment: 'a # b'\nplain: a b\n'a: b': {}\nlist: []\nhex: 0x1F\n";

    let text = composed("", config, &[]).await;

    insta::assert_snapshot!(text, @r#"
    # The composed config of `config`

    text: "1"         # conf/config.yaml
    no: "no"          # conf/config.yaml
    empty: ""         # conf/config.yaml
    nothing: null     # conf/config.yaml
    lines: "a\nb\n"   # conf/config.yaml
    tab: "a\tb"       # conf/config.yaml
    comment: "a # b"  # conf/config.yaml
    plain: a b        # conf/config.yaml
    "a: b": {}        # conf/config.yaml
    list: []          # conf/config.yaml
    hex: 0x1F         # conf/config.yaml
    "#);
}

#[tokio::test]
async fn the_header_names_what_is_not_composed() {
    let config = "defaults:\n  - db: mysql\n  - cache: redis\n  - _self_\na: 1\n";
    let text = composed(
        "db=oracle '+x=*'",
        config,
        &[
            ("conf/db/mysql.yaml", MYSQL),
            ("conf/cache/disk.yaml", "path: /tmp\n"),
            ("conf/x/y.yaml", "b: 1\n"),
        ],
    )
    .await;
    insta::assert_snapshot!(text, @"
    # The composed config of `config db=oracle +x=*`
    # Hydra rejects the override `db=oracle`: Could not find the config `db/oracle`: the config group `db` has no such option
    # The composed config is not fully checked: the override '+x=*' is not expanded
    # hydrust does not find the config that a defaults-list entry selects (conf/config.yaml:4)

    a: 1  # conf/config.yaml
    ");

    let text = composed("a=range(1,3)", "a: 1\n", &[]).await;
    insta::assert_snapshot!(text, @"
    # The composed config of `config a=range(1,3)`
    # hydrust does not compose it: the override 'a=range(1,3)' calls 'range'
    ");
}

#[tokio::test]
async fn a_config_with_several_launches_gives_their_names_first() {
    let mut ctx = launched(&[
        ("config.yaml", "defaults:\n  - db: mysql\n"),
        ("db/mysql.yaml", MYSQL),
        (
            "experiment/big.yaml",
            "# @package _global_\n# hydrust: run[--main launch:main -cp .. -cn config +experiment=big]\ndb:\n  port: 1\n",
        ),
    ])
    .await;

    let answer = ask(&mut ctx, "conf/db/mysql.yaml", None).await;
    assert_eq!(
        answer,
        json!({
            "launches": ["config", "config +experiment=big"],
            "launch": null,
            "text": null,
        })
    );

    let launch = "config +experiment=big";
    let answer = ask(&mut ctx, "conf/db/mysql.yaml", Some(launch)).await;
    assert_eq!(answer["launch"], launch);
    insta::assert_snapshot!(answer["text"].as_str().unwrap(), @"
    # The composed config of `config +experiment=big`

    db:
      host: localhost  # conf/db/mysql.yaml
      port: 1          # conf/experiment/big.yaml
    ");
}

#[tokio::test]
async fn a_config_that_no_launch_loads_has_no_text() {
    let mut ctx = workspace(&[("conf/config.yaml", "a: 1\n")], false).await;

    let answer = ask(&mut ctx, "conf/config.yaml", None).await;

    assert_eq!(
        answer,
        json!({ "launches": [], "launch": null, "text": null })
    );
}

#[tokio::test]
async fn the_text_has_the_unsaved_changes() {
    let mut ctx = launched(&[("config.yaml", "a: 1\n")]).await;
    ctx.open_document("conf/config.yaml", "a: 2\n").await;
    let uri = ctx.doc_uri("conf/config.yaml");

    let params = json!({ "textDocument": { "uri": uri } });
    let answer = ctx.request::<ComposedConfig>(params).await;

    let text = answer["text"].as_str().unwrap();
    assert!(text.ends_with("\na: 2  # conf/config.yaml\n"), "{text}");
}

#[tokio::test]
async fn a_primary_config_that_does_not_parse_keeps_its_launch() {
    let mut ctx = launched(&[("config.yaml", "a: [1\n")]).await;

    let answer = ask(&mut ctx, "conf/config.yaml", None).await;

    assert_eq!(answer["launches"], json!(["config"]));
    insta::assert_snapshot!(answer["text"].as_str().unwrap(), @"
    # The composed config of `config`
    # hydrust could not parse the primary config
    ");
}

#[tokio::test]
async fn a_selected_config_that_does_not_parse_keeps_its_launch() {
    let mut ctx = launched(&[
        ("config.yaml", "defaults:\n  - db: mysql\n"),
        ("db/mysql.yaml", "a: [1\n"),
        ("db/other.yaml", "a: [1\n"),
    ])
    .await;

    let answer = ask(&mut ctx, "conf/db/mysql.yaml", None).await;
    assert_eq!(answer["launches"], json!(["config"]));
    let text = answer["text"].as_str().unwrap();
    assert!(text.contains("Could not parse `"), "{text}");

    let answer = ask(&mut ctx, "conf/db/other.yaml", None).await;
    assert_eq!(answer["launches"], json!([]));
}

#[tokio::test]
async fn a_line_break_in_an_override_does_not_split_the_header() {
    let app = "import hydra\n\nwith hydra.initialize(config_path=\"conf\", version_base=None):\n    hydra.compose(\"config\", overrides=[\"msg='a\\nb'\"])\n";
    let files = [("app.py", app), ("conf/config.yaml", "msg: x\n")];
    let mut ctx = workspace(&files, false).await;

    let answer = ask(&mut ctx, "conf/config.yaml", None).await;

    assert_eq!(answer["launch"], "config msg='a\nb'");
    insta::assert_snapshot!(answer["text"].as_str().unwrap(), @r#"
    # The composed config of `config msg='a b'`

    msg: "a\nb"  # override msg='a b'
    "#);
}
