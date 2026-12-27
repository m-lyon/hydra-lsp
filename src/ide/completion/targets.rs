//! Completion of the dotted path of a `_target_`.

use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind};

use super::{item, spaced};
use crate::database::HydraDatabase;
use crate::python::environment::PythonConfig;
use crate::python::members::{MemberKind, target_members};
use crate::yaml::{CompletedText, line_range, utf16_col_to_byte_offset, utf16_len};

/// The names that can be the part of the path that the cursor is in.
pub(super) fn completions(
    db: &HydraDatabase,
    python_config: PythonConfig,
    line: &str,
    text: &CompletedText,
) -> Vec<CompletionItem> {
    let (owner, part) = text.partial.rsplit_once('.').unwrap_or(("", &text.partial));
    let cursor = text.range.start.character + utf16_len(&text.partial);
    let after = &line[utf16_col_to_byte_offset(line, cursor as usize)..];
    let after = &after[..after
        .find(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .unwrap_or(after.len())];
    let range = line_range(
        text.range.start.line,
        cursor - utf16_len(part),
        cursor + utf16_len(after),
    );
    target_members(db, python_config, owner)
        .into_iter()
        .filter(|(name, _)| !name.starts_with("__"))
        .filter(|(name, _)| part.starts_with('_') || !name.starts_with('_'))
        .map(|(name, member)| {
            let (kind, order) = match member {
                MemberKind::Module => (CompletionItemKind::MODULE, 0),
                MemberKind::InstalledModule => (CompletionItemKind::MODULE, 1),
                MemberKind::StandardModule => (CompletionItemKind::MODULE, 2),
                MemberKind::Class => (CompletionItemKind::CLASS, 0),
                MemberKind::Function => (CompletionItemKind::FUNCTION, 0),
                MemberKind::Method => (CompletionItemKind::METHOD, 0),
            };
            CompletionItem {
                sort_text: Some(format!("{order}{name}")),
                ..item(&name, kind, range, spaced(text, range, &name))
            }
        })
        .collect()
}
