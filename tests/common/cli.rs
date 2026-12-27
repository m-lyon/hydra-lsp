//! Runs of the `hydrust` command.

use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use super::files::write;

pub const HYDRUST: &str = env!("CARGO_BIN_EXE_hydrust");

pub struct CheckOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CheckOutput {
    /// The diagnostics of the compact format, one per line.
    pub fn lines(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter(|line| !line.starts_with("OK - "))
            .collect()
    }
}

/// Run `hydrust` from inside `dir`, so that reported paths are relative to it.
pub fn run(dir: &Path, args: &[&str]) -> CheckOutput {
    let output = Command::new(HYDRUST)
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

/// [`run`] with the compact output format.
pub fn run_compact(dir: &Path, args: &[&str]) -> CheckOutput {
    run(dir, &[args, &["--output-format", "compact"]].concat())
}

/// A directory with `files`, each a path and its content.
pub fn workspace_with(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for (path, contents) in files {
        write(dir.path(), path, contents);
    }
    dir
}
