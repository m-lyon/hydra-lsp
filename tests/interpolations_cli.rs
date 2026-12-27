//! End-to-end tests for the `unresolved-interpolation` rule through `hydrust check`.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const LAUNCHER: &str = "import hydra\n\n@hydra.main(version_base=None, config_path='conf', config_name='config')\ndef main(cfg): ...\n";

fn write(dir: &Path, path: &str, contents: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn workspace(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    for (path, contents) in files {
        write(dir.path(), path, contents);
    }
    dir
}

/// The diagnostics of `hydrust check` with `args`, one per line.
fn check(dir: &TempDir, args: &[&str]) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_hydrust"))
        .arg("check")
        .args(args)
        .args(["--verbosity", "error", "--output-format", "compact"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines = stdout.lines().filter(|line| !line.starts_with("OK - "));
    lines.map(str::to_string).collect()
}

fn call(dir: &TempDir, overrides: &[&str]) -> Vec<String> {
    check(
        dir,
        &[&["call", "--main", "launch:main"], overrides].concat(),
    )
}

fn unresolved(place: &str, written: &str, key: &str) -> String {
    format!(
        "{place}: error: [unresolved-interpolation] Could not resolve '{written}': the composed config has no key '{key}'"
    )
}

#[test]
fn a_key_that_no_config_of_the_launch_has_is_an_error() {
    let dir = workspace(&[
        (
            "conf/config.yaml",
            "defaults:\n  - db: mysql\n  - _self_\nname: app\nurl: ${db.host}:${db.port}\nlist: [\"${.1}\", \"${.2}\"]\n",
        ),
        (
            "conf/db/mysql.yaml",
            "port: 3306\nuser: ${name}\ntitle: ${.port} ${.user} ${..name} ${.name}\nup: ${...name}\n",
        ),
    ]);

    assert_eq!(
        check(&dir, &["conf"]),
        [
            unresolved("conf/config.yaml:5:6", "${db.host}", "db.host"),
            unresolved("conf/config.yaml:6:18", "${.2}", "list.2"),
            unresolved("conf/db/mysql.yaml:3:36", "${.name}", "db.name"),
            "conf/db/mysql.yaml:4:5: error: [unresolved-interpolation] Could not resolve '${...name}': it goes above the root of the config".to_string(),
        ]
    );
    assert_eq!(
        call(
            &dir,
            &["+db.host=localhost", "~list", "db.up=1", "db.title=1"]
        ),
        [""; 0]
    );
}

#[test]
fn only_the_interpolation_that_names_the_absent_key_is_reported() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "a: ${gone}\nb: ${a}\nc: ${a.x}\nd: ${oc.env:HOME,${gone.x}}\n",
    )]);

    assert_eq!(
        call(&dir, &[]),
        [
            unresolved("conf/config.yaml:1:4", "${gone}", "gone"),
            unresolved("conf/config.yaml:4:18", "${gone.x}", "gone"),
        ]
    );
}

#[test]
fn what_is_not_known_is_not_reported() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "m: ???\nn: null\nr: ${oc.env:R}\nl: [1]\na: ${m} ${m.x} ${n} ${r.x} ${l.${n}} \\${gone} ${hydra.job.name} ${l.x}\nhydra:\n  run:\n    dir: ${gone}\n",
    )]);

    assert_eq!(call(&dir, &[]), [""; 0]);
}

#[test]
fn an_override_that_names_an_absent_key_is_reported() {
    let dir = workspace(&[("conf/config.yaml", "a: 1\n")]);

    let found = call(&dir, &["a=${gone}"]);
    assert_eq!(found.len(), 1);
    assert!(
        found[0].ends_with(
            "Could not resolve '${gone}': the composed config has no key 'gone' (in the override 'a=${gone}')"
        ),
        "{found:?}"
    );
}

#[test]
fn an_ignore_comment_and_the_ignore_option_turn_the_rule_off() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "a: ${gone}  # hydrust: ignore[unresolved-interpolation]\nb: ${gone}\n",
    )]);

    assert_eq!(
        call(&dir, &[]),
        [unresolved("conf/config.yaml:2:4", "${gone}", "gone")]
    );
    let ignored = ["conf", "--ignore", "unresolved-interpolation"];
    assert_eq!(check(&dir, &ignored), [""; 0]);
}

#[test]
fn a_file_with_no_runtime_context_is_not_checked() {
    let dir = workspace(&[("other/model.yaml", "_target_: builtins.dict\na: ${gone}\n")]);

    assert_eq!(check(&dir, &["other"]), [""; 0]);
}

#[test]
fn a_default_of_a_dataclass_is_checked_too() {
    let dir = workspace(&[]);
    write(
        dir.path(),
        "launch.py",
        "from dataclasses import dataclass\nimport hydra\nfrom hydra.core.config_store import ConfigStore\n\n@dataclass\nclass Config:\n    width: int = 1\n    a: str = '${width}'\n    b: str = '${height}'\n\nConfigStore.instance().store('config', Config)\n\n@hydra.main(version_base=None, config_path=None, config_name='config')\ndef main(cfg): ...\n",
    );

    let found = call(&dir, &[]);
    assert_eq!(found, [unresolved("launch.py:9:14", "${height}", "height")]);
}

fn unsupported(place: &str, written: &str, name: &str) -> String {
    format!(
        "{place}: hint: [unsupported-resolver] '{written}' is not checked: hydrust does not know the type that the resolver '{name}' returns"
    )
}

#[test]
fn a_resolver_of_an_unknown_type_gets_a_hint() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "_target_: builtins.dict\ndevices: ${gpus:}\nb: ${my.add:1,${gpus:}}\nc: ${devices}\nd: ${oc.env:HOME,${gpus:}}\ne: ${now:%Y}\nf: \\${gpus:}\ng: x-${gpus:}/${gone}\nh: ${hydra:job.name}\ni: [\"${oc.decode:'1'}\"]\nhydra:\n  run:\n    dir: ${gpus:}\n",
    )]);
    let hints = [
        unsupported("conf/config.yaml:2:10", "${gpus:}", "gpus"),
        unsupported("conf/config.yaml:3:4", "${my.add:1,${gpus:}}", "my.add"),
        unsupported("conf/config.yaml:9:4", "${hydra:job.name}", "hydra"),
        unsupported("conf/config.yaml:10:6", "${oc.decode:'1'}", "oc.decode"),
    ];

    let mut launched = hints.to_vec();
    launched.insert(2, unresolved("conf/config.yaml:8:15", "${gone}", "gone"));
    assert_eq!(check(&dir, &["conf"]), launched);

    fs::remove_file(dir.path().join("launch.py")).unwrap();
    assert_eq!(check(&dir, &["conf"]), hints);
    let off = ["conf", "--ignore", "unsupported-resolver"];
    assert_eq!(check(&dir, &off), [""; 0]);
}

#[test]
fn a_resolver_gets_a_hint_only_where_a_launch_uses_it() {
    let dir = workspace(&[("conf/config.yaml", "a: ${my:1}\nb: 1\n")]);

    assert_eq!(call(&dir, &["a=1"]), [""; 0]);
    let hint = unsupported("conf/config.yaml:1:4", "${my:1}", "my");
    let rejected = call(&dir, &["nope=1"]);
    assert_eq!(rejected.len(), 2, "{rejected:?}");
    assert!(rejected.contains(&hint), "{rejected:?}");
    let found = call(&dir, &["a=1", "b='${my:2}'"]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].ends_with("resolver 'my' returns (in the override 'b='${my:2}'')"),
        "{found:?}"
    );
}

#[test]
fn an_ignore_comment_turns_the_resolver_hint_off() {
    let text = "_target_: builtins.dict\na: ${my:1}  # hydrust: ignore[unsupported-resolver]\n";
    let dir = workspace(&[("conf/config.yaml", text), ("other/model.yaml", text)]);

    assert_eq!(check(&dir, &["conf", "other"]), [""; 0]);
}

const APP: &str =
    "def f(host: str = '', port: int = 0, maybe: str | None = None, items: list = []): ...\n";

#[test]
fn the_value_of_a_resolver_of_a_known_type_is_checked() {
    let dir = workspace(&[
        ("app.py", APP),
        (
            "conf/config.yaml",
            "a:\n  _target_: app.f\n  _convert_: all\n  host: ${oc.env:HOST}\n  port: ${oc.env:PORT,8}\n  maybe: ${oc.env:HOST,null}\n  items: ${oc.dict.keys:a}\nb:\n  _target_: app.f\n  _convert_: all\n  host: ${oc.env:HOST,null}\n  port: ${oc.dict.keys:a}\n",
        ),
    ]);
    let wrong = |place: &str, key: &str, expected: &str, found: &str| {
        format!(
            "conf/config.yaml:{place}: error: [invalid-argument-type] Invalid value for '{key}' of 'f': expected '{expected}', found '{found}'"
        )
    };
    let errors = [
        wrong("5:9", "port", "int", "str"),
        wrong("11:9", "host", "str", "str | None"),
        wrong("12:9", "port", "int", "list[Unknown]"),
    ];

    assert_eq!(check(&dir, &["conf"]), errors);
    fs::remove_file(dir.path().join("launch.py")).unwrap();
    assert_eq!(check(&dir, &["conf"]), errors);
}

/// OmegaConf converts the text of the variable to the type of the field.
#[test]
fn a_resolver_in_a_field_of_a_dataclass_is_not_a_type_error() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "defaults: [base, _self_]\nport: ${oc.env:PORT}\n",
    )]);
    write(dir.path(), "app.py", APP);
    write(
        dir.path(),
        "launch.py",
        &format!(
            "from dataclasses import dataclass\nfrom hydra.core.config_store import ConfigStore\n\n@dataclass\nclass Config:\n    _target_: str = 'app.f'\n    port: int = 1\n\nConfigStore.instance().store('base', Config)\n{LAUNCHER}"
        ),
    );

    assert_eq!(call(&dir, &[]), [""; 0]);
}

fn missing(place: &str, argument: &str, written: &str, key: &str) -> String {
    format!(
        "{place}: warning: [missing-value] '{argument}' is MISSING ('???') through '{written}'; an override must supply '{key}' before 'instantiate'"
    )
}

/// Each argument was checked with `hydra.utils.instantiate`.
#[test]
fn an_argument_that_leads_to_a_missing_value_gets_a_warning() {
    let dir = workspace(&[
        (
            "conf/config.yaml",
            "defaults:\n  - _self_\n  - call: dict\nhost: ???\ndb: ???\nchain: ${host}\ntext: x-${host}\nm: {x: \"???\", y: 1, z: \"${.x}\"}\nl: [1, \"???\"]\nto_db: ${db}\nmodel:\n  _target_: builtins.dict\nloop: ${loop}\n",
        ),
        (
            "conf/call/dict.yaml",
            "_target_: builtins.dict\na: ${host}\nb: ${db.host}\nc: x-${chain}\nd: ${text}\ne: ${m}\nf: ${l[1]}\ng: [1, \"${..n}\"]\nh: {i: \"${oc.env:HOME,${host}}\"}\nj: ${to_db.x}\nk: ${m.${host}}\nn: ${..host}\no: ${m.y} ${l[0]} ${oc.select:host,1}\np: ${model}\nq: ${loop}\nr: x-${m.y}\n",
        ),
    ]);
    let at = |place: &str, argument: &str, written: &str, key: &str| {
        missing(
            &format!("conf/call/dict.yaml:{place}"),
            argument,
            written,
            key,
        )
    };

    assert_eq!(
        call(&dir, &[]),
        [
            at("2:4", "a", "${host}", "host"),
            at("3:4", "b", "${db.host}", "db"),
            at("4:4", "c", "${chain}", "host"),
            at("5:4", "d", "${text}", "host"),
            at("6:4", "e.x", "${m}", "m.x"),
            at("7:4", "f", "${l[1]}", "l.1"),
            at("8:8", "g[1]", "${..n}", "host"),
            at("9:8", "h.i", "${host}", "host"),
            at("10:4", "j", "${to_db.x}", "db"),
            at("11:4", "k", "${host}", "host"),
            at("12:4", "n", "${..host}", "host"),
        ]
    );
    assert_eq!(
        call(
            &dir,
            &[
                "host=1",
                "db={host: 1, x: 1}",
                "m.x=1",
                "l=[1,2]",
                "call.k=1"
            ]
        ),
        [""; 0]
    );
}

#[test]
fn a_partial_call_can_have_a_missing_argument() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "host: ???\nm: {x: \"???\"}\ncall:\n  _target_: builtins.dict\n  _partial_: true\n  a: ${host}\n  b: ${m}\n  c: ${host}  # hydrust: ignore[missing-value]\n",
    )]);

    let expected = missing("conf/config.yaml:7:6", "b.x", "${m}", "m.x");
    assert_eq!(call(&dir, &[]), [expected]);
}
