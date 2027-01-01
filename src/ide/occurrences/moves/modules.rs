//! The dotted paths of Python code that name a file that moves.

use std::collections::HashMap;
use std::ops::Range as Span;

use ruff_db::Db as _;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_stdlib::identifiers::is_identifier;
use ty_module_resolver::system_module_search_paths;

use super::{MoveChanges, Moves};
use crate::compose::is_dynamic;
use crate::config::{
    ConfigDocument, SearchPathRoot, matches_absolute, matching_ancestors, normalize, relative_from,
    slashed,
};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::ide::occurrences::mentions::{SweptOverride, options, visit_scalars};
use crate::ide::occurrences::scopes::LaunchText;
use crate::ide::occurrences::written::{Site, Written, span_in};
use crate::python::environment::{PythonConfig, resolver_environment};
use crate::python::modules::module_file_for_config;
use crate::yaml::{ConfigNode, HYDRA_KEY, RangedText, Scalar, TARGET_KEY, is_yaml_path};

const PACKAGE_SCHEME: &str = "pkg://";

pub(super) struct Modules<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    moves: &'a Moves,
    files: &'a [(SystemPathBuf, ConfigDocument)],
    /// The workspace root with no links. The resolver gives some paths in this form.
    real_workspace: Option<SystemPathBuf>,
    /// A module that moves has one of these names in its path.
    names: Vec<String>,
    /// The new name of each module. `None` if it stays.
    known: HashMap<String, Result<Option<String>, String>>,
}

impl<'a> Modules<'a> {
    pub(super) fn new(
        db: &'a HydraDatabase,
        python: PythonConfig,
        moves: &'a Moves,
        files: &'a [(SystemPathBuf, ConfigDocument)],
    ) -> Self {
        let names = moves.0.iter().filter_map(|(old, _)| {
            let name = match old.extension() {
                Some("py" | "pyi") => old.file_stem(),
                Some("yaml" | "yml") => None,
                _ => old.file_name(),
            };
            name.map(str::to_string)
        });
        let workspace = python.workspace_root(db);
        Self {
            db,
            python,
            moves,
            files,
            real_workspace: db.system().canonicalize_path(workspace).ok(),
            names: names.collect(),
            known: HashMap::new(),
        }
    }

    /// `path` in the form that the client uses for the files of the workspace.
    fn client_path(&self, path: &SystemPath) -> SystemPathBuf {
        let real = self.real_workspace.as_ref();
        match real.and_then(|real| path.strip_prefix(real).ok()) {
            Some(inner) => self.python.workspace_root(self.db).join(inner),
            None => path.to_path_buf(),
        }
    }

    pub(super) fn config(
        &mut self,
        path: &SystemPath,
        document: ConfigDocument,
        changes: &mut MoveChanges,
    ) -> Result<(), String> {
        let text = document.text(self.db);
        if !self.names.iter().any(|name| text.contains(name.as_str())) {
            return Ok(());
        }
        let parsed = document.parsed(self.db);
        let Some(tree) = parsed.result().ok().and_then(|it| it.tree.as_ref()) else {
            return Ok(());
        };
        let shown = shown_path(self.db, self.python, path);
        let mut result = Ok(());
        let written = |node: &ConfigNode, scalar: &Scalar| {
            let text = RangedText {
                text: scalar.text.clone(),
                range: scalar.text_range(node.range).unwrap_or(node.range),
            };
            Written::in_file(path, &shown, &text)
        };
        visit_scalars(tree, &mut |node, scalar, is_target| {
            if result.is_err() {
                return;
            }
            if is_target {
                let written = written(node, scalar);
                result = self.module(&scalar.text, true, changes, &|span| written.site(span));
            } else if let Some(package) = scalar.text.strip_prefix(PACKAGE_SCHEME) {
                result = self.package(&written(node, scalar), package, changes);
            }
        });
        result?;
        for item in SweptOverride::in_config(path, &shown, tree) {
            self.override_targets(&item.text(), changes, &|span| item.site(span))?;
        }
        let roots = tree.get_path(&[HYDRA_KEY, "searchpath"]);
        let workspace = self.python.workspace_root(self.db);
        for root in roots.and_then(ConfigNode::items).unwrap_or_default() {
            if let Some(scalar) = root.scalar() {
                self.directory(&written(root, scalar), workspace, workspace, changes)?;
            }
        }
        Ok(())
    }

    pub(super) fn launch_text(
        &mut self,
        text: &LaunchText,
        changes: &mut MoveChanges,
    ) -> Result<(), String> {
        for entry in &text.entries {
            let module = entry.text.split(':').next().unwrap_or_default();
            self.module(module, false, changes, &|span| entry.site(span))?;
        }
        for directory in &text.directories {
            match directory.text.strip_prefix(PACKAGE_SCHEME) {
                Some(package) => self.package(directory, package, changes)?,
                None => {
                    let Some(file) = directory.path() else {
                        continue;
                    };
                    let new_file = self.moves.place(file);
                    if let (Some(base), Some(new_base)) = (file.parent(), new_file.parent()) {
                        self.directory(directory, base, new_base, changes)?;
                    }
                }
            }
        }
        for item in &text.overrides {
            self.override_targets(&item.text, changes, &|span| item.site(span))?;
        }
        Ok(())
    }

    /// Change each target in the override `text`, if its key is a `_target_`.
    fn override_targets(
        &mut self,
        text: &str,
        changes: &mut MoveChanges,
        site: &dyn Fn(Span<usize>) -> Site,
    ) -> Result<(), String> {
        let Some((key, value)) = text.split_once('=') else {
            return Ok(());
        };
        if key.rsplit('.').next() != Some(TARGET_KEY) {
            return Ok(());
        }
        for target in options(value) {
            let start = span_in(text, target).start;
            self.module(target, true, changes, &|span| {
                site(start + span.start..start + span.end)
            })?;
        }
        Ok(())
    }

    /// Change `package`, the package in the config directory `text`: `a.b`, or `a.b/dir`.
    fn package(
        &mut self,
        text: &Written,
        package: &str,
        changes: &mut MoveChanges,
    ) -> Result<(), String> {
        let (module, inner) = package.split_once('/').unwrap_or((package, ""));
        let start = PACKAGE_SCHEME.len();
        self.module(module, false, changes, &|span| {
            text.site(start + span.start..start + span.end)
        })?;
        let inner = inner.trim_matches('/');
        let file = module_file_for_config(self.db, self.python, module);
        let parent = file.and_then(|file| file.path(self.db).as_system_path()?.parent());
        let parent = parent.map(|parent| self.client_path(parent));
        let Some(parent) = parent.filter(|_| !inner.is_empty()) else {
            return Ok(());
        };
        let new = self.moves.place(&normalize(&parent.join(inner)));
        let new_parent = self.moves.place(&parent);
        if new == normalize(&new_parent.join(inner)) {
            return Ok(());
        }
        let new = checked_directory(relative_from(&new, &new_parent), text)?;
        let start = start + span_in(package, inner).start;
        changes.change(&text.site(start..start + inner.len()), inner, new)
    }

    /// Change the config directory `text`, a path from `base`, which is `new_base` after the moves.
    fn directory(
        &self,
        text: &Written,
        base: &SystemPath,
        new_base: &SystemPath,
        changes: &mut MoveChanges,
    ) -> Result<(), String> {
        let SearchPathRoot::Directory(written) = SearchPathRoot::parse(&text.text) else {
            return Ok(());
        };
        let written = written.as_str();
        let fixed = match written.find(['*', '?']) {
            Some(at) => &written[..written[..at].rfind('/').map_or(0, |end| end + 1)],
            None => written,
        };
        let pattern = &written[fixed.len()..];
        let new = self
            .moves
            .place(&normalize(&SystemPath::absolute(fixed, base)));
        if !pattern.is_empty() {
            let old_pattern = normalize(&SystemPath::absolute(written, base));
            let new_pattern = new.join(pattern);
            let is_lost = self.files.iter().any(|(path, _)| {
                matching_ancestors(&old_pattern, path).any(|root| {
                    let root = self.moves.moved(root);
                    root.is_some_and(|root| !matches_absolute(&new_pattern, &root))
                })
            });
            if is_lost {
                changes.patterns.insert(format!("`{}`", text.text));
            }
        }
        if normalize(&SystemPath::absolute(fixed, new_base)) == new {
            return Ok(());
        }
        let path = match SystemPath::new(fixed).is_absolute() {
            true => slashed(&new),
            false => relative_from(&new, new_base),
        };
        let path = checked_directory(path, text)?;
        let parts = [path.as_str(), pattern];
        let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        let path = match parts.as_slice() {
            [] => ".".to_string(),
            parts => parts.join("/"),
        };
        let start = text.text.len() - written.len();
        changes.change(&text.site(start..text.text.len()), written, path)
    }

    /// Change the module at the start of `text`. With `has_member`, the last part of `text` is not
    /// a module.
    fn module(
        &mut self,
        text: &str,
        has_member: bool,
        changes: &mut MoveChanges,
        site: &dyn Fn(Span<usize>) -> Site,
    ) -> Result<(), String> {
        let is_named = text
            .split('.')
            .any(|part| self.names.iter().any(|it| it == part));
        if !is_named || is_dynamic(text) {
            return Ok(());
        }
        let whole = (!has_member).then_some(text);
        let ends = text.rmatch_indices('.').map(|(end, _)| &text[..end]);
        for module in whole.into_iter().chain(ends) {
            let Some(file) = module_file_for_config(self.db, self.python, module) else {
                continue;
            };
            let Some(path) = file.path(self.db).as_system_path() else {
                return Ok(());
            };
            let known = match self.known.get(module) {
                Some(known) => known.clone(),
                None => {
                    let found = self.new_name(module, &self.client_path(path));
                    self.known.insert(module.to_string(), found.clone());
                    found
                }
            };
            if let Some(new) = known? {
                changes.change(&site(0..module.len()), module, new)?;
            }
            return Ok(());
        }
        Ok(())
    }

    /// The name of `module`, the file `path`, after the moves. `None` if it stays.
    fn new_name(&self, module: &str, path: &SystemPath) -> Result<Option<String>, String> {
        let Some(new) = self.moves.moved(path) else {
            return Ok(None);
        };
        let without_suffix = |path: &SystemPath| -> SystemPathBuf {
            let stem = path.with_extension("");
            match (stem.file_name(), stem.parent()) {
                (Some("__init__"), Some(package)) => package.to_path_buf(),
                _ => stem,
            }
        };
        let old = without_suffix(path);
        let root = old.ancestors().nth(module.split('.').count());
        let root = root.map(|root| self.moves.place(root));
        let workspace = self.python.workspace_root(self.db).clone();
        let new = without_suffix(&new);
        let environment = resolver_environment(self.db, self.python);
        let mut entered: Vec<_> = system_module_search_paths(self.db, environment)
            .map(|root| self.client_path(root))
            .filter(|root| !path.starts_with(root))
            .map(|root| self.moves.place(&root))
            .filter(|root| new.starts_with(root))
            .collect();
        entered.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
        let mut roots = entered.into_iter().chain(root).chain([workspace]);
        let name = roots.find_map(|root| {
            let parts = new.strip_prefix(&root).ok()?;
            let parts: Vec<&str> = parts.components().map(|part| part.as_str()).collect();
            let is_module = !parts.is_empty() && parts.iter().all(|part| is_identifier(part));
            is_module.then(|| parts.join("."))
        });
        match name {
            Some(name) => Ok((name != module).then_some(name)),
            None => Err(format!(
                "Python cannot import `{}`, and the configs use the module `{module}`",
                shown_path(self.db, self.python, &new)
            )),
        }
    }
}

/// `path`, if the file of `text` can write it in place of `text`.
fn checked_directory(path: String, text: &Written) -> Result<String, String> {
    let is_directive = text
        .path()
        .is_some_and(|file| is_yaml_path(file.as_std_path()));
    let is_special = |character: char| {
        "'\"\\[]*?".contains(character) || is_directive && character.is_whitespace()
    };
    match path.contains(is_special) {
        true => Err(format!(
            "hydrust cannot write `{path}` in place of the config directory `{}`",
            text.text
        )),
        false => Ok(path),
    }
}
