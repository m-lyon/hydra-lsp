//! The files that `hydrust check` checks, and the names it reports them under.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use ignore::WalkBuilder;
use tracing::warn;

use hydrust::is_yaml_path;

use crate::args::CheckOptions;

/// A file selected for checking, plus whether it was explicitly selected, or
/// discovered by walking a directory.
pub(crate) struct CheckTarget {
    /// Absolute, canonicalized path, used to read the file.
    pub(crate) path: PathBuf,
    /// Path as reported to the user: relative to the current directory where possible.
    pub(crate) display: String,
    pub(crate) explicit: bool,
}

/// Expand the command-line paths into the set of files to check.
///
/// Files are taken as given; directories are walked recursively for `.yaml` and
/// `.yml` files, respecting `.gitignore`. Duplicates are dropped, so overlapping
/// arguments (`config.yaml conf/`) check each file once.
pub(crate) fn collect_targets(paths: &[PathBuf]) -> anyhow::Result<Vec<CheckTarget>> {
    let mut targets: Vec<CheckTarget> = Vec::new();
    let mut seen: HashMap<PathBuf, usize> = HashMap::new();
    // Both the logical and the canonical cwd are kept as display bases: an
    // absolute argument is left as the user typed it, so it only strips against
    // whichever form it was spelled with. They differ whenever the cwd is
    // reached through a symlink, and always on Windows, where `canonicalize`
    // returns the verbatim `\\?\C:\...` form.
    let cwd_bases: Vec<PathBuf> = match std::env::current_dir() {
        Ok(dir) => {
            let canonical = dir.canonicalize().ok().filter(|c| *c != dir);
            std::iter::once(dir).chain(canonical).collect()
        }
        Err(_) => Vec::new(),
    };
    let cwd = cwd_bases.first().map(PathBuf::as_path);

    for path in paths {
        if !path.exists() {
            anyhow::bail!("Path not found: {}", path.display());
        }

        if path.is_file() {
            let canonical = path
                .canonicalize()
                .with_context(|| format!("Failed to resolve path: {}", path.display()))?;
            // An explicit mention always wins, whichever order the arguments
            // arrive in: a file already picked up by a directory walk is
            // promoted rather than dropped as a duplicate.
            match seen.get(&canonical) {
                Some(&index) => targets[index].explicit = true,
                None => {
                    seen.insert(canonical.clone(), targets.len());
                    targets.push(CheckTarget {
                        display: display_name(path, &canonical, cwd, &cwd_bases),
                        path: canonical,
                        explicit: true,
                    });
                }
            }
            continue;
        }

        if !path.is_dir() {
            anyhow::bail!("Not a regular file or directory: {}", path.display());
        }

        // `require_git(false)` so that `.gitignore` is honoured whether or not
        // the tree happens to be a git checkout; otherwise which files get
        // checked would depend on the presence of `.git`. `git_global(false)`,
        // `git_exclude(false)` and `parents(false)` so that nothing that is
        // not committed inside the walk root - the developer's personal global
        // excludes, the clone-local `.git/info/exclude`, or a stray
        // `~/.gitignore` - can make a local run disagree with CI. Sorted so that output is
        // reproducible across runs and platforms.
        let walk = WalkBuilder::new(path)
            .require_git(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .follow_links(true)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build();
        for entry in walk {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    warn!("Skipping unreadable entry under {}: {e}", path.display());
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            if !is_yaml_path(entry.path()) {
                continue;
            }
            let canonical = match entry.path().canonicalize() {
                Ok(canonical) => canonical,
                Err(e) => {
                    warn!("Skipping {}: {e}", entry.path().display());
                    continue;
                }
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = seen.entry(canonical.clone()) {
                slot.insert(targets.len());
                targets.push(CheckTarget {
                    display: display_name(entry.path(), &canonical, cwd, &cwd_bases),
                    path: canonical,
                    explicit: false,
                });
            }
        }
    }

    Ok(targets)
}

/// The name to report `path` under: its lexical form, unless dropping a `..`
/// that followed a symlink made that name a different file from the one that
/// is actually read, in which case the canonical path is used instead.
fn display_name(
    path: &Path,
    canonical: &Path,
    cwd: Option<&Path>,
    cwd_bases: &[PathBuf],
) -> String {
    let lexical = lexical_absolute(path, cwd);
    let name = if lexical.canonicalize().is_ok_and(|c| c == canonical) {
        lexical
    } else {
        canonical.to_path_buf()
    };
    display_path(&name, cwd_bases)
}

/// Make `path` absolute against `base` and drop `.`/`..` components without
/// resolving symlinks.
fn lexical_absolute(path: &Path, base: Option<&Path>) -> PathBuf {
    let joined = match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path.to_path_buf(),
    };

    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Render `path` relative to `base` when it sits underneath it, otherwise as
/// the absolute path.
///
/// Separators are always `/`, including on Windows: GitHub only attaches an
/// annotation when `file=` is a `/`-separated path relative to the repository
/// root, so a `\`-separated path is dropped without explanation. The replacement is
/// skipped where `\` is a legal character in a file name.
pub(crate) fn display_path(path: &Path, bases: &[PathBuf]) -> String {
    let rendered = bases
        .iter()
        .find_map(|base| path.strip_prefix(base).ok())
        .unwrap_or(path)
        .display()
        .to_string();

    if std::path::MAIN_SEPARATOR == '\\' {
        rendered.replace('\\', "/")
    } else {
        rendered
    }
}

/// Pick the root used for Python module resolution: `--workspace` if given,
/// otherwise the current directory.
pub(crate) fn resolve_workspace_root(args: &CheckOptions) -> anyhow::Result<PathBuf> {
    if let Some(ref ws) = args.workspace {
        return ws
            .canonicalize()
            .with_context(|| format!("Workspace not found: {}", ws.display()));
    }

    Ok(std::env::current_dir()?.canonicalize()?)
}
