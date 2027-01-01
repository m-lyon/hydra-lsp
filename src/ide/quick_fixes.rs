//! Quick fixes for the diagnostics of a config.

use std::collections::HashMap;

use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CompletionItem, CompletionItemKind, CompletionResponse,
    CompletionTextEdit, Diagnostic, Position, Range, TextEdit, Url, WorkspaceEdit,
};

use crate::compose::compose;
use crate::config::{OpenSet, config_name, parent_group};
use crate::context::Launch;
use crate::database::HydraDatabase;
use crate::ide::completion::completion_at;
use crate::launch::workspace_mains;
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{PACKAGE_DIRECTIVE, utf16_col_to_byte_offset};

/// The fixes for `diagnostics`, which the editor shows in `doc`.
pub(crate) fn quick_fixes(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    uri: &Url,
    diagnostics: &[Diagnostic],
) -> Vec<CodeAction> {
    let mut actions: Vec<CodeAction> = Vec::new();
    for diagnostic in diagnostics {
        let fixes = match DiagnosticRule::of(diagnostic) {
            Some(DiagnosticRule::UnresolvedDefault) => {
                close_names(db, python, open, doc, diagnostic.range, |kind| {
                    kind == CompletionItemKind::FILE
                })
            }
            Some(DiagnosticRule::UnresolvedInterpolation) => {
                close_keys(db, python, open, doc, diagnostic.range)
            }
            Some(DiagnosticRule::NoRuntimeContext) => {
                run_directive(db, python, open, doc).into_iter().collect()
            }
            _ => Vec::new(),
        };
        let is_only = fixes.len() == 1;
        for (title, edit) in fixes {
            let edit = WorkspaceEdit::new(HashMap::from([(uri.clone(), vec![edit])]));
            // Two launches can give a diagnostic each for the same name.
            if actions
                .iter()
                .any(|action| action.edit.as_ref() == Some(&edit))
            {
                continue;
            }
            actions.push(CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diagnostic.clone()]),
                edit: Some(edit),
                is_preferred: Some(is_only),
                ..CodeAction::default()
            });
        }
    }
    actions
}

/// The changes of the name that ends `range` to the closest names that completion suggests there.
/// None if completion suggests the name itself.
fn close_names(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    range: Range,
    is_name: impl Fn(CompletionItemKind) -> bool,
) -> Vec<(String, TextEdit)> {
    let response = completion_at(db, python, open, doc, range.end);
    let Some(CompletionResponse::Array(mut items)) = response else {
        return Vec::new();
    };
    items.retain(|item| item.kind.is_some_and(&is_name));
    let edit = |item: &CompletionItem| match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => Some(edit.clone()),
        _ => None,
    };
    let Some(replaced) = items.first().and_then(edit) else {
        return Vec::new();
    };
    let Some(written) = text_at(doc.text(db), replaced.range) else {
        return Vec::new();
    };
    if items.iter().any(|item| item.label == written) {
        return Vec::new();
    }
    let names: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    let closest = closest(written, &names);
    let chosen = items
        .iter()
        .filter(|item| closest.contains(&item.label.as_str()));
    chosen
        .filter_map(|item| Some((format!("Change to `{}`", item.label), edit(item)?)))
        .collect()
}

/// The text at `range`, which is on one line.
fn text_at(text: &str, range: Range) -> Option<&str> {
    let line = text.lines().nth(range.start.line as usize)?;
    let offset = |position: Position| utf16_col_to_byte_offset(line, position.character as usize);
    line.get(offset(range.start)..offset(range.end))
}

/// The changes of the first key that the configs do not have, in the interpolation at `range`.
fn close_keys(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    range: Range,
) -> Vec<(String, TextEdit)> {
    let parsed = parsed_yaml(db, doc);
    let Ok(content) = parsed.result() else {
        return Vec::new();
    };
    let found = content.interpolations.iter().map(|it| &it.interpolation);
    let paths = found
        .filter(|interpolation| interpolation.span == range)
        .filter_map(|interpolation| interpolation.key_path());
    let keys = paths.flat_map(|path| path.keys.clone());
    let fixes = keys.map(|(_, key)| {
        close_names(db, python, open, doc, key, |kind| {
            [CompletionItemKind::MODULE, CompletionItemKind::VARIABLE].contains(&kind)
        })
    });
    fixes
        .into_iter()
        .find(|fixes| !fixes.is_empty())
        .unwrap_or_default()
}

/// The `names` that are closest to `written`: with the fewest inserted, deleted, changed and
/// swapped characters, and at most one in three.
fn closest<'a>(written: &str, names: &[&'a str]) -> Vec<&'a str> {
    let length = written.chars().count();
    let limit = (length / 3).max(1);
    let lower = written.to_lowercase();
    let distances: Vec<(usize, &str)> = names
        .iter()
        .map(|name| (strsim::osa_distance(&lower, &name.to_lowercase()), *name))
        .filter(|(distance, _)| *distance <= limit && *distance < length)
        .collect();
    let least = distances.iter().map(|(distance, _)| *distance).min();
    distances
        .into_iter()
        .filter(|(distance, _)| Some(*distance) == least)
        .map(|(_, name)| name)
        .collect()
}

/// A new `run` directive with the only `@hydra.main` function of the workspace.
fn run_directive(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
) -> Option<(String, TextEdit)> {
    let mains = workspace_mains(db, python);
    let [main] = mains.as_slice() else {
        return None;
    };
    let path = doc.path(db)?;
    let directory = path.parent()?;
    let name = config_name(path.file_name()?, true)?;
    let mut lines = vec![format!("--main {main} -cp . -cn {name}")];

    let of_main = Launch::parse_line(&format!("--main {main}")).ok()?;
    let context = of_main.directive_contexts(db, python, directory).ok();
    if let Some(context) = context.and_then(|contexts| contexts.into_iter().next())
        && let Some(group) = context.resolve(db, python, open).group_of(path)
    {
        let config_path = match group.is_empty() {
            true => name.to_string(),
            false => format!("{group}/{name}"),
        };
        lines.insert(0, format!("--main {main} -cn {config_path}"));
        let group = parent_group(&config_path);
        if !group.is_empty() {
            lines.insert(0, format!("--main {main} +{group}={name}"));
            lines.insert(0, format!("--main {main} {group}={name}"));
        }
    }

    let launches = lines.into_iter().filter_map(|line| {
        let launch = Launch::parse_line(&line).ok()?;
        let context = launch
            .directive_contexts(db, python, directory)
            .ok()?
            .into_iter()
            .next()?;
        let composition = compose(db, python, &context);
        let loads = composition.is_composed() && composition.loads(path);
        loads.then_some((!composition.errors.is_empty(), line))
    });
    // The user can complete a launch that Hydra rejects, for example with a mandatory option.
    let (_, line) = launches.min_by_key(|(is_rejected, _)| *is_rejected)?;
    let directive = format!("# hydrust: run[{line}]");
    let at = Position::new(after_package_header(doc.text(db)), 0);
    let edit = TextEdit::new(Range::new(at, at), format!("{directive}\n"));
    Some((format!("Add `{directive}`"), edit))
}

/// The line after the last `# @package` header of `text`, or the first line.
fn after_package_header(text: &str) -> u32 {
    let header = text.lines().enumerate().take_while(|(_, line)| {
        let line = line.trim();
        line.is_empty() || line.starts_with('#')
    });
    let package = header.filter(|(_, line)| line.contains(PACKAGE_DIRECTIVE));
    package.last().map_or(0, |(line, _)| line as u32 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closest_names_have_the_fewest_differences() {
        let names = ["mysql", "mssql", "sqlite", "MariaDB", "db", "x"];
        for (written, expected) in [
            ("mysq", &["mysql"][..]),
            ("myqsl", &["mysql"]),
            ("msql", &["mysql", "mssql"]),
            ("mariadb", &["MariaDB"]),
            ("dbb", &["db"]),
            ("y", &[]),
            ("postgres", &[]),
        ] {
            assert_eq!(closest(written, &names), expected, "{written}");
        }
    }
}
