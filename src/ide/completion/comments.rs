//! Completion in the `# hydrust:` directives and the `# @package` header.

use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind};

use super::defaults::completions_in;
use super::{item, spaced, targets};
use crate::config::{OpenSet, is_group_key};
use crate::context::{EntryFlag, Launch, dangling_entry_flag, inline_entry_flag};
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DefaultsRoot;
use crate::launch::{compose_functions, main_functions};
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::document::Document;
use crate::yaml::{
    CommentPlace, CompletedText, ConvertMode, DefaultPlace, GLOBAL_PACKAGE, GROUP_PACKAGE, RunText,
};

pub(super) fn completions(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    line: &str,
    place: &CommentPlace,
) -> Vec<CompletionItem> {
    let (text, names, kind) = match place {
        CommentPlace::Directive { text, names } => {
            (text, names.to_vec(), CompletionItemKind::KEYWORD)
        }
        CommentPlace::IgnoredRule { text, written } => {
            let codes = DiagnosticRule::all_codes().iter().copied();
            let codes = codes.filter(|code| !written.iter().any(|rule| rule == code));
            (text, codes.collect(), CompletionItemKind::ENUM_MEMBER)
        }
        CommentPlace::Convert(text) => (
            text,
            ConvertMode::NAMES.to_vec(),
            CompletionItemKind::ENUM_MEMBER,
        ),
        CommentPlace::Recursive(text) => (text, vec!["true", "false"], CompletionItemKind::VALUE),
        CommentPlace::Package(text) => (
            text,
            vec![GLOBAL_PACKAGE, GROUP_PACKAGE],
            CompletionItemKind::KEYWORD,
        ),
        CommentPlace::Run(run) => {
            return run_completions(db, python, open, doc, line, run).unwrap_or_default();
        }
    };
    names
        .into_iter()
        .map(|name| item(name, kind, text.range, spaced(text, text.range, name)))
        .collect()
}

/// The code after `--main` and `--compose`, and the options of a group in an override.
fn run_completions(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    line: &str,
    run: &RunText,
) -> Option<Vec<CompletionItem>> {
    let argument = run.argument_at_cursor()?;
    let (before, after) = (&run.text[..argument.start], &run.text[argument.end..]);
    if let Some(flag) = dangling_entry_flag(before) {
        return Some(code_completions(
            db,
            python,
            line,
            run,
            argument.start,
            flag,
        ));
    }
    let written = &run.text[argument.start..run.cursor];
    if let Some((flag, value)) = inline_entry_flag(written) {
        let start = run.cursor - value.len();
        return Some(code_completions(db, python, line, run, start, flag));
    }
    let (key, value) = written.split_once('=')?;
    if key.starts_with('-') {
        return None;
    }
    let group = key.trim_start_matches(['+', '~']);
    let group = group.split('@').next().unwrap_or(group);
    if group.is_empty() || !is_group_key(group) {
        return None;
    }
    // The launch without the override that is being written.
    let launch = Launch::parse_line(&format!("{before} {after}")).ok()?;
    let directory = doc.path(db)?.parent()?;
    let mut context = launch
        .contexts(db, python, directory)
        .ok()?
        .into_iter()
        .next()?;
    context.base_directory = python.workspace_root(db).clone();
    let root = DefaultsRoot {
        search_path: context.resolve(db, python, open),
        group: String::new(),
    };
    let option = value.rfind([',', '[']).map_or(0, |separator| separator + 1);
    let place = DefaultPlace::Option {
        group: group.to_string(),
        text: run.completed(run.cursor - value.len() + option, |ch| {
            ![',', ']'].contains(&ch) && !ch.is_whitespace()
        }),
    };
    Some(completions_in(db, &[root], None, &place))
}

/// The modules, or after a colon the functions, that the value of `flag` can name. The value
/// starts at the byte `start` of `run`.
fn code_completions(
    db: &HydraDatabase,
    python: PythonConfig,
    line: &str,
    run: &RunText,
    start: usize,
    flag: EntryFlag,
) -> Vec<CompletionItem> {
    let is_name = |ch: char| ch.is_alphanumeric() || ['_', '.'].contains(&ch);
    let Some((module, function)) = run.text[start..run.cursor].split_once(':') else {
        let text = run.completed(start, is_name);
        let mut items = targets::completions(db, python, line, &text);
        items.retain(|item| item.kind == Some(CompletionItemKind::MODULE));
        return items;
    };
    let text: CompletedText = run.completed(run.cursor - function.len(), is_name);
    let functions = match flag {
        EntryFlag::Main => main_functions(db, python, module),
        EntryFlag::Compose => compose_functions(db, python, module),
    };
    functions
        .into_iter()
        .map(|name| {
            item(
                &name,
                CompletionItemKind::FUNCTION,
                text.range,
                name.clone(),
            )
        })
        .collect()
}
