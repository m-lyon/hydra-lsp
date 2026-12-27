//! End-to-end tests for the composition of a launch through `hydrust check` and
//! `hydrust check call`: the `invalid-runtime-context` and `unsupported-override` rules.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const HYDRUST: &str = env!("CARGO_BIN_EXE_hydrust");

struct CheckOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

impl CheckOutput {
    /// The diagnostics of the compact format, one per line.
    fn lines(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter(|line| !line.starts_with("OK - "))
            .collect()
    }
}

fn run_in(dir: &Path, subcommand: &[&str], args: &[&str]) -> CheckOutput {
    let output = Command::new(HYDRUST)
        .args(subcommand)
        .args(args)
        .args(["--verbosity", "error", "--output-format", "compact"])
        .current_dir(dir)
        .output()
        .unwrap();

    CheckOutput {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn check_in(dir: &Path, args: &[&str]) -> CheckOutput {
    run_in(dir, &["check"], args)
}

/// `hydrust check call --main launch:main -cp conf -cn config`, with `overrides`.
fn call_in(dir: &Path, overrides: &[&str]) -> CheckOutput {
    let args: Vec<&str> = ["--main", "launch:main", "-cp", "conf", "-cn", "config"]
        .iter()
        .chain(overrides)
        .copied()
        .collect();
    run_in(dir, &["check", "call"], &args)
}

/// Code that launches a config. hydrust does not read its `version_base`.
const LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=VERSION, config_path=None)\ndef main(cfg): ...\n";

fn write(dir: &Path, path: &str, contents: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// The `incomplete-runtime-context` hint at `place`.
fn incomplete(place: &str, reason: &str) -> String {
    format!(
        "{place}: hint: [incomplete-runtime-context] The composed config is not fully checked: {reason}"
    )
}

const PRIMARY: &str = "defaults:\n  - db: mysql\nname: app\n";

/// A config root `conf` with a primary config, the group `db` and the group `experiment`.
fn workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    write(dir.path(), "conf/config.yaml", PRIMARY);
    write(dir.path(), "conf/db/mysql.yaml", "port: 3306\n");
    write(dir.path(), "conf/db/postgres.yaml", "port: 5432\n");
    write(
        dir.path(),
        "conf/experiment/baseline.yaml",
        "# @package _global_\ndefaults:\n  - override /db: postgres\nname: baseline\n",
    );
    dir
}

const NO_CONTEXT_BASELINE: &str = "conf/experiment/baseline.yaml:2:1: hint: [no-runtime-context] No runtime context: the defaults list is not checked";

const NO_EXPERIMENT: &str = "Hydra rejects the override `experiment=baseline`: Could not override `experiment`: no defaults list selects this config group. To add the group, use `+experiment=baseline`";
const DB_TWICE: &str = "Hydra rejects the override `+db=postgres`: The defaults list selects the config group `db` more than once. To change its option, use `db=postgres`";
const DB_FORCE_ADDED: &str = "Hydra rejects the override `++db=postgres`: `db` is a config group. Use `db=<option>` to change its option, `+db=<option>` to add the group, or `~db` to remove it";
const DB_NULL: &str = "Hydra rejects the override `db=null`: `db` is a config group. Use `db=<option>` to change its option, `+db=<option>` to add the group, or `~db` to remove it";
const NO_ORACLE: &str = "Hydra rejects the override `db=oracle`: Could not find the config `db/oracle`: the config group `db` has no such option";

#[test]
fn test_check_call_reports_a_launch_that_hydra_rejects() {
    let dir = workspace();

    for (overrides, message) in [
        (vec!["experiment=baseline"], NO_EXPERIMENT),
        (vec!["+db=postgres"], DB_TWICE),
        (vec!["db=oracle"], NO_ORACLE),
        (vec!["++db=postgres"], DB_FORCE_ADDED),
        (vec!["db=null"], DB_NULL),
        (
            vec!["nme=other"],
            "Hydra rejects the override `nme=other`: Could not override `nme`: the config has no such key. To add the key, use `+nme=other`",
        ),
        (
            vec!["~name=other"],
            "Hydra rejects the override `~name=other`: Could not delete `name=other`: the value of this key is `app`. To delete the key, use `~name`",
        ),
    ] {
        let result = call_in(dir.path(), &overrides);

        assert_eq!(result.code, 1, "got: {}", result.stderr);
        assert_eq!(
            result.lines(),
            [format!(
                "conf/config.yaml:1:1: error: [invalid-runtime-context] {message}"
            )],
            "{overrides:?}"
        );
    }
}

#[test]
fn test_check_call_is_silent_for_a_launch_that_hydra_accepts() {
    let dir = workspace();

    for overrides in [
        vec![],
        vec!["db=postgres"],
        vec!["+experiment=baseline", "name=other", "+seed=1"],
        vec!["~db", "++db.port=1"],
        vec!["++db={port: 1}", "++name=x"],
        vec!["name=null"],
        vec!["~name=app"],
        vec!["++name=a\\,b", "~name=a\\,b"],
        vec!["++name=a\\,b", "~name='a,b'"],
        vec!["hydra.run.dir=out", "hydra/launcher=joblib"],
    ] {
        let result = call_in(dir.path(), &overrides);

        assert_eq!(result.code, 0, "got: {}", result.stderr);
        assert_eq!(result.lines(), Vec::<&str>::new(), "{overrides:?}");
    }
}

#[test]
fn test_an_override_below_a_merged_interpolation_is_not_reported() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "x: {c: 0, d: 1}\na: {b: \"${x}\"}\n",
    );

    let merged = call_in(dir.path(), &["++a={b: {c: 1}}", "a.b.d=2"]);
    assert_eq!(merged.code, 0, "got: {}", merged.stderr);
    assert_eq!(merged.lines(), Vec::<&str>::new());

    for overrides in [vec!["a.b.d=2"], vec!["++a.b.c=1", "a.b.d=2"]] {
        let result = call_in(dir.path(), &overrides);
        assert_eq!(
            result.lines(),
            [
                "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `a.b.d=2`: Could not override `a.b.d`: the config has no such key. To add the key, use `+a.b.d=2`"
            ],
            "{overrides:?}"
        );
    }
}

#[test]
fn test_a_second_self_entry_is_reported_once_at_the_entry() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db@first: twice\n  - db@second: twice\n  - _self_\n",
    );
    write(
        dir.path(),
        "conf/db/twice.yaml",
        "defaults:\n  - _self_\n  - _self_\nport: 1\n",
    );

    let result = call_in(dir.path(), &[]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/db/twice.yaml:3:5: error: [invalid-runtime-context] Hydra rejects this runtime context: The defaults list has more than one `_self_` entry. Keep only one"
        ]
    );
}

#[test]
fn test_a_missing_value_can_be_added_and_not_deleted() {
    let dir = workspace();
    write(dir.path(), "conf/config.yaml", "name: ???\n");

    for overrides in [["+name=run1"], ["name=run1"]] {
        let result = call_in(dir.path(), &overrides);
        assert_eq!(result.lines(), Vec::<&str>::new(), "{overrides:?}");
    }
    assert_eq!(call_in(dir.path(), &["~name"]).code, 1);

    write(dir.path(), "conf/config.yaml", "name: app\n");
    assert_eq!(call_in(dir.path(), &["+name=run1"]).code, 1);
}

#[test]
fn test_a_searchpath_override_replaces_the_key_of_the_primary_config() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db: mysql\nhydra:\n  searchpath: [file://main]\n",
    );
    write(dir.path(), "main/db/sqlite.yaml", "port: 0\n");
    write(dir.path(), "extra/db/oracle.yaml", "port: 1521\n");

    let added = "hydra.searchpath=[file://extra]";
    for overrides in [vec![added, "db=oracle"], vec!["db=sqlite"]] {
        let result = call_in(dir.path(), &overrides);
        assert_eq!(result.code, 0, "got: {}", result.stderr);
        assert_eq!(result.lines(), Vec::<&str>::new(), "{overrides:?}");
    }
    let unknown = call_in(dir.path(), &["hydra.searchpath=${roots}", "db=other"]);
    assert_eq!(unknown.code, 0, "got: {}", unknown.stderr);
    assert_eq!(
        unknown.lines(),
        [incomplete(
            "conf/config.yaml:1:1",
            "hydrust cannot read the search path root '${roots}'"
        )]
    );
    assert_eq!(call_in(dir.path(), &[added, "db=sqlite"]).code, 1);
}

/// A config that `ConfigStore` can supply makes the launch not fully read, so an override
/// that it could make valid is not reported.
#[test]
fn test_check_call_gives_no_override_error_where_config_store_can_make_the_launch_valid() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - base_schema\n  - db: mysql\n",
    );

    let result = call_in(
        dir.path(),
        &["optimizer=adam", "~scheduler", "model.depth=3"],
    );

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:2:5: error: [unresolved-default] Could not find the config `base_schema`: it is not in the config search path. If code that hydrust does not read stores it in `ConfigStore`, this is a false error"
        ]
    );
}

/// Hydra does not load an entry that is `optional`, or that an override or an `override` entry
/// replaces.
#[test]
fn test_an_entry_that_hydra_does_not_load_is_not_unresolved() {
    let dir = workspace();
    let lines = |config: &str, overrides: &[&str]| {
        write(dir.path(), "conf/config.yaml", config);
        let result = call_in(dir.path(), overrides);
        let lines = result.lines();
        lines
            .iter()
            .filter(|line| line.contains("[unresolved-default]"))
            .count()
    };
    let missing = "defaults:\n  - db: oracle\n";

    assert_eq!(lines(missing, &[]), 1);
    assert_eq!(lines(missing, &["db=mysql"]), 0);
    assert_eq!(lines(missing, &["~db"]), 0);
    write(
        dir.path(),
        "conf/experiment/swap.yaml",
        "# @package _global_\ndefaults:\n  - override /db: mysql\n",
    );
    assert_eq!(
        lines(
            "defaults:\n  - db: oracle\n  - experiment: swap\n",
            &["~experiment"]
        ),
        1
    );
    assert_eq!(
        lines("defaults:\n  - db: oracle\n  - experiment: swap\n", &[]),
        0
    );
    assert_eq!(
        lines(
            "defaults:\n  - optional db: oracle\n  - optional model: vit\n",
            &[]
        ),
        0
    );
}

#[test]
fn test_invalid_launch_can_be_turned_off_and_lowered() {
    let dir = workspace();

    let ignored = call_in(
        dir.path(),
        &["db=oracle", "--ignore", "invalid-runtime-context"],
    );
    assert_eq!(ignored.code, 0, "got: {}", ignored.stderr);
    assert_eq!(ignored.lines(), Vec::<&str>::new());

    let lowered = call_in(
        dir.path(),
        &["db=oracle", "--warn", "invalid-runtime-context"],
    );
    assert_eq!(lowered.code, 0, "got: {}", lowered.stderr);
    assert_eq!(
        lowered.lines(),
        [format!(
            "conf/config.yaml:1:1: warning: [invalid-runtime-context] {NO_ORACLE}"
        )]
    );
}

#[test]
fn test_a_sweep_function_is_reported_once_and_the_file_is_still_checked() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db: oracle\nmodel:\n  _target_: missing_package.Model\n",
    );

    let result = call_in(dir.path(), &["db.port=range(1,5)", "nme=choice(a,b)"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:1:1: info: [unsupported-override] The override `db.port=range(1,5)` calls the sweep function `range()`, which hydrust does not read: this runtime context is not composed",
            "conf/config.yaml:2:9: error: [unresolved-default] Could not find the config `db/oracle`: the config group `db` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error",
            "conf/config.yaml:4:13: error: [unresolved-import] Could not resolve module: 'missing_package'",
        ]
    );

    let ignored = call_in(
        dir.path(),
        &[
            "db.port=range(1,5)",
            "--ignore",
            "unsupported-override",
            "--ignore",
            "unresolved-import",
        ],
    );
    assert_eq!(ignored.lines().len(), 1, "got: {}", ignored.stdout);
}

#[test]
fn test_a_run_directive_gets_the_errors_of_its_launch() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config experiment=baseline]\n# hydrust: run[--main launch:main -cp . -cn config +db=postgres]\n# hydrust: run[--main launch:main -cp . -cn config db=oracle]\n# hydrust: run[--main launch:main -cp . -cn config +experiment=baseline]\n# hydrust: run[--main launch:main -cp . -cn config db=glob(*)]\ndefaults:\n  - db: mysql\nname: app\n",
    );

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            format!("conf/config.yaml:1:12: error: [invalid-runtime-context] {NO_EXPERIMENT}"),
            format!("conf/config.yaml:2:12: error: [invalid-runtime-context] {DB_TWICE}"),
            format!("conf/config.yaml:3:12: error: [invalid-runtime-context] {NO_ORACLE}"),
            "conf/config.yaml:5:12: info: [unsupported-override] The override `db=glob(*)` calls the sweep function `glob()`, which hydrust does not read: this runtime context is not composed".to_string(),
        ]
    );
}

#[test]
fn test_a_defaults_list_entry_gets_the_error_it_causes() {
    let dir = workspace();
    // Each problem is in both launches. It is reported once.
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\n# hydrust: run[--main launch:main -cp . -cn config name=other]\ndefaults:\n  - db: mysql\n  - db: postgres\n  - cache: ???\n  - override experiment: baseline\nname: app\n",
    );
    write(dir.path(), "conf/cache/redis.yaml", "ttl: 60\n");

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:5:5: error: [invalid-runtime-context] Hydra rejects this runtime context: The defaults list selects the config group `db` more than once. To change its option, use an `override` entry, or give the second one another package",
            "conf/config.yaml:6:5: error: [invalid-runtime-context] Hydra rejects this runtime context: No option is selected for `cache`: add `cache=<option>` to the runtime context",
            "conf/config.yaml:7:5: error: [invalid-runtime-context] Hydra rejects this runtime context: Could not override `experiment`: no defaults list selects this config group",
        ]
    );

    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - db: postgres  # hydrust: ignore[invalid-runtime-context]\n  - cache: ???\n",
    );
    let inline = check_in(dir.path(), &["conf/config.yaml"]);
    assert_eq!(
        inline.lines(),
        [
            "conf/config.yaml:5:5: error: [invalid-runtime-context] Hydra rejects this runtime context: No option is selected for `cache`: add `cache=<option>` to the runtime context"
        ]
    );

    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config], ignore[invalid-runtime-context]\ndefaults:\n  - db: mysql\n  - db: postgres\n",
    );
    let header = check_in(dir.path(), &["conf/config.yaml"]);
    assert_eq!(header.code, 0, "got: {}", header.stderr);
    assert_eq!(header.lines(), Vec::<&str>::new());
}

/// The error of an entry is reported in the file of the entry, when that file has the
/// launch as a context of its own.
#[test]
fn test_an_entry_of_a_fragment_is_reported_in_the_fragment() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - experiment: nested\n",
    );
    // With no `# @package _global_`, the entry overrides `db` at the package of this file.
    write(
        dir.path(),
        "conf/experiment/nested.yaml",
        "# hydrust: run[--main launch:main -cp .. -cn config]\ndefaults:\n  - override /db: postgres\n",
    );

    let result = check_in(dir.path(), &["conf"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            NO_CONTEXT_BASELINE,
            "conf/experiment/nested.yaml:3:5: error: [invalid-runtime-context] Hydra rejects this runtime context: Could not override `db@experiment.db`: no defaults list selects this config group at the package `experiment.db`. An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `db`"
        ]
    );
}

/// A project file writes `+experiment=*` for one launch for each file of the group. For
/// the primary config, the option is not known, and nothing is reported for it.
#[test]
fn test_a_project_context_reports_at_the_start_of_the_file() {
    let dir = workspace();
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [[\"+experiment=*\"], [\"db=oracle\"]]\n",
    );

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [format!(
            "conf/config.yaml:1:1: error: [invalid-runtime-context] {NO_ORACLE}"
        )]
    );
}

#[test]
fn test_a_file_with_no_context_gets_no_launch_diagnostics() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db: mysql\n  - db: postgres\n  - override experiment: baseline\n",
    );

    let result = check_in(dir.path(), &["conf"]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:1:1: hint: [no-runtime-context] No runtime context: the defaults list is not checked",
            NO_CONTEXT_BASELINE,
        ]
    );
}

const EXPERIMENTS: &str = "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"+experiment=*\"]\n";

/// The primary config is checked once for each file of `experiment/`. A diagnostic that
/// every launch has is reported once.
#[test]
fn test_a_wildcard_option_checks_the_primary_config_for_each_file_of_the_group() {
    let dir = workspace();
    write(dir.path(), "hydrust.toml", EXPERIMENTS);
    write(
        dir.path(),
        "conf/experiment/large.yaml",
        "# @package _global_\nname: large\n",
    );
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db: mysql\n  - db@backup: oracle\n  - experiment: baseline\n",
    );

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `+experiment=*`: The defaults list selects the config group `experiment` more than once. To change its option, use `experiment=*`",
            "conf/config.yaml:3:16: error: [unresolved-default] Could not find the config `db/oracle`: the config group `db` has no such option. If code that hydrust does not read stores it in `ConfigStore`, this is a false error",
        ]
    );
}

#[test]
fn test_no_expand_checks_the_primary_config_without_the_override() {
    let dir = workspace();
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"+experiment=*\", \"seed=1\"]\n",
    );
    let no_seed = |path: &str| {
        format!(
            "{path}:1:1: error: [invalid-runtime-context] Hydra rejects the override `seed=1`: Could not override `seed`: the config has no such key. To add the key, use `+seed=1`"
        )
    };
    let primary = no_seed("conf/config.yaml");
    let experiment = no_seed("conf/experiment/baseline.yaml");

    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(result.lines(), [primary.as_str(), experiment.as_str()]);

    let result = check_in(dir.path(), &["conf", "--no-expand"]);
    assert_eq!(result.code, 1, "got: {}", result.stderr);
    let not_expanded = incomplete(
        "conf/config.yaml:1:1",
        "the override '+experiment=*' is not expanded. To check the config files that it matches together with this config, open them",
    );
    assert_eq!(result.lines(), [not_expanded, experiment]);
}

/// One launch has an error that an entry of the experiment file causes. It is reported in
/// that file, also when only the primary config is checked, and not on the first line of
/// the primary config.
#[test]
fn test_an_error_of_one_launch_is_not_reported_on_the_primary_config() {
    let dir = workspace();
    write(dir.path(), "hydrust.toml", EXPERIMENTS);
    // With no `# @package _global_`, the entry overrides `db` at the package of this file.
    write(
        dir.path(),
        "conf/experiment/nested.yaml",
        "defaults:\n  - override /db: postgres\n",
    );

    let nested = "conf/experiment/nested.yaml:2:5: error: [invalid-runtime-context] Hydra rejects this runtime context: Could not override `db@experiment.db`: no defaults list selects this config group at the package `experiment.db`. An `override` entry names the package from the package of its own config; put `# @package _global_` in this config to override `db`";

    let primary = check_in(dir.path(), &["conf/config.yaml"]);
    assert_eq!(primary.code, 1, "got: {}", primary.stderr);
    assert_eq!(primary.lines(), [nested]);

    let all = check_in(dir.path(), &["conf"]);
    assert_eq!(all.code, 1, "got: {}", all.stderr);
    assert_eq!(all.lines(), [nested]);
}

#[test]
fn test_a_sweep_function_beside_a_wildcard_option_is_reported_once() {
    let dir = workspace();
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"+experiment=*\", \"db.port=range(1,3)\"]\n",
    );
    write(
        dir.path(),
        "conf/experiment/large.yaml",
        "# @package _global_\nname: large\n",
    );

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:1:1: info: [unsupported-override] The override `db.port=range(1,3)` calls the sweep function `range()`, which hydrust does not read: this runtime context is not composed"
        ]
    );
}

/// `hydrust check call` states one launch: its `*` is not a pattern.
#[test]
fn test_check_call_does_not_expand_a_wildcard_option() {
    let dir = workspace();

    let result = call_in(dir.path(), &["+experiment=*", "nme=other"]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [incomplete(
            "conf/config.yaml:1:1",
            "the override '+experiment=*' is not expanded"
        )]
    );
}

const MODEL_SOURCE: &str =
    "class Model:\n    def __init__(self, size: int, name: str) -> None: ...\n";

/// A config root whose primary config builds `my_app.models.Model`, with `size` from the
/// primary config and `name` from the option of `db`.
fn model_workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    write(dir.path(), "my_app/__init__.py", "");
    write(dir.path(), "my_app/models.py", MODEL_SOURCE);
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - _self_\nmodel:\n  _target_: my_app.models.Model\n  size: 1\n",
    );
    write(
        dir.path(),
        "conf/db/mysql.yaml",
        "# @package _global_\nmodel:\n  name: main\n  port: 3306\n",
    );
    write(dir.path(), "conf/db/postgres.yaml", "port: 5432\n");
    dir
}

const FRAGMENT_MODEL: &str = "optim:\n  _target_: my_app.models.Model\n  size: 1\n";

const MISSING_NAME: &str = "Missing required parameter 'name' for 'Model.__init__'";

#[test]
fn test_a_marked_fragment_checked_alone_has_no_missing_argument() {
    let dir = model_workspace();
    let path = "conf/optim/adam.yaml";
    let check = |header: &str| {
        write(
            dir.path(),
            path,
            &format!("{header}\n{FRAGMENT_MODEL}  extra: 1\n"),
        );
        let result = check_in(dir.path(), &[path]);
        let lines: Vec<String> = result.lines().into_iter().map(str::to_string).collect();
        lines
    };
    let missing = format!("{path}:3:13: error: [missing-argument] {MISSING_NAME}");
    let unknown = format!(
        "{path}:5:3: error: [unknown-argument] Unknown parameter 'extra' for 'Model.__init__'"
    );

    assert_eq!(check("# @hydra"), [missing, unknown.clone()]);
    assert_eq!(check("# hydrust: fragment"), [unknown]);
}

#[test]
fn test_a_missing_value_in_a_fragment_is_reported_only_in_a_launch_that_loads_it() {
    let dir = model_workspace();
    let path = "conf/db/mysql.yaml";
    let model =
        "# @package _global_\nmodel:\n  _target_: my_app.models.Model\n  size: 1\n  name: ???\n";
    let primary = "defaults:\n  - db: mysql\n  - _self_\n";
    let missing = |line: u32| {
        format!(
            "{path}:{line}:9: warning: [missing-value] 'name' is MISSING ('???'); an override must supply it before 'instantiate'"
        )
    };
    write(dir.path(), "conf/config.yaml", primary);
    write(dir.path(), path, model);
    assert_eq!(check_in(dir.path(), &[path]).lines(), [missing(5)]);

    write(dir.path(), path, &format!("# hydrust: fragment\n{model}"));
    assert_eq!(check_in(dir.path(), &[path]).lines(), Vec::<&str>::new());

    // The project file makes the file a fragment, with no mark.
    write(dir.path(), path, model);
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n",
    );
    assert_eq!(check_in(dir.path(), &[path]).lines(), Vec::<&str>::new());
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), [missing(5)]);

    let supplied = format!("{primary}model:\n  name: main\n");
    write(dir.path(), "conf/config.yaml", &supplied);
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), Vec::<&str>::new());
}

#[test]
fn test_a_file_that_no_block_makes_runnable_is_a_fragment() {
    let dir = model_workspace();
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n",
    );
    write(dir.path(), "conf/optim/adam.yaml", FRAGMENT_MODEL);

    let result = check_in(dir.path(), &["conf/optim/adam.yaml"]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(result.lines(), Vec::<&str>::new());
}

#[test]
fn test_a_marked_fragment_is_checked_in_the_launch_that_loads_it() {
    let dir = model_workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - _self_\nmodel:\n  name: main\n",
    );
    let fragment = "# @package _global_\n# hydrust: fragment\ndefaults:\n  - _self_\nmodel:\n  _target_: my_app.models.Model\n  size: 1\n";
    write(dir.path(), "conf/db/mysql.yaml", fragment);

    let complete = check_in(dir.path(), &["conf"]);
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - db: mysql\n  - _self_\n",
    );
    let incomplete = check_in(dir.path(), &["conf"]);
    let alone = check_in(dir.path(), &["conf/db/mysql.yaml"]);

    assert_eq!(complete.lines(), Vec::<&str>::new());
    assert_eq!(incomplete.code, 1, "got: {}", incomplete.stderr);
    assert_eq!(
        incomplete.lines(),
        [format!(
            "conf/db/mysql.yaml:6:13: error: [missing-argument] {MISSING_NAME}"
        )]
    );
    assert_eq!(alone.lines(), Vec::<&str>::new());
}

#[test]
fn test_a_fragment_that_the_project_file_names_gets_a_warning() {
    let dir = model_workspace();
    let warning = "conf/db/base.yaml:1:12: warning: [conflicting-fragment] A `config-name` in hydrust.toml names this file, but the 'fragment' directive keeps it from running";
    let mark = "# hydrust: fragment\na: 1\n";
    let ignored = "# hydrust: fragment, ignore[conflicting-fragment]\na: 1\n";
    write(
        dir.path(),
        "app.py",
        "import hydra\n\n@hydra.main(config_path='conf/db', config_name='base')\ndef main(cfg): ...\n",
    );
    for (keys, content, expected) in [
        (
            "main = \"launch:main\"\nconfig-path = \"conf/db\"\nconfig-name = \"base\"",
            mark,
            vec![warning],
        ),
        (
            "main = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = [\"*\", \"db/base\"]",
            mark,
            vec![warning],
        ),
        (
            "main = \"launch:main\"\nconfig-path = \"conf/db\"\nconfig-name = \"base\"",
            ignored,
            vec![],
        ),
        (
            "main = \"launch:main\"\nconfig-path = \"conf/db\"\nconfig-name = \"*\"",
            mark,
            vec![],
        ),
        (
            "main = \"launch:main\"\nconfig-path = \"conf/db\"\nconfig-name = \"b*\"",
            mark,
            vec![],
        ),
        (
            "main = \"launch:main\"\nconfig-path = \"conf/db\"\nconfig-name = \"mysql\"",
            mark,
            vec![],
        ),
        (
            "main = \"launch:main\"\nconfig-path = \"conf/db\"\nconfig-name = \"base\"\nexclude = \"conf/db/base.yaml\"",
            mark,
            vec![],
        ),
        ("main = \"app:main\"", mark, vec![]),
    ] {
        write(
            dir.path(),
            "hydrust.toml",
            &format!("[[context]]\n{keys}\n"),
        );
        write(dir.path(), "conf/db/base.yaml", content);

        let result = check_in(dir.path(), &["conf/db/base.yaml"]);

        assert_eq!(result.code, 0, "{keys}: {}", result.stderr);
        assert_eq!(result.lines(), expected, "{keys}");
    }
}

#[test]
fn test_run_and_fragment_in_one_file_conflict() {
    let dir = model_workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\n# hydrust: fragment\na: 1\n",
    );

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:2:12: error: [invalid-hydra-parameter] A file cannot have both a 'run' and a 'fragment' directive"
        ]
    );
}

/// The arguments are checked after the merge, and each problem is reported where it is
/// written, also in a file outside the given paths.
#[test]
fn test_arguments_are_checked_in_the_composed_config() {
    let dir = model_workspace();

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/db/mysql.yaml:4:3: error: [unknown-argument] Unknown parameter 'port' for 'Model.__init__'"
        ]
    );

    write(
        dir.path(),
        "conf/db/mysql.yaml",
        "# @package _global_\nmodel:\n  name: main\n  port: 3306 # hydrust: ignore[unknown-argument]\n",
    );
    let ignored = check_in(dir.path(), &["conf"]);
    assert_eq!(ignored.code, 0, "got: {}", ignored.stderr);
    assert_eq!(ignored.lines(), Vec::<&str>::new());
}

#[test]
fn test_a_file_outside_the_given_paths_is_not_listed_when_its_rules_are_off() {
    let dir = model_workspace();

    let result = check_in(
        dir.path(),
        &["conf/config.yaml", "--ignore", "unknown-argument"],
    );

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(
        result.stdout.trim(),
        "OK - no issues found across 1 file(s)"
    );
}

/// A problem that only some launches of a file have names its launch.
#[test]
fn test_a_problem_of_one_launch_names_the_launch() {
    let dir = model_workspace();
    write(
        dir.path(),
        "conf/db/mysql.yaml",
        "# @package _global_\nmodel:\n  name: main\n",
    );
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config], run[--main launch:main -cp . -cn config db=postgres]\ndefaults:\n  - db: mysql\n  - _self_\nmodel:\n  _target_: my_app.models.Model\n  size: 1\n",
    );

    let result = check_in(dir.path(), &["conf/config.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:6:13: error: [missing-argument] Missing required parameter 'name' for 'Model.__init__' (runtime context: config db=postgres)"
        ]
    );
}

/// One launch gives the same problem twice, because it loads one config at two packages.
/// It counts as one launch.
#[test]
fn test_a_problem_that_one_launch_gives_twice_names_the_launch() {
    let dir = model_workspace();
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config], run[--main launch:main -cp . -cn config +gen.name=a +disc.name=b]\ndefaults:\n  - optim@gen: adam\n  - optim@disc: adam\n",
    );
    write(
        dir.path(),
        "conf/optim/adam.yaml",
        "_target_: my_app.models.Model\nsize: 1\n",
    );

    let result = check_in(dir.path(), &["conf"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(
        result.lines(),
        [
            "conf/optim/adam.yaml:1:11: error: [missing-argument] Missing required parameter 'name' for 'Model.__init__' (runtime context: config)"
        ]
    );
}

#[test]
fn test_a_problem_of_several_launches_outside_the_given_paths_is_reported_once() {
    let dir = model_workspace();
    write(dir.path(), "hydrust.toml", EXPERIMENTS);
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db: mysql\n  - _self_\nmodel:\n  _target_: my_app.models.Model\n  size: 1\n",
    );
    for name in ["small", "large"] {
        write(
            dir.path(),
            &format!("conf/experiment/{name}.yaml"),
            &format!("# @package _global_\nname: {name}\n"),
        );
    }

    for path in ["conf/config.yaml", "conf"] {
        let result = check_in(dir.path(), &[path]);

        assert_eq!(result.code, 1, "got: {}", result.stderr);
        assert_eq!(
            result.lines(),
            [
                "conf/db/mysql.yaml:4:3: error: [unknown-argument] Unknown parameter 'port' for 'Model.__init__'"
            ],
            "{path}"
        );
    }
}

/// The launch does not build a `_target_` that another config or an override replaces or
/// deletes, so its arguments are not checked. Hydra's own config is not composed, so a
/// `_target_` in it is still checked alone.
#[test]
fn test_a_replaced_target_is_not_checked_alone() {
    let dir = model_workspace();
    write(
        dir.path(),
        "my_app/models.py",
        &format!("{MODEL_SOURCE}class Derived:\n    def __init__(self, size: int) -> None: ...\n"),
    );
    write(
        dir.path(),
        "conf/model/base.yaml",
        "_target_: my_app.models.Model\nsize: 1\n",
    );
    let config = |run: &str, rest: &str| {
        write(
            dir.path(),
            "conf/config.yaml",
            &format!(
                "# hydrust: run[--main launch:main -cp . -cn config{run}]\ndefaults:\n  - model: base\n  - _self_\n{rest}"
            ),
        );
    };
    let derived = "model:\n  _target_: my_app.models.Derived\n";

    for (run, rest) in [
        ("", derived),
        (" model._target_=my_app.models.Derived", ""),
        (" ~model._target_", ""),
    ] {
        config(run, rest);
        let result = check_in(dir.path(), &["conf"]);
        assert_eq!(result.lines(), Vec::<&str>::new(), "{run} {rest}");
        assert_eq!(result.code, 0, "got: {}", result.stderr);
    }

    config("", &format!("{derived}  depth: 2\n"));
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:7:3: error: [unknown-argument] Unknown parameter 'depth' for 'Derived.__init__'"
        ]
    );

    config(
        "",
        &format!("{derived}hydra:\n  launcher:\n    _target_: my_app.models.Derived\n"),
    );
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:9:15: error: [missing-argument] Missing required parameter 'size' for 'Derived.__init__'"
        ]
    );
}

#[test]
fn test_an_unresolved_target_is_reported_where_it_is_written() {
    let dir = model_workspace();
    let typo = "error: [unresolved-reference] Symbol 'Typo' not found in module 'my_app.models'";
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config], run[--main launch:main -cp . -cn config +seed=1]\ndefaults:\n  - model: resnet\n",
    );
    let resnet = |target: &str| {
        write(
            dir.path(),
            "conf/model/resnet.yaml",
            &format!("_target_: {target}\nsize: 1\nname: a\n"),
        );
    };

    resnet("my_app.models.Typo");
    let expected = format!("conf/model/resnet.yaml:1:11: {typo}");
    for result in [
        call_in(dir.path(), &[]),
        check_in(dir.path(), &["conf/config.yaml"]),
        check_in(dir.path(), &["conf"]),
    ] {
        assert_eq!(result.lines(), [expected.as_str()]);
        assert_eq!(result.code, 1, "got: {}", result.stderr);
    }

    resnet("my_app.models.Typo # hydrust: ignore[unresolved-reference]");
    let ignored = call_in(dir.path(), &[]);
    assert_eq!(ignored.lines(), Vec::<&str>::new());

    resnet("my_app.models.Model");
    let result = call_in(dir.path(), &["model._target_=my_app.models.Typo"]);
    assert_eq!(result.lines(), [format!("conf/config.yaml:1:1: {typo}")]);
    assert_eq!(result.code, 1, "got: {}", result.stderr);

    let result = call_in(
        dir.path(),
        &["model._target_=${cls}", "+cls=my_app.models.Model"],
    );
    assert_eq!(result.lines(), Vec::<&str>::new());
}

#[test]
fn test_a_loaded_config_that_does_not_parse_is_reported() {
    let dir = workspace();
    write(dir.path(), "conf/db/mysql.yaml", "port: [\n");

    for (overrides, place, reason) in [
        (
            vec!["nme=other"],
            "conf/config.yaml:2:5",
            "Hydra rejects this runtime context",
        ),
        (
            vec!["db=mysql"],
            "conf/config.yaml:1:1",
            "Hydra rejects the override `db=mysql`",
        ),
    ] {
        let result = call_in(dir.path(), &overrides);
        let lines = result.lines();

        assert_eq!(lines.len(), 1, "got: {lines:?}");
        assert!(
            lines[0].starts_with(&format!(
                "{place}: error: [invalid-runtime-context] {reason}: Could not parse `"
            )),
            "got: {lines:?}"
        );
        assert!(lines[0].contains("mysql.yaml`: "), "got: {lines:?}");
        assert_eq!(result.code, 1, "got: {}", result.stderr);
    }

    let result = call_in(dir.path(), &["db=postgres"]);
    assert_eq!(result.lines(), Vec::<&str>::new());

    write(dir.path(), "conf/config.yaml", "name: [\n");
    let result = call_in(dir.path(), &[]);
    assert_eq!(result.lines().len(), 1, "got: {:?}", result.lines());
    assert!(!result.stdout.contains("invalid-runtime-context"));
}

/// A primary config whose `val` is `value`, with a mapping that merges onto it.
fn data_workspace(value: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    write(
        dir.path(),
        "app/__init__.py",
        "class Data:\n    def __init__(self, root, batch: int): ...\n",
    );
    write(
        dir.path(),
        "conf/config.yaml",
        &format!(
            "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - _self_\n  - model: base\n  - exp: fast\ntrain:\n  _target_: app.Data\n  root: /d\n  batch: 8\nval: {value}\nmodel:\n  batch: 8\n"
        ),
    );
    write(
        dir.path(),
        "conf/model/base.yaml",
        "_target_: app.Data\nroot: /d\n",
    );
    write(
        dir.path(),
        "conf/exp/fast.yaml",
        "# @package _global_\nval:\n  bogus: 2\n",
    );
    dir
}

const NOPE: &str = "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `nope=2`: Could not override `nope`: the config has no such key. To add the key, use `+nope=2`";
const VAL_NOT_CHECKED: &str = "conf/exp/fast.yaml:2:1: hint: [incomplete-runtime-context] 'val' is not checked in the composed config: it merges onto '${my_resolver:1}', which hydrust does not resolve";

#[test]
fn test_a_mapping_merged_onto_an_interpolation_is_checked_with_its_target() {
    let dir = data_workspace("${train}");

    for result in [check_in(dir.path(), &["conf"]), call_in(dir.path(), &[])] {
        assert_eq!(result.code, 1, "got: {}", result.stderr);
        assert_eq!(
            result.lines(),
            [
                "conf/exp/fast.yaml:3:3: error: [unknown-argument] Unknown parameter 'bogus' for 'Data.__init__'"
            ]
        );
    }
    assert_eq!(call_in(dir.path(), &["nope=2"]).lines(), [NOPE]);
}

/// Only `val` is not known. The `_target_` of `model` is still checked with the arguments of
/// both of its files.
#[test]
fn test_an_interpolation_that_is_not_resolved_turns_off_only_its_own_checks() {
    let dir = data_workspace("${my_resolver:1}");

    let hint = check_in(dir.path(), &["conf"]);
    assert_eq!(hint.code, 0, "got: {}", hint.stderr);
    assert_eq!(hint.lines(), [VAL_NOT_CHECKED]);
    let rejected = call_in(dir.path(), &["nope=2"]);
    assert_eq!(rejected.code, 1, "got: {}", rejected.stderr);
    assert_eq!(rejected.lines(), [NOPE, VAL_NOT_CHECKED]);

    write(
        dir.path(),
        "conf/model/base.yaml",
        "_target_: app.Data\nrooot: /d\n",
    );
    assert_eq!(
        check_in(dir.path(), &["conf"]).lines(),
        [
            VAL_NOT_CHECKED,
            "conf/model/base.yaml:1:11: error: [missing-argument] Missing required parameter 'root' for 'Data.__init__'",
            "conf/model/base.yaml:2:1: error: [unknown-argument] Unknown parameter 'rooot' for 'Data.__init__'",
        ]
    );
}

/// The names of the arguments are checked, and not the type of the unknown value.
#[test]
fn test_a_node_above_an_unknown_value_is_still_checked() {
    let dir = data_workspace("1");
    write(dir.path(), "conf/model/base.yaml", "size: 1\n");
    write(
        dir.path(),
        "conf/exp/fast.yaml",
        "# @package _global_\ntrain:\n  batch: {n: ???}\n  bogus: 2\n",
    );
    let config = |batch: &str| {
        write(
            dir.path(),
            "conf/config.yaml",
            &format!(
                "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults: [_self_, {{exp: fast}}]\ntrain:\n  _target_: app.Data\n  root: /d\n{batch}"
            ),
        );
    };
    let bogus = "conf/exp/fast.yaml:4:3: error: [unknown-argument] Unknown parameter 'bogus' for 'Data.__init__'";

    config("  batch: ${my_resolver:1}\n");
    assert_eq!(
        check_in(dir.path(), &["conf"]).lines(),
        [
            "conf/exp/fast.yaml:3:3: hint: [incomplete-runtime-context] 'train.batch' is not checked in the composed config: it merges onto '${my_resolver:1}', which hydrust does not resolve",
            bogus,
        ]
    );

    // With an unknown `_args_`, the call is not known.
    config("  _args_: ${my_resolver:1}\n");
    write(
        dir.path(),
        "conf/exp/fast.yaml",
        "# @package _global_\ntrain:\n  _args_: {n: 1}\n",
    );
    assert_eq!(
        check_in(dir.path(), &["conf"]).lines(),
        [
            "conf/exp/fast.yaml:3:3: hint: [incomplete-runtime-context] 'train._args_' is not checked in the composed config: it merges onto '${my_resolver:1}', which hydrust does not resolve"
        ]
    );
}

#[test]
fn test_hydra_keys_can_be_interpolations() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    write(
        dir.path(),
        "app/__init__.py",
        "class Data:\n    def __init__(self, root, batch: int, *, seed: int): ...\n",
    );
    for header in ["", "# hydrust: run[--main launch:main -cp . -cn config]\n"] {
        let check = |node: &str| {
            let config =
                format!("{header}a: [/d, 8]\nf: true\nc: all\nm:\n  _target_: app.Data\n{node}");
            write(dir.path(), "conf/config.yaml", &config);
            let result = check_in(dir.path(), &["conf", "--ignore", "no-runtime-context"]);
            let rule = |line: &String| {
                let (_, rest) = line.split_once('[').unwrap();
                rest.replacen(']', ":", 1)
            };
            result
                .lines()
                .iter()
                .map(|line| rule(&line.to_string()))
                .collect::<Vec<_>>()
        };

        assert_eq!(check("  _args_: ${a}\n  seed: 1\n"), Vec::<String>::new());
        assert_eq!(
            check("  _recursive_: ${f}\n  _convert_: ${c}\n  root: [1]\n  batch: x\n  seed: 1\n"),
            [
                "invalid-argument-type: Invalid value for 'batch' of 'Data.__init__': expected 'int', found 'Literal[\"x\"]'"
            ]
        );
        assert_eq!(
            check("  _partial_: ${f}\n  root: ???\n  bogus: 1\n"),
            ["unknown-argument: Unknown parameter 'bogus' for 'Data.__init__'"]
        );
        assert_eq!(
            check("  _args_: ${a}\n  bogus: 1\n"),
            [
                "missing-argument: Missing required parameter 'seed' for 'Data.__init__'",
                "unknown-argument: Unknown parameter 'bogus' for 'Data.__init__'",
            ]
        );
        for value in ["x-${a}", "1"] {
            let found = check(&format!("  _args_: {value}\n  seed: 1\n"));
            assert!(
                found.contains(
                    &"invalid-hydra-parameter: Invalid value for '_args_': must be a list"
                        .to_string()
                ),
                "got: {found:?}"
            );
        }
    }
}

#[test]
fn test_the_incomplete_hint_can_be_turned_off() {
    let dir = data_workspace("${my_resolver:1}");
    let fast = |header: &str, comment: &str| {
        write(
            dir.path(),
            "conf/exp/fast.yaml",
            &format!("# @package _global_\n{header}val:{comment}\n  bogus: 2\n"),
        );
    };
    let rule = "incomplete-runtime-context";

    let result = check_in(dir.path(), &["conf", "--ignore", rule]);
    assert_eq!(result.lines(), Vec::<&str>::new());
    let ignore = format!("# hydrust: ignore[{rule}]");
    for (header, comment) in [
        (format!("{ignore}\n"), String::new()),
        (String::new(), format!(" {ignore}")),
    ] {
        fast(&header, &comment);
        let result = check_in(dir.path(), &["conf"]);
        assert_eq!(result.lines(), Vec::<&str>::new(), "{header}{comment}");
    }
}

#[test]
fn test_a_hint_of_several_launches_is_reported_once() {
    let dir = data_workspace("${my_resolver:1}");
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [[], [\"train.batch=9\"]]\n",
    );
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), [VAL_NOT_CHECKED]);
}

#[test]
fn test_a_launch_that_config_store_can_change_keeps_the_check_of_each_file() {
    let dir = data_workspace("1");
    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config]\ndefaults:\n  - base_schema\n  - model: base\n",
    );
    assert_eq!(
        check_in(dir.path(), &["conf"]).lines(),
        [
            "conf/config.yaml:3:5: error: [unresolved-default] Could not find the config `base_schema`: it is not in the config search path. If code that hydrust does not read stores it in `ConfigStore`, this is a false error",
            "conf/model/base.yaml:1:11: error: [missing-argument] Missing required parameter 'batch' for 'Data.__init__'",
        ]
    );
}
