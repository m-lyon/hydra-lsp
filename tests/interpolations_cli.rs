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
        "{place}: hint: [unsupported-resolver] '{written}' is not checked: hydrust cannot follow the custom resolver '{name}'"
    )
}

#[test]
fn a_custom_resolver_gets_a_hint() {
    let dir = workspace(&[(
        "conf/config.yaml",
        "_target_: builtins.dict\ndevices: ${gpus:}\nb: x-${my.add:1,${gpus:}}/${gone}\nc: ${devices}\nd: ${oc.env:HOME,${gpus:}}\ne: ${now:%Y} ${hydra:job.name} ${python_version:}\nf: \\${gpus:}\nhydra:\n  run:\n    dir: ${gpus:}\n",
    )]);
    let hints = [
        unsupported("conf/config.yaml:2:10", "${gpus:}", "gpus"),
        unsupported("conf/config.yaml:3:6", "${my.add:1,${gpus:}}", "my.add"),
        unsupported("conf/config.yaml:5:18", "${gpus:}", "gpus"),
    ];

    let mut launched = hints.to_vec();
    launched.insert(2, unresolved("conf/config.yaml:3:27", "${gone}", "gone"));
    assert_eq!(check(&dir, &["conf"]), launched);

    fs::remove_file(dir.path().join("launch.py")).unwrap();
    assert_eq!(check(&dir, &["conf"]), hints);
    let off = ["conf", "--ignore", "unsupported-resolver"];
    assert_eq!(check(&dir, &off), [""; 0]);
}

#[test]
fn a_custom_resolver_gets_a_hint_only_where_a_launch_uses_it() {
    let dir = workspace(&[("conf/config.yaml", "a: ${my:1}\nb: 1\n")]);

    assert_eq!(call(&dir, &["a=1"]), [""; 0]);
    let hint = unsupported("conf/config.yaml:1:4", "${my:1}", "my");
    let rejected = call(&dir, &["nope=1"]);
    assert_eq!(rejected.len(), 2, "{rejected:?}");
    assert!(rejected.contains(&hint), "{rejected:?}");
    let found = call(&dir, &["a=1", "b='${my:2}'"]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].ends_with("custom resolver 'my' (in the override 'b='${my:2}'')"),
        "{found:?}"
    );
}

#[test]
fn an_ignore_comment_turns_the_resolver_hint_off() {
    let text = "_target_: builtins.dict\na: ${my:1}  # hydrust: ignore[unsupported-resolver]\n";
    let dir = workspace(&[("conf/config.yaml", text), ("other/model.yaml", text)]);

    assert_eq!(check(&dir, &["conf", "other"]), [""; 0]);
}
