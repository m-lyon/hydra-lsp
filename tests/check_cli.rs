//! Tests for the `hydrust check` command line surface.
//!
//! These cover the parts a CI pipeline depends on: which files get checked when
//! a directory is given, the exit code, and the shape of the `github` output
//! format that GitHub turns into inline annotations.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const HYDRUST: &str = env!("CARGO_BIN_EXE_hydrust");

/// A config whose `_target_` cannot resolve, so it always produces an error.
const BROKEN_CONFIG: &str = "model:\n  _target_: no_such_module.Thing\n  size: 4\n";

/// Valid YAML with no Hydra markers at all.
const PLAIN_YAML: &str = "name: not-a-hydra-config\nvalues:\n  - 1\n  - 2\n";

/// Carries a `_target_`, so it is treated as a Hydra file, but is not YAML: the
/// second document makes it a parse failure rather than a diagnostic.
const UNPARSEABLE_CONFIG: &str =
    "model:\n  _target_: pkg.Thing\n---\nother:\n  _target_: pkg.Other\n";

struct CheckOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run `hydrust check` from inside `dir`, so that reported paths are relative
/// to it in the same way they are relative to the repository root under CI.
fn check_in(dir: &Path, args: &[&str]) -> CheckOutput {
    let output = Command::new(HYDRUST)
        .arg("check")
        .args(args)
        // Quiet: the tracing output goes to stderr and would only add noise.
        .args(["--verbosity", "error"])
        .current_dir(dir)
        .output()
        .unwrap();

    CheckOutput {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

#[test]
fn test_check_is_a_subcommand() {
    let output = Command::new(HYDRUST).arg("--help").output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();

    // clap names the binary after the executable, `hydrust.exe` on Windows.
    let usage = format!("Usage: hydrust{} <COMMAND>", std::env::consts::EXE_SUFFIX);
    assert!(stdout.contains(&usage), "got: {stdout}");
    assert!(stdout.contains("check"), "got: {stdout}");
}

#[test]
fn test_missing_path_is_a_fatal_error() {
    let dir = TempDir::new().unwrap();
    let result = check_in(dir.path(), &["does-not-exist.yaml"]);

    assert_eq!(result.code, 2, "a missing path is fatal, not a diagnostic");
}

#[test]
fn test_directory_with_no_yaml_warns_and_succeeds() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("notes.txt"), "nothing to check").unwrap();

    let result = check_in(dir.path(), &["."]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert!(
        result.stderr.contains("no YAML files found"),
        "got: {}",
        result.stderr
    );
}

#[test]
fn test_diagnostics_exit_one() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &["config.yaml", "--output-format", "compact"]);

    assert_eq!(result.code, 1);
    assert!(
        result.stdout.contains("config.yaml:"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_format_is_not_accepted() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    // `--output-format` is the only spelling. Nothing is published yet, so there
    // is no `--format` alias to keep compatible.
    let result = check_in(dir.path(), &["config.yaml", "--format", "compact"]);

    assert_eq!(result.code, 2, "got: {}", result.stdout);
}

#[test]
fn test_directory_walk_finds_nested_configs() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("conf/model")).unwrap();
    fs::write(dir.path().join("conf/top.yaml"), BROKEN_CONFIG).unwrap();
    fs::write(dir.path().join("conf/model/deep.yml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &["conf", "--output-format", "compact"]);

    assert_eq!(result.code, 1);
    assert!(result.stdout.contains("top.yaml"), "got: {}", result.stdout);
    assert!(result.stdout.contains("deep.yml"), "got: {}", result.stdout);
}

#[test]
fn test_directory_of_only_non_hydra_yaml_warns_and_succeeds() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("plain.yaml"), PLAIN_YAML).unwrap();

    let result = check_in(dir.path(), &["."]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    assert!(
        result.stderr.contains("none appear to be Hydra configs"),
        "discovering only non-Hydra YAML should warn as loudly as finding none, got: {}",
        result.stderr
    );
}

#[test]
fn test_directory_walk_skips_non_hydra_yaml() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("plain.yaml"), PLAIN_YAML).unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "compact"]);

    assert!(
        !result.stdout.contains("plain.yaml"),
        "a discovered file without Hydra markers should be skipped silently, got: {}",
        result.stdout
    );
    assert!(
        result.stdout.contains("config.yaml"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_directory_walk_honours_gitignore() {
    let dir = TempDir::new().unwrap();
    // Deliberately not a git checkout: `.gitignore` should apply either way.
    fs::write(dir.path().join(".gitignore"), "vendor/\n").unwrap();
    fs::create_dir_all(dir.path().join("vendor")).unwrap();
    fs::write(dir.path().join("vendor/skipped.yaml"), BROKEN_CONFIG).unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "compact"]);

    assert!(
        !result.stdout.contains("skipped.yaml"),
        "got: {}",
        result.stdout
    );
    assert!(
        result.stdout.contains("config.yaml"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_overlapping_paths_check_each_file_once() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("conf")).unwrap();
    fs::write(dir.path().join("conf/config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(
        dir.path(),
        &["conf/config.yaml", "conf", "--output-format", "github"],
    );

    let annotations = result
        .stdout
        .lines()
        .filter(|line| line.starts_with("::"))
        .count();
    let unique: std::collections::HashSet<&str> = result
        .stdout
        .lines()
        .filter(|line| line.starts_with("::"))
        .collect();

    assert_eq!(
        annotations, 1,
        "the file should be annotated exactly once, got: {}",
        result.stdout
    );
    assert_eq!(
        annotations,
        unique.len(),
        "the same file was checked twice, got: {}",
        result.stdout
    );
}

#[test]
fn test_explicit_file_wins_when_the_directory_is_listed_first() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("conf")).unwrap();
    fs::write(dir.path().join("conf/plain.yaml"), PLAIN_YAML).unwrap();

    let result = check_in(
        dir.path(),
        &["conf", "conf/plain.yaml", "--output-format", "compact"],
    );

    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert!(
        result.stdout.contains("across 1 file(s)"),
        "a file named explicitly should still be checked, got: {}",
        result.stdout
    );
    assert!(
        result.stderr.contains("plain.yaml") && result.stderr.contains("does not contain Hydra"),
        "expected a warning on stderr, got: {}",
        result.stderr
    );
}

#[test]
fn test_github_format_emits_relative_annotations() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("conf")).unwrap();
    fs::write(dir.path().join("conf/config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &["conf", "--output-format", "github"]);

    assert_eq!(result.code, 1);
    let first = result
        .stdout
        .lines()
        .find(|line| line.starts_with("::error"))
        .unwrap_or_else(|| panic!("no annotation in: {}", result.stdout));

    // GitHub only attaches an annotation when the path is relative to the
    // repository root, so an absolute path here is a silent failure in CI.
    assert!(
        first.contains("file=conf/config.yaml,"),
        "expected a repository-relative path, got: {first}"
    );
    assert!(first.contains("line="), "got: {first}");
    assert!(first.contains("title=hydrust("), "got: {first}");
}

#[test]
fn test_explicit_non_hydra_file_is_checked_with_a_warning() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("plain.yaml"), PLAIN_YAML).unwrap();

    let result = check_in(dir.path(), &["plain.yaml", "--output-format", "compact"]);

    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert!(
        result.stdout.contains("across 1 file(s)"),
        "a file named explicitly should still be checked, got: {}",
        result.stdout
    );
    assert!(
        result.stderr.contains("plain.yaml") && result.stderr.contains("does not contain Hydra"),
        "expected a warning on stderr, got: {}",
        result.stderr
    );
}

#[test]
fn test_unparseable_file_is_reported_as_a_github_annotation() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("bad.yaml"), UNPARSEABLE_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "github"]);

    assert_eq!(result.code, 1, "got: {}", result.stdout);
    let annotation = result
        .stdout
        .lines()
        .find(|line| line.starts_with("::error"))
        .unwrap_or_else(|| panic!("no annotation in: {}", result.stdout));

    assert!(
        annotation.starts_with("::error file=bad.yaml,line=1,col=1,title=hydrust::"),
        "got: {annotation}"
    );
}

#[test]
fn test_github_output_escapes_workflow_metacharacters() {
    let dir = TempDir::new().unwrap();
    // `%` starts an escape, so it has to be encoded for GitHub to resolve the
    // annotation's file. Only `%` is portable in a file name across platforms.
    fs::write(dir.path().join("a%b.yaml"), UNPARSEABLE_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "github"]);

    let annotation = result
        .stdout
        .lines()
        .find(|line| line.starts_with("::error"))
        .unwrap_or_else(|| panic!("no annotation in: {}", result.stdout));

    assert!(
        annotation.starts_with("::error file=a%25b.yaml,"),
        "got: {annotation}"
    );
}

#[test]
fn test_unparseable_file_is_reported_as_a_json_failure() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("bad.yaml"), UNPARSEABLE_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "json"]);

    assert_eq!(result.code, 1, "got: {}", result.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&result.stdout)
        .unwrap_or_else(|e| panic!("output was not one JSON document ({e}): {}", result.stdout));

    let file = &parsed["files"][0];
    assert_eq!(file["file"], "bad.yaml", "got: {parsed}");
    assert!(file["error"].is_string(), "got: {parsed}");
    assert_eq!(file["diagnostics"].as_array().unwrap().len(), 0);

    // A file that fails to parse produces no diagnostics, so it is counted by
    // `failed_files` and not by `total`.
    assert_eq!(parsed["summary"]["failed_files"], 1, "got: {parsed}");
    assert_eq!(parsed["summary"]["total"], 0, "got: {parsed}");
}

#[test]
fn test_json_summary_total_matches_the_diagnostics_reported() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("a.yaml"), BROKEN_CONFIG).unwrap();
    fs::write(dir.path().join("bad.yaml"), UNPARSEABLE_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "json"]);
    let parsed: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();

    let reported: usize = parsed["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["diagnostics"].as_array().unwrap().len())
        .sum();
    let summary = &parsed["summary"];

    assert_eq!(summary["total"], reported, "got: {parsed}");
    assert_eq!(
        summary["total"].as_u64().unwrap(),
        summary["errors"].as_u64().unwrap()
            + summary["warnings"].as_u64().unwrap()
            + summary["other"].as_u64().unwrap(),
        "got: {parsed}"
    );
}

#[test]
fn test_unknown_disable_rule_is_a_usage_error() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--disable-rule", "no-such-rule"]);

    assert_eq!(result.code, 2, "got: {}", result.stdout);
    assert!(
        result.stderr.contains("unresolved-import"),
        "the usage error should list the valid rules, got: {}",
        result.stderr
    );
}

#[test]
fn test_json_output_is_a_single_document_for_many_files() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("a.yaml"), BROKEN_CONFIG).unwrap();
    fs::write(dir.path().join("b.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "json"]);

    let parsed: serde_json::Value = serde_json::from_str(&result.stdout)
        .unwrap_or_else(|e| panic!("output was not one JSON document ({e}): {}", result.stdout));

    let files = parsed["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "got: {parsed}");
    assert_eq!(parsed["summary"]["files"], 2);
}

#[test]
fn test_clean_run_exits_zero() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    // The only diagnostic these configs produce is the unresolved import, so
    // disabling it leaves a clean run.
    let result = check_in(
        dir.path(),
        &[
            ".",
            "--disable-rule",
            "unresolved-import",
            "--output-format",
            "compact",
        ],
    );

    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert!(
        result.stdout.contains("OK - no issues found"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_missing_values_are_information_that_can_be_disabled() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("my_module.py"),
        "def f(a: int) -> None: ...\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("config.yaml"),
        "m:\n  _target_: ???\n  a: 1\nn:\n  _target_: my_module.f\n  a: ???\n",
    )
    .unwrap();

    let result = check_in(dir.path(), &["config.yaml", "--output-format", "compact"]);
    assert_eq!(
        result.code, 0,
        "a warning does not fail the check, got: {}",
        result.stdout
    );
    assert_eq!(
        result.stdout.lines().collect::<Vec<_>>(),
        [
            "config.yaml:2:13: warning: [missing-value] '_target_' is MISSING ('???'); an \
             override must supply it. hydrust does not check the arguments of this node",
            "config.yaml:6:6: warning: [missing-value] 'a' is MISSING ('???'); an override must \
             supply it before 'instantiate'",
        ]
    );

    let result = check_in(
        dir.path(),
        &[
            "config.yaml",
            "--disable-rule",
            "missing-value",
            "--output-format",
            "compact",
        ],
    );
    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert!(
        result.stdout.contains("OK - no issues found"),
        "got: {}",
        result.stdout
    );
}

/// One diagnostic from each of `missing-value` (warning), `unknown-argument`
/// (error), `kwargs-argument` (hint) and `unresolved-import` (error).
fn levels_workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("my_module.py"),
        "def f(a: int) -> None: ...\ndef g(**kwargs) -> None: ...\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("config.yaml"),
        "m:\n  _target_: my_module.f\n  a: ???\n  b: 1\nk:\n  _target_: my_module.g\n  \
         extra: 1\nn:\n  _target_: no_such_module.Thing\n",
    )
    .unwrap();
    dir
}

/// The `file:line:col: severity: [code]` prefix of each compact line.
fn compact_prefixes(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(|line| line.split(']').next().unwrap().to_string() + "]")
        .collect()
}

#[test]
fn test_rule_levels_default() {
    let dir = levels_workspace();
    let result = check_in(dir.path(), &["config.yaml", "-f", "compact"]);
    assert_eq!(result.code, 1, "got: {}", result.stdout);
    assert_eq!(
        compact_prefixes(&result.stdout),
        [
            "config.yaml:3:6: warning: [missing-value]",
            "config.yaml:4:3: error: [unknown-argument]",
            "config.yaml:7:3: hint: [kwargs-argument]",
            "config.yaml:9:13: error: [unresolved-import]",
        ]
    );
}

/// Only errors fail the check, so a rule raised to an error fails it and the
/// errors lowered to warnings or turned off no longer do.
#[test]
fn test_rule_level_flags_decide_the_exit_code() {
    let dir = levels_workspace();
    let result = check_in(
        dir.path(),
        &[
            "config.yaml",
            "-f",
            "compact",
            "--warn",
            "unknown-argument",
            "--ignore",
            "unresolved-import",
        ],
    );
    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert_eq!(
        compact_prefixes(&result.stdout),
        [
            "config.yaml:3:6: warning: [missing-value]",
            "config.yaml:4:3: warning: [unknown-argument]",
            "config.yaml:7:3: hint: [kwargs-argument]",
        ]
    );

    let result = check_in(
        dir.path(),
        &[
            "config.yaml",
            "-f",
            "compact",
            "--ignore",
            "unknown-argument,unresolved-import,kwargs-argument",
            "--error",
            "missing-value",
        ],
    );
    assert_eq!(result.code, 1, "got: {}", result.stdout);
    assert_eq!(
        compact_prefixes(&result.stdout),
        ["config.yaml:3:6: error: [missing-value]"]
    );
}

/// A rule named by several flags takes the level of the last one.
#[test]
fn test_last_rule_level_flag_wins() {
    let dir = levels_workspace();
    let base = [
        "config.yaml",
        "-f",
        "compact",
        "--ignore",
        "unresolved-import",
    ];

    let result = check_in(
        dir.path(),
        &[
            &base[..],
            &["--ignore", "unknown-argument", "--hint", "unknown-argument"],
        ]
        .concat(),
    );
    assert!(
        result
            .stdout
            .contains("config.yaml:4:3: hint: [unknown-argument]"),
        "got: {}",
        result.stdout
    );

    let result = check_in(
        dir.path(),
        &[
            &base[..],
            &[
                "--hint",
                "missing-value,unknown-argument",
                "--disable-rule",
                "unknown-argument",
            ],
        ]
        .concat(),
    );
    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert_eq!(
        compact_prefixes(&result.stdout),
        [
            "config.yaml:3:6: hint: [missing-value]",
            "config.yaml:7:3: hint: [kwargs-argument]",
        ]
    );
}

#[test]
fn test_unknown_rule_in_a_level_flag_is_a_usage_error() {
    let dir = levels_workspace();
    let result = check_in(dir.path(), &["config.yaml", "--warn", "missing-value,nope"]);
    assert_eq!(result.code, 2, "got: {}", result.stdout);
    assert!(
        result.stderr.contains("unresolved-import"),
        "got: {}",
        result.stderr
    );
}

/// Every output format renders each of the four levels.
#[test]
fn test_every_format_renders_every_level() {
    let dir = levels_workspace();
    let levels = [
        "--error",
        "missing-value",
        "--warn",
        "unknown-argument",
        "--info",
        "kwargs-argument",
        "--hint",
        "unresolved-import",
    ];
    let run = |format: &str| {
        let result = check_in(
            dir.path(),
            &[&["config.yaml", "-f", format][..], &levels].concat(),
        );
        assert_eq!(result.code, 1, "got: {}", result.stdout);
        result.stdout
    };

    assert_eq!(
        compact_prefixes(&run("compact")),
        [
            "config.yaml:3:6: error: [missing-value]",
            "config.yaml:4:3: warning: [unknown-argument]",
            "config.yaml:7:3: info: [kwargs-argument]",
            "config.yaml:9:13: hint: [unresolved-import]",
        ]
    );

    let json: serde_json::Value = serde_json::from_str(&run("json")).unwrap();
    let severities: Vec<_> = json["files"][0]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["severity"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(severities, ["error", "warning", "information", "hint"]);
    assert_eq!(json["summary"]["errors"], 1);
    assert_eq!(json["summary"]["warnings"], 1);
    assert_eq!(json["summary"]["other"], 2);

    let github: Vec<_> = run("github")
        .lines()
        .map(|line| line.split(' ').next().unwrap().to_string())
        .collect();
    assert_eq!(github, ["::error", "::warning", "::notice", "::notice"]);

    let pretty = run("pretty");
    for label in [
        "ERROR [missing-value]",
        "WARNING [unknown-argument]",
        "INFO [kwargs-argument]",
        "HINT [unresolved-import]",
    ] {
        assert!(pretty.contains(label), "no {label} in: {pretty}");
    }
}

/// A `_target_` that only resolves when the workspace root is the directory
/// holding `my_module.py`.
const MODULE_CONFIG: &str = "model:\n  _target_: my_module.Thing\n  size: 4\n";
const MODULE_SOURCE: &str =
    "class Thing:\n    def __init__(self, size: int):\n        self.size = size\n";

/// Lay out `sub/config.yaml` next to `sub/my_module.py`.
fn module_workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/config.yaml"), MODULE_CONFIG).unwrap();
    fs::write(dir.path().join("sub/my_module.py"), MODULE_SOURCE).unwrap();
    dir
}

#[test]
fn test_single_file_argument_resolves_against_the_current_directory() {
    let dir = module_workspace();

    let result = check_in(
        dir.path(),
        &["sub/config.yaml", "--output-format", "compact"],
    );

    assert_eq!(
        result.code, 1,
        "a single file resolves from the cwd like any other invocation, so the module is unresolved, got: {}",
        result.stdout
    );
}

#[test]
fn test_single_file_argument_resolves_from_its_own_directory_as_cwd() {
    let dir = module_workspace();

    let result = check_in(
        &dir.path().join("sub"),
        &["config.yaml", "--output-format", "compact"],
    );

    assert_eq!(
        result.code, 0,
        "run from the module's directory, the module should resolve, got: {}",
        result.stdout
    );
}

#[test]
fn test_directory_argument_resolves_against_the_current_directory() {
    let dir = module_workspace();

    let result = check_in(dir.path(), &["sub", "--output-format", "compact"]);

    assert_eq!(
        result.code, 1,
        "a directory argument resolves from the cwd, so the module is unresolved, got: {}",
        result.stdout
    );
}

#[test]
fn test_several_arguments_resolve_against_the_current_directory() {
    let dir = module_workspace();

    let result = check_in(
        dir.path(),
        &["sub", "sub/config.yaml", "--output-format", "compact"],
    );

    assert_eq!(
        result.code, 1,
        "a broader invocation resolves from the cwd, so the module is unresolved, got: {}",
        result.stdout
    );
}

#[test]
#[cfg(unix)]
fn test_symlinked_file_is_reported_under_the_path_given() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("real")).unwrap();
    fs::write(dir.path().join("real/actual.yaml"), BROKEN_CONFIG).unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("real/actual.yaml"),
        dir.path().join("link.yaml"),
    )
    .unwrap();

    let result = check_in(dir.path(), &["link.yaml", "--output-format", "github"]);

    assert!(
        result.stdout.contains("file=link.yaml"),
        "the reported path should be the one given, got: {}",
        result.stdout
    );
}

#[test]
#[cfg(unix)]
fn test_parent_dir_after_symlinked_directory_names_the_file_read() {
    // `link/../x.yaml` reads `real/x.yaml`, since `link` points at `real/sub`;
    // dropping the `..` lexically would name the unrelated `./x.yaml` instead.
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("real/sub")).unwrap();
    fs::write(dir.path().join("real/x.yaml"), BROKEN_CONFIG).unwrap();
    fs::write(dir.path().join("x.yaml"), PLAIN_YAML).unwrap();
    std::os::unix::fs::symlink(dir.path().join("real/sub"), dir.path().join("link")).unwrap();

    let result = check_in(dir.path(), &["link/../x.yaml", "--output-format", "github"]);

    assert!(
        result.stdout.contains("file=real/x.yaml"),
        "the reported path should be the file actually read, got: {}",
        result.stdout
    );
}

#[test]
fn test_empty_run_still_emits_a_json_document() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("notes.txt"), "nothing to check").unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "json"]);

    assert_eq!(result.code, 0, "got: {}", result.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&result.stdout)
        .unwrap_or_else(|e| panic!("output was not one JSON document ({e}): {}", result.stdout));

    let files = parsed["files"].as_array().unwrap();
    assert_eq!(files.len(), 0, "got: {parsed}");
    assert_eq!(parsed["summary"]["files"], 0);
}

#[test]
fn test_workspace_override_resolves_module_for_a_directory_argument() {
    let dir = module_workspace();

    let result = check_in(
        dir.path(),
        &["sub", "-w", "sub", "--output-format", "compact"],
    );

    assert_eq!(
        result.code, 0,
        "an explicit --workspace should resolve the module even for a directory argument, got: {}",
        result.stdout
    );
}

#[test]
fn test_trace_resolution_keeps_json_stdout_parseable() {
    let dir = module_workspace();

    let result = check_in(
        dir.path(),
        &[
            "sub/config.yaml",
            "--trace-resolution",
            "--output-format",
            "json",
        ],
    );

    serde_json::from_str::<serde_json::Value>(&result.stdout)
        .unwrap_or_else(|e| panic!("trace output leaked into stdout ({e}): {}", result.stdout));
    assert!(
        result.stderr.contains("Target Resolution Trace"),
        "the trace should go to stderr, got: {}",
        result.stderr
    );
}

#[test]
fn test_trace_resolution_shows_variadic_prefixes() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("config.yaml"),
        "model:\n  _target_: my_module.build\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("my_module.py"),
        "def build(size: int = 4, *args, **kwargs):\n    pass\n",
    )
    .unwrap();

    let result = check_in(
        dir.path(),
        &[
            "config.yaml",
            "--trace-resolution",
            "--output-format",
            "compact",
        ],
    );

    assert!(
        result.stderr.contains("(size: int = ..., *args, **kwargs)"),
        "the trace signature should keep the `*`/`**` prefixes, got: {}",
        result.stderr
    );
}

#[test]
fn test_default_pretty_summary_counts_errors_and_failures() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("broken.yaml"), BROKEN_CONFIG).unwrap();
    fs::write(dir.path().join("bad.yaml"), UNPARSEABLE_CONFIG).unwrap();

    // No `--output-format`: this exercises the default `pretty` renderer.
    let result = check_in(dir.path(), &["."]);

    assert_eq!(result.code, 1, "got: {}", result.stdout);
    let summary = result
        .stdout
        .lines()
        .find(|line| line.contains("Summary:"))
        .unwrap_or_else(|| panic!("no summary in: {}", result.stdout));

    assert!(summary.contains("1 error(s)"), "got: {summary}");
    assert!(
        summary.contains("1 file(s) that could not be checked"),
        "got: {summary}"
    );
    assert!(summary.contains("across 2 file(s)"), "got: {summary}");
}

#[test]
fn test_non_utf8_hydra_file_found_by_the_walk_is_an_error() {
    // It carries a `_target_` and cannot be read, so it fails the run just as
    // it would if it had been named on the command line.
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("latin1.yaml"),
        b"model:\n  _target_: pkg.Thing\n  name: caf\xe9\n",
    )
    .unwrap();

    let result = check_in(dir.path(), &["."]);

    assert_eq!(result.code, 1, "got: {}", result.stdout);
    assert!(
        result.stdout.contains("Failed to read file"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_non_utf8_non_hydra_file_found_by_the_walk_is_skipped() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("latin1.yaml"), b"name: caf\xe9\n").unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(
        dir.path(),
        &[
            ".",
            "--disable-rule",
            "unresolved-import",
            "--output-format",
            "compact",
        ],
    );

    assert_eq!(result.code, 0, "got: {}", result.stdout);
    assert!(
        !result.stdout.contains("latin1.yaml"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_non_utf8_file_named_explicitly_is_an_error() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("latin1.yaml"), b"name: caf\xe9\n").unwrap();

    let result = check_in(dir.path(), &["latin1.yaml"]);

    assert_eq!(result.code, 1, "got: {}", result.stdout);
    assert!(
        result.stdout.contains("Failed to read file"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_directory_walk_ignores_gitignore_above_the_walk_root() {
    // `parents(false)` and `git_global(false)`: nothing outside the directory
    // being walked decides what gets checked, so a local run and a CI run
    // agree even when the repository ignores the config directory.
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(".gitignore"), "conf/\n").unwrap();
    fs::create_dir_all(dir.path().join("conf")).unwrap();
    fs::write(dir.path().join("conf/config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &["conf", "--output-format", "compact"]);

    assert_eq!(result.code, 1, "got: {}{}", result.stdout, result.stderr);
    assert!(
        result.stdout.contains("conf/config.yaml"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_directory_walk_ignores_git_info_exclude() {
    // `.git/info/exclude` belongs to one clone and is never committed, so a
    // fresh CI checkout would not have it: it must not decide what is checked.
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git/info")).unwrap();
    fs::write(dir.path().join(".git/info/exclude"), "config.yaml\n").unwrap();
    fs::write(dir.path().join("config.yaml"), BROKEN_CONFIG).unwrap();

    let result = check_in(dir.path(), &[".", "--output-format", "compact"]);

    assert_eq!(result.code, 1, "got: {}{}", result.stdout, result.stderr);
    assert!(
        result.stdout.contains("config.yaml"),
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_bad_workspace_is_fatal_even_with_no_yaml() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("notes.txt"), "nothing to check").unwrap();

    let result = check_in(dir.path(), &[".", "--workspace", "does-not-exist"]);

    assert_eq!(result.code, 2, "got: {}", result.stderr);
}

#[test]
fn test_relative_python_resolves_against_the_current_directory() {
    // A single file makes its own directory the workspace root, but a relative
    // `--python` is still the user's path from where the command was run.
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("base/bin");
    fs::create_dir_all(&home).unwrap();
    let site_packages = if cfg!(windows) {
        dir.path().join(r"venv\Lib\site-packages")
    } else {
        dir.path().join("venv/lib/python3.12/site-packages")
    };
    fs::create_dir_all(&site_packages).unwrap();
    fs::write(
        dir.path().join("venv/pyvenv.cfg"),
        format!("home = {}\nversion = 3.12.0\n", home.display()),
    )
    .unwrap();
    fs::write(site_packages.join("ext_module.py"), MODULE_SOURCE).unwrap();
    fs::create_dir_all(dir.path().join("conf")).unwrap();
    fs::write(
        dir.path().join("conf/config.yaml"),
        "model:\n  _target_: ext_module.Thing\n  size: 4\n",
    )
    .unwrap();

    let result = check_in(
        dir.path(),
        &[
            "conf/config.yaml",
            "--python",
            "venv",
            "--output-format",
            "compact",
        ],
    );

    assert_eq!(
        result.code, 0,
        "the module in the venv's site-packages should resolve, got: {}{}",
        result.stdout, result.stderr
    );
}

/// `hydrust check` on the `types` fixture, with `args` added.
fn check_types(args: &[&str]) -> CheckOutput {
    let dir = TempDir::new().unwrap();
    let options = fs_extra::dir::CopyOptions::new().content_only(true);
    fs_extra::dir::copy(Path::new("tests/workspace/types"), dir.path(), &options).unwrap();
    let mut all_args = vec!["config.yaml", "--output-format", "compact"];
    all_args.extend(args);
    check_in(dir.path(), &all_args)
}

#[test]
fn test_check_reports_invalid_argument_types() {
    let result = check_types(&[]);
    assert_eq!(result.code, 1, "got: {}", result.stderr);
    let codes: Vec<_> = result
        .stdout
        .lines()
        .filter(|line| line.contains("[invalid-argument-type]"))
        .map(|line| line.split(": error").next().unwrap())
        .collect();
    assert_eq!(
        codes,
        [
            "config.yaml:6:12",
            "config.yaml:7:13",
            "config.yaml:9:14",
            "config.yaml:14:5"
        ],
        "got: {}",
        result.stdout
    );
}

#[test]
fn test_check_convert_and_recursive() {
    let result = check_types(&["--default-convert", "all"]);
    assert!(
        !result.stdout.contains("ListConfig"),
        "got: {}",
        result.stdout
    );

    let result = check_types(&["--default-recursive", "false"]);
    assert!(
        result.stdout.contains(
            "Invalid value for 'encoder' of 'train': expected 'Encoder', found 'DictConfig'"
        ),
        "got: {}",
        result.stdout
    );

    let result = check_types(&["--default-convert", "everything"]);
    assert_eq!(result.code, 2, "clap rejects an invalid value");
    assert!(
        result.stderr.contains("none, partial, all, object"),
        "got: {}",
        result.stderr
    );
}
