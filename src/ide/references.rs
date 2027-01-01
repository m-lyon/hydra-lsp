//! Find references and document highlight, for the names in a Hydra config.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use ruff_db::files::{File, system_path_to_file};
use ruff_db::source::{line_index, source_text};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::statement_visitor::{StatementVisitor, walk_stmt};
use ruff_python_ast::{Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};
use tower_lsp::lsp_types::{
    DocumentHighlight, DocumentHighlightKind, Location, Position, Range, Url,
};

use crate::config::OpenSet;
use crate::context::load_project_file;
use crate::database::HydraDatabase;
use crate::ide::occurrences::python::definitions_at;
use crate::ide::occurrences::written::{text_in, text_range};
use crate::ide::occurrences::{
    Goal, Occurrences, Place, PythonName, config_name_at, config_occurrences, document_occurrences,
    occurrences,
};
use crate::launch::yaml_files;
use crate::python::environment::PythonConfig;
use crate::python::names::Symbol;
use crate::python::reachable::parsed_file_for_config;
use crate::yaml::document::Document;
use crate::yaml::is_hydra_name;

/// The text in the editor of each open file that is not a config.
pub(crate) type EditorTexts = HashMap<PathBuf, String>;

pub(crate) struct References {
    pub(crate) locations: Vec<Location>,
    /// Why places can be missing.
    pub(crate) note: Option<&'static str>,
}

/// The places of the name at `position` of the config `doc`.
pub(crate) fn references_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    texts: &EditorTexts,
    doc: Document,
    position: Position,
    include_declaration: bool,
) -> Option<References> {
    let name = config_name_at(db, python, doc, position)?;
    if !name.is_target && is_hydra_name(&name.text) {
        return None;
    }
    let mut found = occurrences(db, python, open, doc, &name, Goal::References)?;
    if !include_declaration {
        found.sites = &found.sites - &found.definitions;
        found.sites.retain(|place| matches!(place, Place::Text(..)));
    }
    Some(references(db, texts, &found))
}

/// The places outside the Python code of the name at `position` of the Python file `path`.
pub(crate) fn config_references_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    texts: &EditorTexts,
    path: &SystemPath,
    position: Position,
) -> Option<References> {
    let file = system_path_to_file(db, path).ok()?;
    let saved = source_text(db, file);
    let line = match texts.get(path.as_std_path()) {
        Some(edited) => same_line(edited, saved.as_str(), position.line)?,
        None => position.line,
    };
    let position = Position::new(line, position.character);
    let name = python_name_at(db, python, file, position)?;
    if !is_in_configs(db, python, open, &name.text) {
        return None;
    }
    let mut found = config_occurrences(db, python, open, &name);
    let is_python = |path: &SystemPath| matches!(path.extension(), Some("py" | "pyi"));
    found
        .sites
        .retain(|place| matches!(place, Place::Text(..)) && !is_python(place.path()));
    found.escaped.retain(|(path, _)| !is_python(path));
    Some(references(db, texts, &found))
}

/// The places in `doc` of the name at `position`.
pub(crate) fn highlights_at(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    position: Position,
) -> Option<Vec<DocumentHighlight>> {
    let name = config_name_at(db, python, doc, position)?;
    if !name.is_target && is_hydra_name(&name.text) {
        return None;
    }
    let ranges = document_occurrences(db, python, open, doc, &name)?;
    let highlight = |range| DocumentHighlight {
        range,
        kind: Some(DocumentHighlightKind::TEXT),
    };
    Some(ranges.into_iter().map(highlight).collect())
}

fn references(db: &HydraDatabase, texts: &EditorTexts, found: &Occurrences) -> References {
    let texts_found = found.sites.iter().filter_map(|place| match place {
        Place::Text(path, (line, start, end)) => {
            let range = Range::new(Position::new(*line, *start), Position::new(*line, *end));
            Some((path, in_editor(db, texts, path, range)?))
        }
        Place::File(path) => Some((path, Range::default())),
        Place::Directory(_) => None,
    });
    let escaped = found.escaped.iter();
    let escaped =
        escaped.filter_map(|(path, range)| Some((path, in_editor(db, texts, path, *range)?)));
    let places: BTreeSet<_> = texts_found
        .chain(escaped)
        .map(|(path, range)| (path, range.start, range.end))
        .collect();
    let locations = places.into_iter().filter_map(|(path, start, end)| {
        let uri = Url::from_file_path(path.as_std_path()).ok()?;
        Some(Location::new(uri, Range::new(start, end)))
    });
    let note = if found.waits_for_packages {
        Some(
            "Some references can be missing, because hydrust still searches the installed packages. Try again soon.",
        )
    } else if found.has_more_launches {
        Some(
            "Some references can be missing, because the workspace has too many launches to check.",
        )
    } else {
        None
    };
    References {
        locations: locations.collect(),
        note,
    }
}

/// `range` of the file `path` on disk, in the text of the editor. `None` if the text at `range`
/// changed.
fn in_editor(
    db: &HydraDatabase,
    texts: &EditorTexts,
    path: &SystemPathBuf,
    range: Range,
) -> Option<Range> {
    let Some(edited) = texts.get(path.as_std_path()) else {
        return Some(range);
    };
    let file = system_path_to_file(db, path).ok()?;
    let saved = source_text(db, file);
    moved_range(saved.as_str(), edited, range)
}

/// `range` of `from`, in `to`. `None` if the text at `range` changed.
fn moved_range(from: &str, to: &str, range: Range) -> Option<Range> {
    let Range { start, end } = range;
    let line = same_line(from, to, start.line).or_else(|| {
        let is_same = start.line == end.line && text_in(to, range)? == text_in(from, range)?;
        (is_same && start != end).then_some(start.line)
    })?;
    // A change between the first line and the last line is also a change of the text.
    let mut others = start.line + 1..=end.line;
    let is_moved = |other| same_line(from, to, other) == Some(line + other - start.line);
    others.all(is_moved).then(|| {
        Range::new(
            Position::new(line, start.character),
            Position::new(line + end.line - start.line, end.character),
        )
    })
}

/// The line of `to` that is the line `line` of `from`, if it is above or below all changes.
fn same_line(from: &str, to: &str, line: u32) -> Option<u32> {
    let (from, to): (Vec<&str>, Vec<&str>) = (from.lines().collect(), to.lines().collect());
    let line = line as usize;
    let is_same = |(from, to): &(&&str, &&str)| from == to;
    let above = from.iter().zip(&to).take_while(is_same).count();
    if line < above {
        return Some(line as u32);
    }
    let (from_end, to_end) = (from[above..].iter().rev(), to[above..].iter().rev());
    let below = from_end.zip(to_end).take_while(is_same).count();
    let is_below = line < from.len() && line >= from.len() - below;
    is_below.then(|| (line + to.len() - from.len()) as u32)
}

/// The name at `position` of the Python file `file`, if a config can use it.
fn python_name_at(
    db: &HydraDatabase,
    python: PythonConfig,
    file: File,
    position: Position,
) -> Option<PythonName> {
    let source = source_text(db, file);
    let cursor = Range::new(position, position);
    let offset = text_range(cursor, &line_index(db, file), source.as_str()).start();
    let (range, definitions) = definitions_at(db, file, offset)?;
    let text_of = |symbol: &Symbol| source_text(db, symbol.file).as_str()[symbol.range].to_string();
    let own = source.as_str()[range].to_string();
    // The cursor can be on another name, that of `import Net as Other`.
    let text = match definitions.iter().any(|symbol| text_of(symbol) == own) {
        true => own,
        false => definitions.first().map(text_of)?,
    };
    let mut is_argument = false;
    let symbols = definitions.into_iter().filter(|symbol| {
        let mut finder = DefinitionFinder {
            range: symbol.range,
            is_in_class: false,
            found: None,
        };
        finder.visit_body(parsed_file_for_config(db, python, symbol.file).suite());
        is_argument |= finder.found == Some(Definition::Argument);
        finder.found.is_some() && text_of(symbol) == text
    });
    let symbols: Vec<Symbol> = symbols.collect();
    (!symbols.is_empty()).then_some(PythonName {
        text,
        symbols,
        is_argument,
    })
}

/// Whether a config or the project file has the text `name`.
fn is_in_configs(db: &HydraDatabase, python: PythonConfig, open: &OpenSet, name: &str) -> bool {
    let project = load_project_file(db, python.workspace_root(db)).unwrap_or(None);
    let project = project.and_then(|project| system_path_to_file(db, &project.path).ok());
    let configs = yaml_files(db, python);
    let mut files = configs.iter().copied().chain(project);
    open.documents().any(|doc| doc.text(db).contains(name))
        || files.any(|file| source_text(db, file).as_str().contains(name))
}

/// What a config can do with a name that Python code defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Definition {
    /// Give a parameter or a field its value.
    Argument,
    /// Name a member of a module or of a class in a `_target_`.
    Member,
}

/// Finds what the name at `range` is. It is not found if it is a variable of a function.
struct DefinitionFinder {
    range: TextRange,
    is_in_class: bool,
    found: Option<Definition>,
}

impl<'a> StatementVisitor<'a> for DefinitionFinder {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if self.found.is_some() || !statement.range().contains_range(self.range) {
            return;
        }
        match statement {
            Stmt::FunctionDef(function) => {
                let mut parameters = function.parameters.iter_non_variadic_params();
                if function.name.range() == self.range {
                    self.found = Some(Definition::Member);
                } else if parameters.any(|it| it.name().range() == self.range) {
                    self.found = Some(Definition::Argument);
                }
            }
            Stmt::ClassDef(class) if class.name.range() == self.range => {
                self.found = Some(Definition::Member);
            }
            Stmt::ClassDef(_) => {
                let around = std::mem::replace(&mut self.is_in_class, true);
                walk_stmt(self, statement);
                self.is_in_class = around;
            }
            Stmt::AnnAssign(field) if field.target.range() == self.range => {
                self.found = Some(match self.is_in_class {
                    true => Definition::Argument,
                    false => Definition::Member,
                });
            }
            Stmt::Assign(assign) => {
                let is_target = |target: &Expr| target.range().contains_range(self.range);
                self.found = (assign.targets.iter().any(is_target)).then_some(Definition::Member);
            }
            Stmt::ImportFrom(_) | Stmt::Import(_) => self.found = Some(Definition::Member),
            _ => walk_stmt(self, statement),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_moves_with_the_changes_above_it() {
        let (saved, edited) = ("a\nb\nc\nd\n", "a\nnew\nnew\nb2\nc\nd\n");
        let moved: Vec<_> = (0..5).map(|line| same_line(saved, edited, line)).collect();
        assert_eq!(moved, [Some(0), None, Some(4), Some(5), None]);
        let back: Vec<_> = (0..6).map(|line| same_line(edited, saved, line)).collect();
        assert_eq!(back, [Some(0), None, None, None, Some(2), Some(3)]);
    }

    #[test]
    fn a_repeated_line_that_was_added_moves_the_lines_below_it() {
        assert_eq!(same_line("a\na\n", "a\na\na\n", 1), Some(1));
        assert_eq!(same_line("a\nb\n", "a\na\nb\n", 1), Some(2));
    }

    #[test]
    fn a_range_of_several_lines_moves_if_none_of_them_changed() {
        let range = |start, end| Range::new(Position::new(start, 1), Position::new(end, 2));
        let moved = |to| moved_range("top\naaa\nbbb\nccc\nend\n", to, range(1, 3));
        assert_eq!(moved("new\ntop\naaa\nbbb\nccc\nend\n"), Some(range(2, 4)));
        assert_eq!(moved("top\naaa\nbbb\nccc\nnew\nend\n"), Some(range(1, 3)));
        assert_eq!(moved("top\naaa\nxxx\nccc\nend\n"), None);
        assert_eq!(moved("top\naaa\nnew\nbbb\nccc\nend\n"), None);
    }
}
