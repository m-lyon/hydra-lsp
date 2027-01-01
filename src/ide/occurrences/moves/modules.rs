//! The dotted paths of Python code that name a file that moves.

use std::collections::HashMap;
use std::ops::Range as Span;

use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_stdlib::identifiers::is_identifier;

use super::{MoveChanges, Moves};
use crate::compose::is_dynamic;
use crate::config::{ConfigDocument, unquote};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::ide::occurrences::mentions::visit_scalars;
use crate::ide::occurrences::scopes::LaunchText;
use crate::ide::occurrences::written::{Site, Written, span_in};
use crate::python::environment::PythonConfig;
use crate::python::modules::module_file_for_config;
use crate::yaml::{RangedText, TARGET_KEY};

const PACKAGE_SCHEME: &str = "pkg://";

pub(super) struct Modules<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    moves: &'a Moves,
    /// A module that moves has one of these names in its path.
    names: Vec<String>,
    /// The new name of each module. `None` if it stays.
    known: HashMap<String, Result<Option<String>, String>>,
}

impl<'a> Modules<'a> {
    pub(super) fn new(db: &'a HydraDatabase, python: PythonConfig, moves: &'a Moves) -> Self {
        let names = moves.0.iter().filter_map(|(old, _)| {
            let name = match old.extension() {
                Some("py" | "pyi") => old.file_stem(),
                Some("yaml" | "yml") => None,
                _ => old.file_name(),
            };
            name.map(str::to_string)
        });
        Self {
            db,
            python,
            moves,
            names: names.collect(),
            known: HashMap::new(),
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
        visit_scalars(tree, &mut |node, scalar, is_target| {
            let start = match is_target {
                true => 0,
                false if scalar.text.starts_with(PACKAGE_SCHEME) => PACKAGE_SCHEME.len(),
                false => return,
            };
            if result.is_err() {
                return;
            }
            let text = RangedText {
                text: scalar.text.clone(),
                range: scalar.text_range(node.range).unwrap_or(node.range),
            };
            let written = Written::in_file(path, &shown, &text);
            result = self.module(&text.text[start..], is_target, changes, &|span| {
                written.site(start + span.start..start + span.end)
            });
        });
        result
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
        for item in &text.overrides {
            let Some((key, value)) = item.text.split_once('=') else {
                continue;
            };
            if key.rsplit('.').next() == Some(TARGET_KEY) {
                let value = unquote(value.trim());
                let start = span_in(&item.text, value).start;
                self.module(value, true, changes, &|span| {
                    item.site(start + span.start..start + span.end)
                })?;
            }
        }
        Ok(())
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
                    let found = self.new_name(module, path);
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
        let mut roots = root.into_iter().chain([workspace]);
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
