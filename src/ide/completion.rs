//! Completion in a Hydra document.

mod arguments;
mod comments;
mod config_keys;
mod defaults;
mod targets;

use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, Position, Range,
    TextEdit,
};

use crate::config::OpenSet;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::interpolations::{key_completions, resolver_completions, unfinished_interpolation};
use crate::python::environment::PythonConfig;
use crate::yaml::document::{Document, edited_yaml, is_hydra_file};
use crate::yaml::{CommentPlace, CompletedText, CompletionPlace, TARGET_KEY};

/// The completions at `position` of `doc`.
pub(crate) fn completion_at(
    db: &HydraDatabase,
    python_config: PythonConfig,
    open: &OpenSet,
    doc: Document,
    position: Position,
) -> Option<CompletionResponse> {
    let text = doc.text(db);
    let line = text.lines().nth(position.line as usize).unwrap_or_default();
    if let Some(place) = CommentPlace::at(text, position) {
        let items = comments::completions(db, python_config, open, doc, line, &place);
        return (!items.is_empty()).then_some(CompletionResponse::Array(items));
    }
    if let Some(unfinished) = unfinished_interpolation(line, position) {
        let launches = DocumentCompositions::find(db, python_config, open, doc);
        if launches.is_none() && !is_hydra_file(db, doc) {
            return None;
        }
        let keys = key_completions(db, doc, &unfinished, launches.as_ref());
        let mut items = keys.unwrap_or_default();
        items.extend(resolver_completions(&unfinished));
        return Some(CompletionResponse::Array(items));
    }

    let place = CompletionPlace::at(text, position)?;
    if let CompletionPlace::Value { key, text, .. } = &place
        && key == TARGET_KEY
    {
        let items = targets::completions(db, python_config, line, text);
        return Some(CompletionResponse::Array(items));
    }
    let edit = place.edit(text, position.line);
    let launches = DocumentCompositions::find_edited(db, python_config, open, doc, edit);
    if launches.is_none() && !is_hydra_file(db, doc) {
        return None;
    }
    let parsed = edited_yaml(db, doc, edit);
    let content = parsed.result().ok();
    let lookup = arguments::Lookup {
        db,
        python_config,
        content,
        launches: launches.as_ref(),
    };
    let items = match &place {
        CompletionPlace::Key { text, has_colon } => lookup.names(edit.start(), text, *has_colon),
        CompletionPlace::Value {
            key,
            key_start,
            text,
        } => lookup.values(*key_start, key, text),
        CompletionPlace::Default(place) => {
            defaults::completions(db, python_config, doc, launches.as_ref(), place)
        }
    };
    (!items.is_empty()).then_some(CompletionResponse::Array(items))
}

/// The item `label`, which writes `new_text` in `range`.
fn item(
    label: impl Into<String>,
    kind: CompletionItemKind,
    range: Range,
    new_text: String,
) -> CompletionItem {
    CompletionItem {
        label: label.into(),
        kind: Some(kind),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, new_text))),
        ..CompletionItem::default()
    }
}

/// `new_text` for `range` of `text`, with the space that must be before it.
fn spaced(text: &CompletedText, range: Range, new_text: &str) -> String {
    let is_at_start = range.start == text.range.start;
    let space = if text.needs_space && is_at_start {
        " "
    } else {
        ""
    };
    format!("{space}{new_text}")
}
