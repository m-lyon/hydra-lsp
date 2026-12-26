//! End-to-end tests for contexts: the Hydra flags of `hydrust check call`, the project file and
//! the `run` directive of `hydrust check`, and the `unresolved-default` rule they make
//! possible.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const HYDRUST: &str = env!("CARGO_BIN_EXE_hydrust");

/// A primary config that selects one option that exists and one that does not.
const PRIMARY: &str = "defaults:\n  - db@main: mysql\n  - db: oracle\n";

const UNRESOLVED_ORACLE: &str = "conf/config.yaml:3:9: error: [unresolved-default] Could not find the config `db/oracle`: the config group `db` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error";

const MAIN_SOURCE: &str = "import hydra\n\n\n@hydra.main(version_base=None, config_path=\"../conf\", config_name=\"config\")\ndef main(cfg):\n    pass\n\n\n@hydra.main(config_path=CONFIG_DIR, config_name=\"config\")\ndef dynamic(cfg):\n    pass\n\n\ndef plain(cfg):\n    pass\n";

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

fn check_in(dir: &Path, args: &[&str]) -> CheckOutput {
    run_in(dir, &["check"], args)
}

fn call_in(dir: &Path, args: &[&str]) -> CheckOutput {
    run_in(dir, &["check", "call"], args)
}

/// `hydrust check call` for a launch by [`LAUNCHER`].
fn launch_in(dir: &Path, args: &[&str]) -> CheckOutput {
    run_in(dir, &["check", "call", "--main", "launch:main"], args)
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

/// Code that launches a config. hydrust does not read its `version_base`.
const LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=VERSION, config_path=None)\ndef main(cfg): ...\n";

fn write(dir: &Path, path: &str, contents: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A config root `conf`, a second root `extra` and a Python package `app`.
fn workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    write(dir.path(), "conf/config.yaml", PRIMARY);
    write(dir.path(), "conf/db/mysql.yaml", "port: 3306\n");
    write(
        dir.path(),
        "extra/experiment/baseline.yaml",
        "defaults:\n  - /db: sqlite\nname: baseline\n",
    );
    write(dir.path(), "extra/experiment/plain.yaml", "name: plain\n");
    write(dir.path(), "app/__init__.py", "");
    write(dir.path(), "app/cli.py", MAIN_SOURCE);
    dir
}

fn workspace_with_no_hydra_call() -> TempDir {
    let dir = workspace();
    fs::remove_file(dir.path().join("app/cli.py")).unwrap();
    dir
}

const NO_CONTEXT_PRIMARY: &str = "conf/config.yaml:1:1: hint: [no-runtime-context] No runtime context: the defaults list is not checked";

const NO_CONTEXT_BASELINE: &str = "extra/experiment/baseline.yaml:1:1: hint: [no-runtime-context] No runtime context: the defaults list is not checked";

const UNRESOLVED_SQLITE: &str = "extra/experiment/baseline.yaml:2:10: error: [unresolved-default] Could not find the config `db/sqlite`: the config group `db` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error";

#[test]
fn test_no_declaration_keeps_the_single_file_check() {
    let dir = workspace_with_no_hydra_call();

    let result = check_in(dir.path(), &["."]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    // The two configs with a defaults list. The plain files are still skipped.
    assert_eq!(result.lines(), [NO_CONTEXT_PRIMARY, NO_CONTEXT_BASELINE]);
}

#[test]
fn test_flags_alone_check_the_primary_config() {
    let dir = workspace();

    for args in [
        ["-cp", "conf", "-cn", "config"],
        ["--config-path", "conf", "--config-name", "config"],
        ["--config-path=conf", "--config-name=config.yaml", "-w", "."],
    ] {
        let result = launch_in(dir.path(), &args);
        assert_eq!(result.code, 1, "got: {}", result.stderr);
        assert_eq!(result.lines(), [UNRESOLVED_ORACLE], "{args:?}");
    }
}

/// A search root reached through a symlink still holds the canonical targets: an
/// absolute root through a symlinked directory, and a relative root that is a symlink.
#[cfg(unix)]
#[test]
fn test_a_symlinked_search_root_holds_the_target() {
    let dir = workspace();
    let linked = TempDir::new().unwrap();
    let link = linked.path().join("project");
    std::os::unix::fs::symlink(dir.path(), &link).unwrap();
    std::os::unix::fs::symlink(dir.path().join("conf"), dir.path().join("conf_link")).unwrap();

    let absolute = format!("{}/conf", link.display());
    for root in [absolute.as_str(), "conf_link"] {
        let result = launch_in(dir.path(), &["-cp", root, "-cn", "config"]);
        assert_eq!(result.code, 1, "got: {}", result.stderr);
        assert_eq!(result.lines(), [UNRESOLVED_ORACLE], "{root}");
    }
}

#[test]
fn test_cli_takes_overrides_and_no_paths() {
    let dir = workspace();

    let result = launch_in(
        dir.path(),
        &[
            "-cp",
            "conf",
            "-cn",
            "config",
            "-cd",
            "extra",
            "+experiment=baseline",
            "db=mysql",
        ],
    );
    assert_eq!(result.code, 1, "got: {}", result.stderr);
    // The launch also checks the experiment file it loads. It does not load `db/oracle`.
    assert_eq!(result.lines(), [UNRESOLVED_SQLITE]);

    let result = launch_in(
        dir.path(),
        &["-cp", "conf", "-cn", "config", "conf/config.yaml"],
    );
    assert_eq!(result.code, 2);
    assert!(
        result
            .stderr
            .contains("`conf/config.yaml` is not an override"),
        "got: {}",
        result.stderr
    );
    assert_eq!(result.stdout, "");
}

/// `call` is a subcommand of `check`, so a directory named `call` is written `./call`.
/// `help` is not a subcommand: it is a path.
#[test]
fn test_a_directory_named_call_is_written_with_a_dot() {
    let dir = workspace_with_no_hydra_call();
    write(dir.path(), "call/config.yaml", "_target_: builtins.dict\n");

    let result = check_in(dir.path(), &["./call"]);
    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert!(
        result.stdout.contains("across 1 file(s)"),
        "got: {}",
        result.stdout
    );

    // An option before `call` makes `call` look like a path.
    let result = check_in(
        dir.path(),
        &["-w", ".", "call", "-cp", "conf", "-cn", "config"],
    );
    assert_eq!(result.code, 2);
    assert!(
        result.stderr.contains("after `call`"),
        "got: {}",
        result.stderr
    );

    // After a path, `call` is a path too.
    let result = check_in(
        dir.path(),
        &[
            "conf/config.yaml",
            "call",
            "--disable-rule",
            "no-runtime-context",
        ],
    );
    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert!(
        result.stdout.contains("across 2 file(s)"),
        "got: {}",
        result.stdout
    );

    let result = check_in(dir.path(), &["help"]);
    assert_eq!(result.code, 2);
    assert!(
        result.stderr.contains("Path not found: help"),
        "got: {}",
        result.stderr
    );
}

/// `check` takes no Hydra flags and no overrides: those belong to `check call`.
#[test]
fn test_check_takes_only_paths() {
    let dir = workspace();
    write(dir.path(), "broken.yaml", "a: [\n");

    for args in [
        &["-cn", "config", "."][..],
        &["--config-path=conf", "."],
        &[".", "--main", "app.cli:main"],
    ] {
        let result = check_in(dir.path(), args);
        assert_eq!(result.code, 2, "{args:?}");
        assert!(
            result.stderr.contains("use `hydrust check call`"),
            "got: {}",
            result.stderr
        );
        assert_eq!(result.stdout, "", "{args:?}");
    }

    let result = check_in(dir.path(), &["conf/config.yaml", "~db"]);
    assert_eq!(result.code, 2);
    assert!(
        result.stderr.contains("Path not found: ~db"),
        "got: {}",
        result.stderr
    );

    // A walked file that is not Hydra text is skipped, so it cannot fail to parse.
    let result = check_in(dir.path(), &["."]);
    assert_eq!(result.code, 1, "got: {}{}", result.stdout, result.stderr);
    assert!(
        !result.stdout.contains("broken.yaml"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_a_bad_override_is_a_usage_error() {
    let dir = workspace();

    let result = launch_in(dir.path(), &["-cp", "conf", "-cn", "config", "+db"]);

    assert_eq!(result.code, 2);
    assert!(
        result
            .stderr
            .contains("invalid override `+db`: expected `key=value`"),
        "got: {}",
        result.stderr
    );
}

#[test]
fn test_a_launch_must_name_the_code_that_launches_it() {
    let dir = workspace();
    let config = ["-cp", "conf", "-cn", "config"];

    let result = call_in(dir.path(), &config);
    assert_eq!(result.code, 2);
    assert!(
        result
            .stderr
            .contains("<--main <MODULE:FUNCTION>|--compose <MODULE[:FUNCTION]>>"),
        "got: {}",
        result.stderr
    );

    let both = ["--main", "launch:main", "--compose", "launch"];
    let result = call_in(dir.path(), &both);
    assert_eq!(result.code, 2);
    assert!(
        result.stderr.contains("cannot be used with"),
        "got: {}",
        result.stderr
    );
}

#[test]
fn test_no_path_and_no_primary_is_a_usage_error() {
    let dir = workspace();

    for args in [&["db=mysql"][..], &["-cd", "extra"], &[]] {
        let result = launch_in(dir.path(), args);
        assert_eq!(result.code, 2, "{args:?}");
    }
    assert_eq!(check_in(dir.path(), &[]).code, 2);

    // With no config path, the search path is empty, as in Hydra.
    let result = launch_in(dir.path(), &["-cn", "config"]);
    assert_eq!(result.code, 2);
    assert!(
        result
            .stderr
            .contains("Could not find the primary config `config`"),
        "got: {}",
        result.stderr
    );

    let result = launch_in(dir.path(), &["-cp", "conf", "-cn", "train"]);
    assert_eq!(result.code, 2);
    assert!(
        result
            .stderr
            .contains("Could not find the primary config `train`"),
        "got: {}",
        result.stderr
    );
}

#[test]
fn test_short_flags_do_not_clash() {
    let dir = workspace();

    // `-p` and `-w` keep their meaning beside `-cp`.
    let result = launch_in(
        dir.path(),
        &["-cp", "conf", "-cn", "config", "-w", ".", "-p", "python3"],
    );

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(result.lines(), [UNRESOLVED_ORACLE]);
}

#[test]
fn test_main_supplies_the_config_path_and_name() {
    let dir = workspace();

    let result = call_in(dir.path(), &["--main", "app.cli:main"]);
    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(result.lines(), [UNRESOLVED_ORACLE]);

    // An explicit flag wins over the decorator.
    write(dir.path(), "conf/train.yaml", "defaults:\n  - db: mysql\n");
    let result = call_in(dir.path(), &["--main", "app.cli:main", "-cn", "train"]);
    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(result.lines(), Vec::<&str>::new());
}

#[test]
fn test_main_that_cannot_be_read_is_a_usage_error() {
    let dir = workspace();

    for (main, message) in [
        ("app.cli", "`app.cli` is not `module:function`"),
        (
            "app.missing:main",
            "could not find the module `app.missing`",
        ),
        (
            "app.cli:other",
            "the module `app.cli` has no top-level function `other`",
        ),
        (
            "app.cli:plain",
            "`app.cli:plain` has no `@hydra.main` decorator",
        ),
        (
            "app.cli:dynamic",
            "`config_path` of the `@hydra.main` decorator of `dynamic` is not a string literal",
        ),
    ] {
        let result = call_in(dir.path(), &["--main", main]);
        assert_eq!(result.code, 2, "{main}");
        assert!(result.stderr.contains(message), "got: {}", result.stderr);
        assert_eq!(result.stdout, "", "{main}");
    }
}

const PROJECT_BLOCK: &str = "main = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\nconfig-dir = \"extra\"\noverrides = [\"+experiment=*\"]\n";

#[test]
fn test_project_file_gives_each_file_its_contexts() {
    for (name, table) in [
        ("hydrust.toml", "[[context]]"),
        ("pyproject.toml", "[[tool.hydrust.context]]"),
    ] {
        let dir = workspace();
        write(dir.path(), name, &format!("{table}\n{PROJECT_BLOCK}"));

        let result = check_in(dir.path(), &["."]);

        assert_eq!(result.code, 1, "got: {}", result.stderr);
        assert_eq!(
            result.lines(),
            [UNRESOLVED_ORACLE, UNRESOLVED_SQLITE],
            "{name}"
        );
    }
}

/// A `?` in the path of the workspace is not a wildcard of `config-dir`. Windows cannot
/// name a directory so, but its canonical paths start with `\\?\`.
#[cfg(not(windows))]
#[test]
fn test_a_wildcard_character_in_the_workspace_path_is_literal() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("odd?dir");
    write(&root, "launch.py", LAUNCHER);
    write(&root, "conf/config.yaml", PRIMARY);
    write(&root, "conf/db/mysql.yaml", "port: 3306\n");
    write(
        &root,
        "extra/experiment/baseline.yaml",
        "defaults:\n  - /db: sqlite\nname: baseline\n",
    );
    write(
        &root,
        "hydrust.toml",
        &format!("[[context]]\n{PROJECT_BLOCK}"),
    );

    let result = check_in(&root, &["."]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(result.lines(), [UNRESOLVED_ORACLE, UNRESOLVED_SQLITE]);
}

#[test]
fn test_a_file_that_a_context_reaches_counts_as_a_hydra_file() {
    let dir = workspace();
    let before = check_in(dir.path(), &["extra/experiment"]);
    assert_eq!(before.lines(), [NO_CONTEXT_BASELINE]);

    write(
        dir.path(),
        "hydrust.toml",
        &format!("[[context]]\n{PROJECT_BLOCK}"),
    );
    let json = Command::new(HYDRUST)
        .args(["check", "extra/experiment", "-v", "error", "-f", "json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let files: Vec<&str> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["file"].as_str().unwrap())
        .collect();
    assert_eq!(
        files,
        [
            "extra/experiment/baseline.yaml",
            "extra/experiment/plain.yaml",
            // Outside the given path, with a problem the launches report.
            "conf/config.yaml",
        ]
    );

    // A fragment is not: `conf/db/mysql.yaml` is in a declared directory, and no
    // launch names it.
    let fragment = check_in(dir.path(), &["conf/db"]);
    assert!(
        fragment.stderr.contains("none appear to be Hydra configs"),
        "got: {}",
        fragment.stderr
    );
}

#[test]
fn test_hydrust_toml_wins_over_pyproject() {
    let dir = workspace_with_no_hydra_call();
    write(
        dir.path(),
        "pyproject.toml",
        &format!("[[tool.hydrust.context]]\n{PROJECT_BLOCK}"),
    );
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"elsewhere\"\nconfig-name = \"config\"\n",
    );

    let result = check_in(dir.path(), &["."]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(result.lines(), [NO_CONTEXT_PRIMARY, NO_CONTEXT_BASELINE]);
}

#[test]
fn test_project_file_is_read_at_the_workspace_root() {
    let dir = workspace_with_no_hydra_call();
    write(dir.path(), "conf/launch.py", LAUNCHER);
    write(
        dir.path(),
        "conf/hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \".\"\nconfig-name = \"config\"\n",
    );

    let nested = check_in(dir.path(), &["conf"]);
    assert_eq!(nested.lines(), [NO_CONTEXT_PRIMARY]);

    let as_workspace = check_in(dir.path(), &["conf", "--workspace", "conf"]);
    assert_eq!(as_workspace.lines(), [UNRESOLVED_ORACLE]);
}

/// The search for the project file goes up from the workspace root, as ty does. Paths
/// in the file start at its own directory.
#[test]
fn test_project_file_is_found_above_the_workspace_root() {
    let dir = workspace();
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n",
    );

    let result = check_in(&dir.path().join("app"), &["../conf"]);
    // A file outside the current directory is shown with its absolute path.
    let lines = result.lines();
    assert_eq!(lines.len(), 1, "got {lines:?}");
    assert!(lines[0].ends_with(UNRESOLVED_ORACLE), "got {lines:?}");
}

#[test]
fn test_bad_project_file_is_fatal() {
    for contents in [
        "[[context]\n",
        "[[context]]\nconfig_path = \"conf\"\n",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\noverrides = [\"db\"]\n",
        // The `pyproject.toml` form in a `hydrust.toml`.
        "[[tool.hydrust.context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n",
    ] {
        let dir = workspace();
        write(dir.path(), "hydrust.toml", contents);

        let result = check_in(dir.path(), &["."]);

        assert_eq!(result.code, 2, "{contents}");
        assert!(
            result.stderr.contains("hydrust.toml"),
            "got: {}",
            result.stderr
        );
    }
}

#[test]
fn test_a_tool_table_is_reported_in_hydrust_toml_only() {
    let block = "[[tool.hydrust.context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n";

    let dir = workspace();
    write(dir.path(), "hydrust.toml", block);
    // A correct `pyproject.toml` beside it does not hide the mistake.
    write(dir.path(), "pyproject.toml", block);
    let result = check_in(dir.path(), &["."]);
    assert_eq!(result.code, 2);
    assert!(
        result
            .stderr
            .contains("`hydrust.toml` takes `[[context]]` at the top level"),
        "got: {}",
        result.stderr
    );

    let dir = workspace();
    write(
        dir.path(),
        "pyproject.toml",
        &format!("[tool.ruff]\nline-length = 100\n\n{block}"),
    );
    let result = check_in(dir.path(), &["."]);
    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(result.lines(), [UNRESOLVED_ORACLE, NO_CONTEXT_BASELINE]);
}

/// The project file and the `run` directive do not combine: each gives contexts of its
/// own, and the file is checked in all of them.
#[test]
fn test_run_directive_adds_a_context_to_the_project_file() {
    let dir = workspace();
    write(
        dir.path(),
        "hydrust.toml",
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\nconfig-dir = \"other\"\n",
    );
    write(dir.path(), "other/db/oracle.yaml", "");

    // `other` holds `db/oracle` for the project context.
    let project_only = check_in(dir.path(), &["conf/config.yaml"]);
    assert_eq!(project_only.code, 0, "got: {}", project_only.stderr);
    assert_eq!(project_only.lines(), Vec::<&str>::new());

    // The directive does not take `config-dir` from the project file.
    write(
        dir.path(),
        "conf/config.yaml",
        &format!("# hydrust: run[--main launch:main -cp . -cn config]\n{PRIMARY}"),
    );
    let both = check_in(dir.path(), &["conf/config.yaml"]);
    assert_eq!(both.code, 1, "got: {}", both.stderr);
    assert_eq!(
        both.lines(),
        [
            "conf/config.yaml:4:9: error: [unresolved-default] Could not find the config `db/oracle`: the config group `db` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error"
        ]
    );
}

#[test]
fn test_run_directive_states_the_context_of_a_file() {
    let dir = workspace();
    write(
        dir.path(),
        "extra/experiment/baseline.yaml",
        "# hydrust: run[--main launch:main -cp ../../conf -cn config -cd .. +experiment=baseline]\ndefaults:\n  - /db: sqlite\n",
    );

    let result = check_in(dir.path(), &["extra/experiment/baseline.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stderr);
    // The launch also checks the primary config, which is outside the given path.
    assert_eq!(
        result.lines(),
        [
            "extra/experiment/baseline.yaml:3:10: error: [unresolved-default] Could not find the config `db/sqlite`: the config group `db` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error",
            UNRESOLVED_ORACLE,
        ]
    );
}

#[test]
fn test_run_directive_that_does_not_reach_the_file_is_an_error() {
    let dir = workspace();
    write(
        dir.path(),
        "conf/db/postgres.yaml",
        "# hydrust: run[--main launch:main -cp .. -cn config]\nport: 5432\n",
    );
    write(
        dir.path(),
        "conf/db/mysql.yaml",
        "# hydrust: run[--main launch:main -cp .. -cn config], run[--main app.cli:dynamic]\nport: 3306\n",
    );

    let result = check_in(dir.path(), &["conf/db/postgres.yaml", "conf/db/mysql.yaml"]);

    assert_eq!(result.code, 1);
    assert_eq!(
        result.lines(),
        [
            "conf/db/postgres.yaml:1:12: error: [invalid-hydra-parameter] Invalid 'run' directive: the runtime context does not reach this file",
            "conf/db/mysql.yaml:1:55: error: [invalid-hydra-parameter] Invalid 'run' directive: `config_path` of the `@hydra.main` decorator of `dynamic` is not a string literal",
            UNRESOLVED_ORACLE,
        ]
    );
}

#[test]
fn test_unresolved_default_can_be_suppressed() {
    let dir = workspace();
    let flags = ["-cp", "conf", "-cn", "config"];
    let lines = |extra: &[&str]| {
        let args: Vec<&str> = flags.iter().chain(extra).copied().collect();
        let result = launch_in(dir.path(), &args);
        result.lines().len()
    };
    assert_eq!(lines(&[]), 1);
    assert_eq!(lines(&["--ignore", "unresolved-default"]), 0);

    let escalated = launch_in(
        dir.path(),
        &[
            "-cp",
            "conf",
            "-cn",
            "config",
            "--error",
            "unresolved-default",
        ],
    );
    assert_eq!(escalated.code, 1);

    write(
        dir.path(),
        "conf/config.yaml",
        &format!("# hydrust: ignore[unresolved-default]\n{PRIMARY}"),
    );
    assert_eq!(lines(&[]), 0);

    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - db: mysql\n  - db: oracle  # hydrust: ignore[unresolved-default]\n  - db: sqlite\n",
    );
    let inline = launch_in(dir.path(), &flags);
    assert_eq!(
        inline.lines(),
        [
            "conf/config.yaml:4:9: error: [unresolved-default] Could not find the config `db/sqlite`: the config group `db` has no such option. If `hydra-zen` or an installed package stores it in `ConfigStore`, this is a false error"
        ]
    );
}

const UNRESOLVED_YML: &str = "conf/yml.yaml:2:9: error: [unresolved-default] Could not find the config `db/sqlite.yml`: the config group `db` has no such option. Hydra adds `.yaml` to a `.yml` name from `version_base=\"1.2\"`: rename the file to `.yaml`";

/// A workspace whose primary config `yml` selects the `.yml` file `db/sqlite.yml`.
fn yml_workspace() -> TempDir {
    let dir = workspace();
    write(dir.path(), "conf/db/sqlite.yml", "file: db\n");
    write(
        dir.path(),
        "conf/yml.yaml",
        "defaults:\n  - db: sqlite.yml\n",
    );
    dir
}

#[test]
fn test_the_version_base_of_main_decides_whether_a_yml_name_is_found() {
    let dir = yml_workspace();

    // With an unknown `version_base`, a `.yml` name is accepted.
    let result = launch_in(dir.path(), &["-cp", "conf", "-cn", "yml"]);
    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(result.lines(), Vec::<&str>::new());

    // The decorator of `app.cli:main` has `version_base=None`.
    let result = call_in(dir.path(), &["--main", "app.cli:main", "-cn", "yml"]);
    assert_eq!(result.code, 1, "got: {}", result.stderr);
    assert_eq!(result.lines(), [UNRESOLVED_YML]);

    // Without `version_base`, Hydra keeps a `.yml` name.
    write(
        dir.path(),
        "app/compat.py",
        "import hydra\n\n\n@hydra.main(config_path=\"../conf\", config_name=\"yml\")\ndef main(cfg):\n    pass\n",
    );
    let result = call_in(dir.path(), &["--main", "app.compat:main"]);
    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert_eq!(result.lines(), Vec::<&str>::new());
}

/// A model whose `width` only the group `size` supplies, and a `compose` call for it.
fn inferred_workspace(compose_arguments: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "launch.py", LAUNCHER);
    write(
        dir.path(),
        "models.py",
        "class Model:\n    def __init__(self, depth: int, width: int): ...\n",
    );
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - size: small\n  - _self_\nmodel:\n  _target_: models.Model\n  depth: 2\n",
    );
    write(
        dir.path(),
        "conf/size/small.yaml",
        "# @package model\nwidth: 1\n",
    );
    write(dir.path(), "conf/size/none.yaml", "# @package model\n");
    write(
        dir.path(),
        "tests/test_model.py",
        &format!(
            "from hydra import compose, initialize\n\n\ndef test_model():\n    with initialize(config_path=\"../conf\", version_base=None):\n        cfg = compose({compose_arguments})\n"
        ),
    );
    dir
}

const MISSING_WIDTH: &str = "conf/config.yaml:5:13: error: [missing-argument] Missing required parameter 'width' for 'Model.__init__'";

#[test]
fn test_a_compose_call_gives_the_context_of_its_primary_config() {
    let dir = inferred_workspace("config_name=\"config\"");
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), Vec::<&str>::new());

    let dir = inferred_workspace("config_name=\"config\", overrides=[\"size=none\"]");
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), [MISSING_WIDTH]);

    // No call names the config, so it is checked alone.
    let dir = inferred_workspace("config_name=name");
    assert_eq!(
        check_in(dir.path(), &["conf"]).lines(),
        [
            "conf/config.yaml:1:1: hint: [no-runtime-context] No runtime context: the defaults list is not checked",
            MISSING_WIDTH
        ]
    );
}

#[test]
fn test_a_compose_call_is_checked_beside_a_declared_context() {
    const PROJECT: &str =
        "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n";
    let check = |overrides: &str, header: &str, project: Option<&str>| {
        let dir = inferred_workspace(&format!("config_name=\"config\", overrides={overrides}"));
        let config = fs::read_to_string(dir.path().join("conf/config.yaml")).unwrap();
        write(
            dir.path(),
            "conf/config.yaml",
            &format!("{header}\n{config}"),
        );
        if let Some(project) = project {
            write(dir.path(), "hydrust.toml", project);
        }
        let result = check_in(dir.path(), &["conf"]);
        let lines: Vec<String> = result.lines().into_iter().map(str::to_string).collect();
        lines
    };
    let missing = "conf/config.yaml:6:13: error: [missing-argument] Missing required parameter 'width' for 'Model.__init__'";
    let in_call = format!("{missing} (runtime context: config size=none)");
    let rejected = format!(
        "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `size=tal`: Could not find the config `size/tal`: the config group `size` has no such option {AT_CALL}"
    );
    let run = "# hydrust: run[--main launch:main -cp . -cn config]";
    for (header, project) in [(run, None), ("", Some(PROJECT))] {
        assert_eq!(check("[\"size=none\"]", header, project), [&*in_call]);
        assert_eq!(check("[\"size=tal\"]", header, project), [&*rejected]);
        assert!(check("[]", header, project).is_empty());
    }

    // The call and the directive state the same context.
    let run = "# hydrust: run[--main launch:main -cp . -cn config size=none]";
    assert_eq!(check("[\"size=none\"]", run, None), [missing]);
    let project = format!("{PROJECT}overrides = [\"size=tal\"]\n");
    let run = "# hydrust: run[--main launch:main -cp . -cn config size=tal]";
    for (header, project) in [(run, None), ("", Some(&*project))] {
        let lines = check("[\"size=tal\"]", header, project);
        let [line] = lines.as_slice() else {
            panic!("{lines:?}");
        };
        assert!(line.contains("[invalid-runtime-context]"), "{line}");
        assert!(!line.contains(AT_CALL), "{line}");
    }

    let fragment = "# hydrust: fragment";
    assert!(check("[\"size=tal\"]", fragment, None).is_empty());
}

const AT_CALL: &str = "(from tests/test_model.py:6)";

#[test]
fn test_an_override_that_hydra_rejects_in_a_compose_call_is_an_error() {
    for (overrides, reason) in [
        ("size=tal", "Could not find the config `size/tal`"),
        ("size", ""),
        ("size=small,none", "it is a sweep"),
    ] {
        let arguments = format!("config_name=\"config\", overrides=[\"{overrides}\"]");
        let result = check_in(inferred_workspace(&arguments).path(), &["conf"]);
        assert_eq!(result.code, 1, "{overrides}: {}", result.stdout);
        let lines = result.lines();
        // The argument that the override fails to supply is not reported too.
        let [line] = lines.as_slice() else {
            panic!("{overrides}: {}", result.stdout);
        };
        let start = format!(
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `{overrides}`: {reason}"
        );
        assert!(line.starts_with(&start), "{line}");
        assert!(line.ends_with(AT_CALL), "{line}");

        // The comment works on each line of the call.
        for arguments in [
            format!("{arguments})  # hydrust: ignore[invalid-runtime-context]\n        print("),
            format!(
                "config_name=\"config\", overrides=[\n            \"{overrides}\",  # hydrust: ignore[invalid-runtime-context]\n        ]"
            ),
        ] {
            let result = check_in(inferred_workspace(&arguments).path(), &["conf"]);
            assert_eq!(result.lines(), Vec::<&str>::new(), "{arguments}");
        }

        let arguments =
            format!("{arguments})  # hydrust: ignore[missing-argument]\n        print(");
        let result = check_in(inferred_workspace(&arguments).path(), &["conf"]);
        assert_eq!(result.lines().len(), 1, "{}", result.stdout);
    }
}

#[test]
fn test_a_rejected_call_hides_the_missing_values_of_the_config() {
    let check = |arguments: &str| {
        let dir = inferred_workspace(arguments);
        let config = fs::read_to_string(dir.path().join("conf/config.yaml")).unwrap();
        write(
            dir.path(),
            "conf/config.yaml",
            &config.replace("depth: 2", "depth: ???"),
        );
        check_in(dir.path(), &["conf"]).stdout
    };
    let rejected = "config_name=\"config\", overrides=[\"model.depth=2\", \"size=tal\"]";
    let output = check(rejected);
    assert!(output.contains("[invalid-runtime-context]"), "{output}");
    assert!(!output.contains("[missing-value]"), "{output}");

    let ignored = format!("{rejected})  # hydrust: ignore[invalid-runtime-context]\n        ");
    let output = check(&format!("{ignored}print("));
    assert!(!output.contains("[missing-value]"), "{output}");

    // An accepted call leaves the value unset.
    let output = check(&format!("{ignored}compose(config_name=\"config\""));
    assert!(output.contains("[missing-value]"), "{output}");
}

#[test]
fn test_a_rejected_override_is_reported_in_a_config_with_no_hydra_marker() {
    for overrides in ["db.host", "db.host=a,b"] {
        let dir = inferred_workspace(&format!(
            "config_name=\"config\", overrides=[\"{overrides}\"]"
        ));
        write(dir.path(), "conf/config.yaml", "db:\n  host: x\n");
        // A file that no call names is skipped, so its syntax error is not reported.
        write(dir.path(), "conf/other.yaml", "db: [\n");
        let result = check_in(dir.path(), &["."]);
        assert_eq!(result.code, 1, "{overrides}: {}", result.stdout);
        let lines = result.lines();
        let [line] = lines.as_slice() else {
            panic!("{overrides}: {}", result.stdout);
        };
        let start = format!(
            "conf/config.yaml:1:1: error: [invalid-runtime-context] Hydra rejects the override `{overrides}`: "
        );
        assert!(line.starts_with(&start), "{line}");
        assert!(line.ends_with(AT_CALL), "{line}");
    }
}

#[test]
fn test_an_ignored_call_does_not_hide_the_problems_of_another_call() {
    let dir = inferred_workspace(
        "config_name=\"config\", overrides=[\"size=tal\"])  # hydrust: ignore[invalid-runtime-context]\n        compose(config_name=\"config\", overrides=[\"size=none\"]",
    );
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), [MISSING_WIDTH]);

    // The same call with no comment is still an error.
    let dir = inferred_workspace(
        "config_name=\"config\", overrides=[\"size=tal\"])  # hydrust: ignore[invalid-runtime-context]\n        compose(config_name=\"config\", overrides=[\"size=tal\"]",
    );
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(result.lines().len(), 1, "{}", result.stdout);
    assert!(result.stdout.contains("(from tests/test_model.py:7)"));
}

#[test]
fn test_equal_calls_that_ignore_different_rules_are_checked_apart() {
    let two_calls = |overrides: &str, first: &str, second: &str| {
        let call = format!("config_name=\"config\", overrides=[\"{overrides}\"]");
        inferred_workspace(&format!(
            "{call})  # hydrust: ignore[{first}]\n        compose({call})  # hydrust: ignore[{second}]\n        print("
        ))
    };
    let dir = two_calls("size=tal", "invalid-runtime-context", "missing-argument");
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(result.lines().len(), 1, "{}", result.stdout);
    assert!(result.stdout.contains("(from tests/test_model.py:7)"));

    // Both calls give the same problem of the config.
    let dir = two_calls("size=none", "invalid-runtime-context", "unresolved-default");
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), [MISSING_WIDTH]);
}

#[test]
fn test_a_comment_on_a_call_ignores_an_unresolved_default() {
    const UNRESOLVED: &str = "conf/config.yaml:2:";
    let ignored = "config_name=\"config\")  # hydrust: ignore[unresolved-default]\n        ";
    for (arguments, count) in [
        (format!("{ignored}print("), 0),
        (format!("{ignored}compose(config_name=\"config\""), 1),
        ("config_name=\"config\"".to_string(), 1),
    ] {
        let dir = inferred_workspace(&arguments);
        write(
            dir.path(),
            "conf/config.yaml",
            "defaults:\n  - size: huge\n  - _self_\n",
        );
        let result = check_in(dir.path(), &["conf"]);
        let lines = result.lines();
        let found = lines
            .iter()
            .filter(|line| line.starts_with(UNRESOLVED) && line.contains("[unresolved-default]"))
            .count();
        assert_eq!(found, count, "{arguments}: {}", result.stdout);
    }
}

#[test]
fn test_a_compose_call_must_select_every_option() {
    for (overrides, expected) in [
        (
            "",
            Some(
                "conf/config.yaml:2:5: error: [invalid-runtime-context] Hydra rejects this runtime context: No option is selected for `size`: add `size=<option>` to the runtime context (from tests/test_model.py:6)",
            ),
        ),
        ("\"size=small\"", None),
    ] {
        let dir = inferred_workspace(&format!("config_name=\"config\", overrides=[{overrides}]"));
        let config = fs::read_to_string(dir.path().join("conf/config.yaml")).unwrap();
        write(
            dir.path(),
            "conf/config.yaml",
            &config.replace("size: small", "size: ???"),
        );
        let result = check_in(dir.path(), &["conf"]);
        assert_eq!(result.lines(), Vec::from_iter(expected));
    }
}

#[test]
fn test_overrides_in_a_module_level_list_are_read() {
    let dir = inferred_workspace("config_name=\"config\", overrides=EXTRA");
    let test = fs::read_to_string(dir.path().join("tests/test_model.py")).unwrap();
    write(
        dir.path(),
        "tests/test_model.py",
        &format!("{test}\n\nEXTRA = [\"size=none\"]\n"),
    );
    assert_eq!(check_in(dir.path(), &["conf"]).lines(), [MISSING_WIDTH]);
}

#[test]
fn test_the_hint_says_why_a_call_is_skipped() {
    let dir = inferred_workspace("config_name=\"config\", overrides=extra");
    let test = fs::read_to_string(dir.path().join("tests/test_model.py")).unwrap();
    let test = test.replace("test_model()", "test_model(extra)");
    write(dir.path(), "tests/test_model.py", &test);
    let hint = "conf/config.yaml:1:1: hint: [no-runtime-context] No runtime context: the defaults list is not checked. The `compose` call at tests/test_model.py:6 is skipped, because hydrust cannot read its overrides: `extra` is a function argument";
    assert_eq!(
        check_in(dir.path(), &["conf"]).lines(),
        [hint, MISSING_WIDTH]
    );

    write(
        dir.path(),
        "tests/test_model.py",
        &format!("{test}        compose(\"config\", overrides=[*extra])\n"),
    );
    let result = check_in(dir.path(), &["conf"]);
    let expected = format!("{hint}. 1 other call is skipped");
    assert_eq!(result.lines()[0], expected);
}

#[test]
fn test_an_unselected_option_of_a_main_function_can_select_the_group_of_an_override() {
    let dir = workspace_with_no_hydra_call();
    let main = "import hydra\n\n\n@hydra.main(config_path=\"../conf\", config_name=\"config\")\ndef main(cfg): ...\n";
    let compose = "from hydra import compose, initialize\n\nwith initialize(config_path=\"../conf\"):\n    compose(\"config\")\n";
    let unselected = "defaults:\n  - model: ???\n  - override model/encoder: big\n";
    write(
        dir.path(),
        "conf/model/resnet.yaml",
        "defaults:\n  - encoder: small\n",
    );
    write(dir.path(), "conf/model/encoder/small.yaml", "size: 1\n");
    write(dir.path(), "conf/model/encoder/big.yaml", "size: 2\n");

    write(dir.path(), "app/cli.py", main);
    write(dir.path(), "conf/config.yaml", unselected);
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert!(result.stdout.contains("[missing-default]"));
    assert!(!result.stdout.contains("[invalid-runtime-context]"));

    let rejected = "Could not override `model/encoder`: no defaults list selects";
    write(
        dir.path(),
        "conf/config.yaml",
        "defaults:\n  - override model/encoder: big\n",
    );
    let nothing_missing = check_in(dir.path(), &["conf"]);
    assert_eq!(nothing_missing.code, 1);
    assert!(nothing_missing.stdout.contains(rejected));

    write(dir.path(), "app/cli.py", compose);
    write(dir.path(), "conf/config.yaml", unselected);
    let composed = check_in(dir.path(), &["conf"]);
    assert_eq!(composed.code, 1);
    assert!(composed.stdout.contains(rejected));
}

/// The user selects the option on the command line of the program.
#[test]
fn test_a_main_function_with_no_selected_option_is_a_warning() {
    let dir = workspace_with_no_hydra_call();
    write(
        dir.path(),
        "app/cli.py",
        "import hydra\n\n\n@hydra.main(config_path=\"../conf\", config_name=\"config\")\ndef main(cfg): ...\n",
    );
    write(dir.path(), "conf/config.yaml", "defaults:\n  - db: ???\n");
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(result.code, 0);
    assert_eq!(
        result.lines(),
        [
            "conf/config.yaml:2:5: warning: [missing-default] No option is selected for `db`, so the runtime context of `@hydra.main` at app/cli.py:4 is not checked: add a `run` directive with `db=<option>` to the primary config"
        ]
    );

    let declared = call_in(dir.path(), &["--main", "app.cli:main"]);
    assert_eq!(
        declared.lines(),
        [
            "conf/config.yaml:2:5: error: [invalid-runtime-context] Hydra rejects this runtime context: No option is selected for `db`: add `db=<option>` to the runtime context"
        ]
    );

    write(
        dir.path(),
        "conf/config.yaml",
        "# hydrust: run[--main launch:main -cp . -cn config db=mysql]\ndefaults:\n  - db: ???\n",
    );
    let result = check_in(dir.path(), &["conf"]);
    assert_eq!(result.code, 0);
    assert_eq!(result.lines(), Vec::<&str>::new());
}
